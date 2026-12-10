use ratatui::layout::Constraint::{Length, Min};
use ratatui::prelude::*;
use ratatui::widgets::{List, ListItem, Paragraph};
use shuvarie_core::Role;
use shuvarie_core::transcript::TreeNodeTool;
use termina::event::{KeyCode, KeyEvent};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::theme;
use crate::tui::add_provider::centered_rect;
use crate::tui::list::scroll_offset_for;
use crate::tui::popup;
use crate::tui::utils::ctrl;

pub enum TreeMessage {
    Next,
    Prev,
    Fork,
    ToggleSummarize,
    Delete,
    CancelDelete,
    Close,
}

pub enum TreeEffect {
    /// Fork at the selected row: prompt rows fork before themselves,
    /// recalling the node's content into the input; reply rows walk *after*
    /// themselves and tool rows walk *after* their reply's turn — the reply
    /// becomes the tip, so the prompt, the reply, and its tool calls stay
    /// on the active path with nothing recalled; marker rows walk to
    /// themselves.
    Fork {
        node: u64,
        summarize: bool,
        after: bool,
    },
    /// Delete the selected row's subtree (the node plus every descendant and
    /// its tool calls). A row on the active path takes the rest of the
    /// conversation with it: the path rewinds to the row's parent, and a
    /// root's deletion leaves an empty conversation.
    DeleteBranch {
        node: u64,
    },
    Close,
}

impl std::fmt::Debug for TreeEffect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TreeEffect::Fork {
                node,
                summarize,
                after,
            } => write!(
                f,
                "Fork {{ node: {node}, summarize: {summarize}, after: {after} }}"
            ),
            TreeEffect::DeleteBranch { node } => write!(f, "DeleteBranch {{ node: {node} }}"),
            TreeEffect::Close => write!(f, "Close"),
        }
    }
}

/// One flattened display row of the depth-first tree walk: a message node or
/// (under assistant nodes) one of their tool calls. `fork_node` is the node a
/// fork at this row targets (tool rows walk to the reply they hang from).
struct TreeRow {
    node_id: u64,
    fork_node: u64,
    /// Rows that walk *after* their target instead of forking before it:
    /// reply rows walk to themselves and tool rows to their reply, keeping
    /// the reply on the active path with nothing recalled; prompt rows fork
    /// before themselves, recalling their content into the input.
    walks_after: bool,
    guide: String,
    glyph: &'static str,
    text: String,
    role: Role,
    /// The row's parent node: where the active path (and the selection)
    /// lands when this row's subtree is deleted.
    parent: Option<u64>,
    on_path: bool,
    is_tip: bool,
    summary: bool,
}

pub struct TreePopup {
    pub open: bool,
    rows: Vec<TreeRow>,
    pub selected: usize,
    pub offset: usize,
    pub summarize: bool,
    pub confirm_delete: bool,
    /// The node to select once a delete refreshes the rows: the deleted
    /// node's parent, which is the row the active path rewound to.
    select_after_refresh: Option<u64>,
    busy: bool,
}

impl TreePopup {
    pub fn new() -> Self {
        Self {
            open: false,
            rows: Vec::new(),
            selected: 0,
            offset: 0,
            summarize: false,
            confirm_delete: false,
            select_after_refresh: None,
            busy: false,
        }
    }

    pub fn open(&mut self, session: &shuvarie_core::Transcript) {
        self.open = true;
        self.rows = build_rows(session);
        self.selected = self
            .rows
            .iter()
            .rposition(|row| row.on_path)
            .unwrap_or(0)
            .min(self.rows.len().saturating_sub(1));
        self.offset = 0;
        self.summarize = false;
        self.confirm_delete = false;
        self.select_after_refresh = None;
        self.recompute_offset();
    }

    pub fn close(&mut self) {
        self.open = false;
        self.confirm_delete = false;
        self.select_after_refresh = None;
    }

    /// View-only mode while a turn runs: forking and branch deletion wait
    /// until the stream settles. Tracked live so the popup opens read-only
    /// and unlocks as soon as the turn ends.
    pub fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
        if busy {
            self.confirm_delete = false;
        }
    }

    /// Rebuild the rows from a reloaded tree, keeping the selection on the
    /// same node — or on the node a delete handed over (the deleted row's
    /// parent), which outlives the refresh.
    pub fn set_rows(&mut self, session: &shuvarie_core::Transcript) {
        let keep = self
            .select_after_refresh
            .take()
            .or_else(|| self.rows.get(self.selected).map(|row| row.node_id));
        self.rows = build_rows(session);
        self.selected = keep
            .and_then(|id| self.rows.iter().position(|row| row.node_id == id))
            .unwrap_or(0)
            .min(self.rows.len().saturating_sub(1));
        self.recompute_offset();
    }

    fn next(&mut self) {
        if !self.rows.is_empty() {
            self.selected = (self.selected + 1).min(self.rows.len() - 1);
            self.recompute_offset();
        }
    }

    fn prev(&mut self) {
        if !self.rows.is_empty() {
            self.selected = self.selected.saturating_sub(1);
            self.recompute_offset();
        }
    }

    fn recompute_offset(&mut self) {
        self.offset = scroll_offset_for(self.selected, self.offset, 0, self.rows.len());
    }

    pub fn map_event(&self, key: &KeyEvent) -> Option<TreeMessage> {
        if self.confirm_delete {
            return match key.code {
                KeyCode::Enter => Some(TreeMessage::Delete),
                KeyCode::Escape => Some(TreeMessage::CancelDelete),
                _ => None,
            };
        }
        if ctrl(key) {
            return match key.code {
                KeyCode::Char('n') => Some(TreeMessage::Next),
                KeyCode::Char('p') => Some(TreeMessage::Prev),
                _ => None,
            };
        }
        match key.code {
            KeyCode::Escape => Some(TreeMessage::Close),
            KeyCode::Down | KeyCode::Char('j') => Some(TreeMessage::Next),
            KeyCode::Up | KeyCode::Char('k') => Some(TreeMessage::Prev),
            KeyCode::Enter if !self.busy => Some(TreeMessage::Fork),
            KeyCode::Char('s') if !self.busy => Some(TreeMessage::ToggleSummarize),
            KeyCode::Char('d') if !self.busy => Some(TreeMessage::Delete),
            _ => None,
        }
    }

    pub fn update(&mut self, msg: TreeMessage) -> Option<TreeEffect> {
        if !self.open {
            return None;
        }
        match msg {
            TreeMessage::Close => {
                self.close();
                Some(TreeEffect::Close)
            }
            TreeMessage::Next => {
                self.next();
                None
            }
            TreeMessage::Prev => {
                self.prev();
                None
            }
            TreeMessage::Fork => {
                if self.busy {
                    return None;
                }
                let row = self.rows.get(self.selected)?;
                Some(TreeEffect::Fork {
                    node: row.fork_node,
                    summarize: self.summarize,
                    after: row.walks_after,
                })
            }
            TreeMessage::ToggleSummarize => {
                self.summarize = !self.summarize;
                None
            }
            TreeMessage::Delete => {
                if self.busy {
                    return None;
                }
                let (node, parent) = self
                    .rows
                    .get(self.selected)
                    .map(|r| (r.node_id, r.parent))?;
                if !self.confirm_delete {
                    self.confirm_delete = true;
                    return None;
                }
                self.confirm_delete = false;
                // The subtree (and, on the active path, its tail) goes with
                // the node: the next refresh selects the surviving parent.
                self.select_after_refresh = parent;
                Some(TreeEffect::DeleteBranch { node })
            }
            TreeMessage::CancelDelete => {
                self.confirm_delete = false;
                None
            }
        }
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect, dimmed: bool) {
        if !self.open {
            return;
        }
        let popup = centered_rect(72, 46, area);
        popup::dialog(frame, popup, "Transcript tree", dimmed, |inner, buf| {
            let [list_area, hint_area] = Layout::vertical([Min(0), Length(1)]).areas(inner);
            if self.rows.is_empty() {
                Paragraph::new("empty conversation".to_string())
                    .fg(theme::text_muted())
                    .render(list_area, buf);
            } else {
                let offset = scroll_offset_for(
                    self.selected,
                    self.offset,
                    list_area.height as usize,
                    self.rows.len(),
                );
                let items: Vec<ListItem> = self
                    .rows
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(list_area.height as usize)
                    .map(|(idx, row)| self.render_row(row, idx == self.selected))
                    .collect();
                Widget::render(List::new(items), list_area, buf);
            }

            let hint = if self.confirm_delete {
                // Deleting a row on the active path takes the rest of the
                // conversation with it: the path rewinds to the row's parent.
                // A root has none, so its deletion empties the conversation.
                let label = match self.rows.get(self.selected) {
                    Some(row) if !row.on_path => "delete branch",
                    Some(row) if row.parent.is_some() => "delete & rewind",
                    Some(_) => "delete all",
                    None => "delete",
                };
                theme::help_line(&[("Enter", label), ("Esc", "cancel")])
            } else if self.busy {
                theme::help_line(&[
                    ("↑↓", "walk"),
                    ("⌛", "switching disabled"),
                    ("Esc", "close"),
                ])
            } else {
                let summarize_label: &str = if self.summarize {
                    "summarize: on"
                } else {
                    "summarize: off"
                };
                theme::help_line(&[
                    ("↑↓", "walk"),
                    ("Enter", "fork here"),
                    ("s", summarize_label),
                    ("d", "delete"),
                    ("Esc", "close"),
                ])
            };
            Paragraph::new(hint)
                .fg(theme::text_muted())
                .render(hint_area, buf);
        });
    }

    fn render_row(&self, row: &TreeRow, is_selected: bool) -> ListItem<'static> {
        let prefix: &str = if is_selected { "▶ " } else { "  " };
        let text = elide(&row.text, 46);
        let (glyph_color, text_color) = match row.role {
            Role::User => (theme::accent(), theme::text()),
            Role::Assistant if row.summary => (theme::warning(), theme::warning()),
            _ if !row.on_path => (theme::text_muted(), theme::text_dim()),
            _ => (theme::text(), theme::text()),
        };
        let mut spans = vec![
            Span::raw(prefix).fg(theme::accent()),
            Span::raw(row.guide.clone()).fg(theme::text_muted()),
            Span::raw(row.glyph).fg(glyph_color),
            Span::raw(" "),
            Span::raw(text).fg(text_color),
        ];
        if row.is_tip {
            spans.push(Span::raw(" ●").fg(theme::accent()));
        }
        if row.summary {
            spans.push(Span::raw(" [summarized]").fg(theme::warning()));
        }
        ListItem::new(Line::from(spans)).style(if is_selected {
            ratatui::style::Style::new().bg(theme::accent_bg())
        } else {
            ratatui::style::Style::new()
        })
    }
}

/// Flatten a session tree into depth-first display rows: message nodes in
/// pre-order (siblings by seq) with tool-call rows under their assistant.
fn build_rows(session: &shuvarie_core::Transcript) -> Vec<TreeRow> {
    let nodes = &session.nodes;
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); nodes.len() + 1];
    let mut roots: Vec<usize> = Vec::new();
    let mut index_of: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
    for (i, node) in nodes.iter().enumerate() {
        index_of.insert(node.id, i);
    }
    for (i, node) in nodes.iter().enumerate() {
        match node.parent.and_then(|p| index_of.get(&p).copied()) {
            Some(parent) => children[parent].push(i),
            None => roots.push(i),
        }
    }
    // The active path is walked from the leaf, so its tail is the leaf
    // itself; a cleared path leaves every row off-path with no tip.
    let tip = session
        .nodes
        .iter()
        .find(|n| n.on_path && Some(n.id) == session.leaf_id)
        .map(|n| n.id);
    let mut rows = Vec::with_capacity(nodes.len() * 2);
    let root_count = roots.len();
    let mut stack: Vec<(usize, usize, String, bool)> = roots
        .into_iter()
        .enumerate()
        .rev()
        .map(|(p, i)| (i, 0, String::new(), p + 1 == root_count))
        .collect();
    // Depth-first pre-order with guide prefixes; siblings keep their seq
    // order, so the stack pushes them in reverse. Tool rows are pushed after
    // the children, so they pop first — the tool calls surface directly
    // under their assistant node.
    while let Some((idx, depth, inherited, is_last)) = stack.pop() {
        let node = &nodes[idx];
        let guide = if depth == 0 {
            inherited.clone()
        } else {
            format!("{inherited}{} ", if is_last { "└─" } else { "├─" })
        };
        // A root row has no connector, so nothing continues below it.
        let cont = if depth == 0 {
            String::new()
        } else {
            format!("{inherited}{}", if is_last { "   " } else { "│  " })
        };
        let siblings = &children[idx];
        for (child_pos, &child) in siblings.iter().enumerate().rev() {
            let child_last = child_pos + 1 == siblings.len();
            stack.push((child, depth + 1, cont.clone(), child_last));
        }
        let (glyph, text, fork_node) = match node.role {
            Role::User => ("▸", first_line(&node.content), node.id),
            Role::Assistant if node.summary => ("≡", first_line(&node.content), node.id),
            Role::Assistant => ("✦", first_line(&node.content), node.id),
            Role::System => ("·", first_line(&node.content), node.id),
        };
        rows.push(TreeRow {
            node_id: node.id,
            fork_node,
            walks_after: node.role != Role::User,
            guide,
            glyph,
            text,
            role: node.role,
            parent: node.parent,
            on_path: node.on_path,
            is_tip: Some(node.id) == tip,
            summary: node.summary,
        });
        for tool in node.tools.iter().rev() {
            rows.push(TreeRow {
                node_id: node.id,
                fork_node: node.id,
                walks_after: true,
                guide: cont.clone(),
                glyph: "⚙",
                text: tool_line(tool),
                role: Role::Assistant,
                parent: node.parent,
                on_path: node.on_path,
                is_tip: false,
                summary: false,
            });
        }
    }
    rows
}

fn tool_line(tool: &TreeNodeTool) -> String {
    let name = match &tool.worker {
        Some(worker) => format!("{} ({worker})", tool.name),
        None => tool.name.clone(),
    };
    let status = if tool.killed {
        "⏹"
    } else if tool.ok {
        "✓"
    } else {
        "✗"
    };
    format!("{status} {name}")
}

fn first_line(content: &str) -> String {
    let line = content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("(empty)");
    collapse(line)
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn elide(s: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(s) <= max_width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut width = 0usize;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if width + w > max_width.saturating_sub(1) {
            break;
        }
        out.push(c);
        width += w;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use shuvarie_core::transcript::TreeNode;
    use termina::event::Modifiers;

    fn node(
        id: u64,
        parent: Option<u64>,
        role: Role,
        seq: u64,
        content: &str,
        on_path: bool,
    ) -> TreeNode {
        TreeNode {
            id,
            parent,
            role,
            seq,
            content: content.into(),
            summary: false,
            interrupted: false,
            tools: Vec::new(),
            attachments: Vec::new(),
            on_path,
        }
    }

    fn session_with(nodes: Vec<TreeNode>, leaf: u64) -> shuvarie_core::Transcript {
        let mut session = shuvarie_core::Transcript::new();
        session.nodes = nodes;
        session.leaf_id = Some(leaf);
        session
    }

    fn popup_for(session: &shuvarie_core::Transcript) -> TreePopup {
        let mut popup = TreePopup::new();
        popup.open(session);
        popup
    }

    #[test]
    fn rows_are_preordered_with_tool_leaves_under_assistants() {
        let mut forked = node(3, Some(2), Role::User, 2, "fork prompt", false);
        forked.tools.push(TreeNodeTool {
            name: "read_file".into(),
            ok: true,
            killed: false,
            worker: None,
        });
        let session = session_with(
            vec![
                node(1, None, Role::User, 0, "ask", true),
                node(2, Some(1), Role::Assistant, 1, "reply", true),
                forked,
                node(4, Some(2), Role::Assistant, 3, "branch reply", false),
            ],
            2,
        );
        let popup = popup_for(&session);
        let kinds: Vec<&str> = popup.rows.iter().map(|r| r.glyph).collect();
        assert_eq!(
            kinds,
            vec!["▸", "✦", "▸", "⚙", "✦"],
            "depth-first pre-order, tools under their assistant"
        );
        assert_eq!(popup.rows[0].guide, "");
        assert_eq!(popup.rows[1].guide, "└─ ");
        assert_eq!(popup.rows[2].guide, "   ├─ ");
        assert_eq!(popup.rows[3].guide, "   │  ");
        assert_eq!(popup.rows[4].guide, "   └─ ");
        assert_eq!(popup.rows[0].parent, None, "a root row has no parent");
        assert_eq!(
            popup.rows[3].parent,
            Some(2),
            "tool rows rewind to their reply's parent"
        );
        assert!(
            !popup.rows[0].walks_after,
            "prompt rows fork before themselves"
        );
        assert!(
            popup.rows[1].walks_after,
            "reply rows walk after themselves"
        );
        assert!(
            popup.rows[3].walks_after,
            "tool rows walk after their reply"
        );
        assert_eq!(popup.rows[3].fork_node, 3, "tool rows target their reply");
    }

    #[test]
    fn selecting_starts_on_the_active_path_tail() {
        let session = session_with(
            vec![
                node(1, None, Role::User, 0, "ask", true),
                node(2, Some(1), Role::Assistant, 1, "reply", true),
                node(3, Some(2), Role::User, 2, "other", false),
            ],
            2,
        );
        let popup = popup_for(&session);
        assert_eq!(popup.rows[popup.selected].node_id, 2);
    }

    #[test]
    fn fork_effect_carries_the_selected_node_and_summarize_flag() {
        let session = session_with(
            vec![
                node(1, None, Role::User, 0, "ask", true),
                node(2, Some(1), Role::Assistant, 1, "reply", true),
            ],
            2,
        );
        let mut popup = popup_for(&session);
        popup.selected = 1;
        popup.summarize = true;
        match popup.update(TreeMessage::Fork) {
            Some(TreeEffect::Fork {
                node,
                summarize,
                after,
            }) => {
                assert_eq!(node, 2);
                assert!(summarize);
                assert!(
                    after,
                    "reply rows walk after themselves, keeping the reply in chat"
                );
            }
            other => panic!("expected fork effect, got {other:?}"),
        }
    }

    #[test]
    fn delete_arms_on_any_row_and_hands_over_its_parent() {
        let session = session_with(
            vec![
                node(1, None, Role::User, 0, "ask", true),
                node(2, Some(1), Role::Assistant, 1, "reply", true),
                node(3, Some(2), Role::User, 2, "off", false),
            ],
            2,
        );
        let mut popup = popup_for(&session);
        popup.selected = 1;
        assert!(
            popup.update(TreeMessage::Delete).is_none(),
            "the first press only arms"
        );
        assert!(popup.confirm_delete, "on-path rows are deletable too");
        match popup.update(TreeMessage::Delete) {
            Some(TreeEffect::DeleteBranch { node }) => assert_eq!(node, 2),
            other => panic!("expected delete effect, got {other:?}"),
        }
        assert!(!popup.confirm_delete);
        assert_eq!(
            popup.select_after_refresh,
            Some(1),
            "the refresh selects the parent the path rewound to"
        );

        popup.selected = 2;
        assert!(popup.update(TreeMessage::Delete).is_none());
        match popup.update(TreeMessage::Delete) {
            Some(TreeEffect::DeleteBranch { node }) => assert_eq!(node, 3),
            other => panic!("expected delete effect, got {other:?}"),
        }
        assert_eq!(popup.select_after_refresh, Some(2));
    }

    #[test]
    fn deleting_an_on_path_row_selects_its_parent_after_the_refresh() {
        let session = session_with(
            vec![
                node(1, None, Role::User, 0, "ask", true),
                node(2, Some(1), Role::Assistant, 1, "reply", true),
            ],
            2,
        );
        let mut popup = popup_for(&session);
        popup.selected = 1;
        popup.update(TreeMessage::Delete);
        popup.update(TreeMessage::Delete);

        // The reload after the delete: node 2 and its subtree are gone.
        let reloaded = session_with(vec![node(1, None, Role::User, 0, "ask", true)], 1);
        popup.set_rows(&reloaded);
        assert_eq!(popup.rows.len(), 1);
        assert_eq!(
            popup.rows[popup.selected].node_id, 1,
            "the parent takes over the selection"
        );
        assert_eq!(popup.select_after_refresh, None, "the handover is one-shot");
    }

    #[test]
    fn busy_popup_is_view_only() {
        let session = session_with(
            vec![
                node(1, None, Role::User, 0, "ask", true),
                node(2, Some(1), Role::Assistant, 1, "reply", true),
                node(3, Some(2), Role::User, 2, "other", false),
            ],
            2,
        );
        let mut popup = popup_for(&session);
        popup.set_busy(true);
        assert_eq!(popup.selected, 1);
        assert!(
            popup
                .map_event(&key(KeyCode::Enter, Modifiers::NONE))
                .is_none(),
            "Enter does not fork while a turn runs"
        );
        assert!(
            popup
                .map_event(&key(KeyCode::Char('s'), Modifiers::NONE))
                .is_none(),
            "'s' does not toggle summarize while a turn runs"
        );
        assert!(
            popup
                .map_event(&key(KeyCode::Char('d'), Modifiers::NONE))
                .is_none(),
            "'d' does not arm deletion while a turn runs"
        );
        assert!(popup.update(TreeMessage::Fork).is_none());
        assert!(popup.update(TreeMessage::Delete).is_none());
        assert!(matches!(
            popup.map_event(&key(KeyCode::Escape, Modifiers::NONE)),
            Some(TreeMessage::Close)
        ));
        assert!(matches!(
            popup.map_event(&key(KeyCode::Down, Modifiers::NONE)),
            Some(TreeMessage::Next)
        ));
    }

    #[test]
    fn an_empty_path_marks_no_tip_and_selects_the_first_row() {
        let mut session = shuvarie_core::Transcript::new();
        session.nodes = vec![
            node(1, None, Role::User, 0, "ask", false),
            node(2, Some(1), Role::Assistant, 1, "reply", false),
        ];
        let popup = popup_for(&session);
        assert_eq!(popup.selected, 0);
        assert!(popup.rows.iter().all(|row| !row.is_tip));
    }

    #[test]
    fn busy_popup_unlocks_when_the_turn_ends() {
        let session = session_with(
            vec![
                node(1, None, Role::User, 0, "ask", true),
                node(2, Some(1), Role::Assistant, 1, "reply", true),
            ],
            2,
        );
        let mut popup = popup_for(&session);
        popup.set_busy(true);
        popup.set_busy(false);
        popup.selected = 1;
        assert!(matches!(
            popup.map_event(&key(KeyCode::Enter, Modifiers::NONE)),
            Some(TreeMessage::Fork)
        ));
        assert!(matches!(
            popup.update(TreeMessage::Fork),
            Some(TreeEffect::Fork {
                node: 2,
                summarize: false,
                after: true
            })
        ));
    }

    #[test]
    fn tool_rows_walk_to_their_reply_after_the_turn() {
        let mut replied = node(2, Some(1), Role::Assistant, 1, "reply", true);
        replied.tools.push(TreeNodeTool {
            name: "read_file".into(),
            ok: true,
            killed: false,
            worker: None,
        });
        let session = session_with(vec![node(1, None, Role::User, 0, "ask", true), replied], 2);
        let mut popup = popup_for(&session);
        popup.selected = 2; // the tool row under the reply
        popup.summarize = true;
        match popup.update(TreeMessage::Fork) {
            Some(TreeEffect::Fork {
                node,
                summarize,
                after,
            }) => {
                assert_eq!(node, 2, "tool rows target their reply");
                assert!(summarize);
                assert!(after, "tool rows walk after the turn, not before it");
            }
            other => panic!("expected fork effect, got {other:?}"),
        }
    }

    #[test]
    fn prompt_rows_fork_before_themselves_recalling_their_content() {
        let session = session_with(
            vec![
                node(1, None, Role::User, 0, "ask", true),
                node(2, Some(1), Role::Assistant, 1, "reply", true),
            ],
            2,
        );
        let mut popup = popup_for(&session);
        popup.selected = 0;
        match popup.update(TreeMessage::Fork) {
            Some(TreeEffect::Fork { node, after, .. }) => {
                assert_eq!(node, 1);
                assert!(!after, "prompt rows fork before themselves");
            }
            other => panic!("expected fork effect, got {other:?}"),
        }
    }

    #[test]
    fn busy_resets_a_pending_delete_confirmation() {
        let session = session_with(
            vec![
                node(1, None, Role::User, 0, "ask", true),
                node(2, Some(1), Role::Assistant, 1, "off", false),
            ],
            1,
        );
        let mut popup = popup_for(&session);
        popup.selected = 1;
        popup.update(TreeMessage::Delete);
        assert!(popup.confirm_delete);
        popup.set_busy(true);
        assert!(!popup.confirm_delete);
    }

    fn key(code: KeyCode, modifiers: Modifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn ctrl_n_and_ctrl_p_walk_the_rows() {
        let session = session_with(
            vec![
                node(1, None, Role::User, 0, "ask", true),
                node(2, Some(1), Role::Assistant, 1, "reply", true),
                node(3, Some(2), Role::User, 2, "other", false),
            ],
            2,
        );
        let mut popup = popup_for(&session);
        assert_eq!(popup.selected, 1, "opens on the path tail");
        assert!(matches!(
            popup.map_event(&key(KeyCode::Char('n'), Modifiers::CONTROL)),
            Some(TreeMessage::Next)
        ));
        popup.update(TreeMessage::Next);
        assert_eq!(popup.selected, 2);
        assert!(matches!(
            popup.map_event(&key(KeyCode::Char('p'), Modifiers::CONTROL)),
            Some(TreeMessage::Prev)
        ));
        popup.update(TreeMessage::Prev);
        assert_eq!(popup.selected, 1);
    }

    #[test]
    fn ctrl_keys_do_not_fire_actions_or_delete() {
        let session = session_with(
            vec![
                node(1, None, Role::User, 0, "ask", true),
                node(2, Some(1), Role::Assistant, 1, "off", false),
            ],
            1,
        );
        let popup = popup_for(&session);
        assert!(
            popup
                .map_event(&key(KeyCode::Char('d'), Modifiers::CONTROL))
                .is_none(),
            "Ctrl+D is not the delete verb"
        );
        assert!(
            popup
                .map_event(&key(KeyCode::Char('s'), Modifiers::CONTROL))
                .is_none(),
            "Ctrl+S is not the summarize toggle"
        );
        assert!(
            popup
                .map_event(&key(KeyCode::Char('x'), Modifiers::CONTROL))
                .is_none(),
        );
        let mut popup = popup_for(&session);
        popup.selected = 1;
        popup.update(TreeMessage::Delete);
        assert!(popup.confirm_delete);
        assert!(
            popup
                .map_event(&key(KeyCode::Char('n'), Modifiers::CONTROL))
                .is_none(),
            "the delete confirmation accepts only Enter and Esc"
        );
    }
}
