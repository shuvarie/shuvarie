//! The channel picker: the daemon's durable catalogue, one row per channel.
//!
//! What is listed here is *not* this client's tabs but what the server knows: every
//! channel in the database, across workspaces, whether or not anything is attached to
//! it (`docs/designs/server-client.md`, phase 4 — "picker and welcome screen read the
//! durable catalogue: recent projects, channels across workspaces, children under
//! their root"). A tab strip answers "what am I watching"; this answers "what exists",
//! which is why the rows are [`shuvarie_ipc::ChannelEntry`] and not a core summary.
//!
//! Two consequences shape the code below:
//!
//! - **The catalogue is the server's, and fetching it is the App's job.** [`SessionPicker::open`]
//!   only raises the dialog and reports that it is loading; the App asks the daemon and
//!   answers with [`SessionPicker::set_catalogue`], the same shape as every other popup
//!   that waits on an effect.
//! - **Children are drawn under their root**, not beside it. A worker channel is a real
//!   channel with its own transcript, but as a row it belongs beneath the channel that
//!   spawned it, so the list is ordered as a forest rather than a flat recency feed.
//!
//! Rows are still selectable when *hosted*: attaching to a channel the server is already
//! hosting is exactly how a client *watches* it, so only deletion is refused.

use std::collections::{HashMap, HashSet};

use ratatui::layout::Constraint::{Length, Min};
use ratatui::prelude::*;
use ratatui::widgets::{List, ListItem, Paragraph};
use shuvarie_ipc::ChannelEntry;
use termina::event::{KeyCode, KeyEvent};

use crate::tui::utils::ctrl;

use super::list::{render_list_item_dim, render_list_item_line, scroll_offset_for};
use super::search::{Search, SearchMessage};
use super::{add_provider::centered_rect, popup, theme};

/// The prefix a row that hangs off the row above it is drawn with.
const CHILD_PREFIX: &str = "  └ ";

pub enum SessionPickerMessage {
    Search(SearchMessage),
    Next,
    Prev,
    Select,
    ToggleDelete,
    CancelDelete,
    NewSession,
    Close,
    /// Re-read the catalogue from the daemon (`Ctrl+R`): a channel another client
    /// created or deleted, or one whose host came up or went away.
    Reload,
    Resize {
        viewport_height: u16,
    },
}

#[derive(Debug, PartialEq)]
pub enum SessionPickerEffect {
    LoadSession {
        id: uuid::Uuid,
    },
    DeleteSession {
        id: uuid::Uuid,
    },
    NewSession,
    Close,
    /// Ask the daemon for the catalogue. The picker never fetches: the App owns the
    /// control plane, so opening the dialog and refreshing it are both "please send
    /// `Catalogue`" and the reply arrives as [`SessionPicker::set_catalogue`].
    LoadCatalogue,
}

pub struct SessionPicker {
    pub open: bool,
    /// The daemon's catalogue in the order the rows are drawn: each root — a channel
    /// with no parent, or one whose parent the catalogue does not list — newest first,
    /// with its children beneath it, recursively.
    pub channels: Vec<ChannelEntry>,
    /// The query row the dialog opens with focused; every channel's title *and* its
    /// `@{name}` handle are matched against it, best match first.
    pub search: Search,
    /// The indices into `channels` the query keeps, in display order. The list renders
    /// this, not `channels`: the unfiltered order is what "no query" means, so an empty
    /// query keeps it whole.
    matches: Vec<usize>,
    /// Position within `matches` — the row the highlight is on.
    pub selected: usize,
    pub offset: usize,
    viewport_height: u16,
    pub confirm_delete: bool,
    pub active_id: Option<uuid::Uuid>,
    pub loading: bool,
}

impl SessionPicker {
    pub fn new() -> Self {
        Self {
            open: false,
            channels: Vec::new(),
            search: Search::new(),
            matches: Vec::new(),
            selected: 0,
            offset: 0,
            viewport_height: 0,
            confirm_delete: false,
            active_id: None,
            loading: false,
        }
    }

    /// Raises the dialog. It carries no rows yet — the previous catalogue is dropped so
    /// nothing stale is on screen while the new one is in flight, and `loading` says why
    /// the list is empty. The App follows this with a `LoadCatalogue` fetch of its own.
    pub fn open(&mut self, active_id: Option<uuid::Uuid>) {
        self.open = true;
        self.channels.clear();
        self.search.clear();
        self.matches.clear();
        self.selected = 0;
        self.offset = 0;
        self.confirm_delete = false;
        self.active_id = active_id;
        self.loading = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.search.clear();
        self.confirm_delete = false;
        self.loading = false;
    }

    /// Installs the catalogue the daemon answered with: the rows are put in draw order
    /// and re-ranked against whatever query is already typed.
    pub fn set_catalogue(&mut self, channels: Vec<ChannelEntry>) {
        // `Ctrl+R` re-reads the catalogue under the same dialog, so the highlight has to
        // survive a reorder: it is remembered by channel, not by row number.
        let selected = self.selected_channel().map(|channel| channel.id);
        self.channels = channels;
        self.loading = false;
        self.order_rows();
        self.rebuild();
        if let Some(id) = selected
            && let Some(pos) = self.matches.iter().position(|i| self.channels[*i].id == id)
        {
            self.selected = pos;
            self.recompute_offset();
        }
    }

    /// The channel the highlight is on. `None` while nothing matches the query.
    fn selected_channel(&self) -> Option<&ChannelEntry> {
        self.matches.get(self.selected).map(|i| &self.channels[*i])
    }

    /// Whether `channel` hangs off another row in the list. A parent the catalogue no
    /// longer holds is not drawn at all, so its child is a root and is drawn as one.
    fn has_parent(&self, channel: &ChannelEntry) -> bool {
        channel
            .parent_id
            .is_some_and(|parent| self.channels.iter().any(|c| c.id == parent))
    }

    /// The channel to show after `id` is gone: the one below it in the list on screen,
    /// else the one above it. A filtered list answers with a filtered successor — the
    /// deleted channel's neighbours are the rows the user was looking at.
    pub fn channel_after(&self, id: uuid::Uuid) -> Option<uuid::Uuid> {
        let idx = self
            .matches
            .iter()
            .position(|i| self.channels[*i].id == id)?;
        let next = idx + 1;
        if next < self.matches.len() {
            Some(self.channels[self.matches[next]].id)
        } else if idx > 0 {
            Some(self.channels[self.matches[idx - 1]].id)
        } else {
            None
        }
    }

    /// Puts `channels` in draw order: roots by recency, each followed by its subtree,
    /// each level also newest first.
    ///
    /// The catalogue is flat — every row names its `parent_id` — so the tree is built
    /// here rather than asked for. Recency still decides the order *within* a level, so
    /// a workspace's recent work stays at the top; nesting only overrides the interleaving
    /// between a root and its children.
    fn order_rows(&mut self) {
        let present: HashSet<uuid::Uuid> = self.channels.iter().map(|c| c.id).collect();
        let mut children: HashMap<uuid::Uuid, Vec<usize>> = HashMap::new();
        let mut roots: Vec<usize> = Vec::new();
        for (index, channel) in self.channels.iter().enumerate() {
            match channel.parent_id {
                // A channel naming itself as its parent would be its own subtree; treat
                // that as the malformed row it is and root it.
                Some(parent) if parent != channel.id && present.contains(&parent) => {
                    children.entry(parent).or_default().push(index);
                }
                _ => roots.push(index),
            }
        }
        recent_first(&mut roots, &self.channels);
        for kids in children.values_mut() {
            recent_first(kids, &self.channels);
        }

        // A pre-order walk off the roots, children pushed deepest-last so a root's
        // subtree is drawn before the next root. `visited` is what makes a malformed
        // parent chain terminate: a row is appended once, however many paths reach it.
        let mut order: Vec<usize> = Vec::with_capacity(self.channels.len());
        let mut visited: HashSet<uuid::Uuid> = HashSet::new();
        let mut stack: Vec<usize> = roots.iter().rev().copied().collect();
        loop {
            while let Some(index) = stack.pop() {
                if !visited.insert(self.channels[index].id) {
                    continue;
                }
                order.push(index);
                if let Some(kids) = children.get(&self.channels[index].id) {
                    stack.extend(kids.iter().rev().copied());
                }
            }
            // Rows no root reaches are a parent chain that loops back on itself. Nothing
            // is a root there, so they enter the walk as roots of their own, newest
            // first, and the tree below each is drawn the same way.
            let mut orphans: Vec<usize> = (0..self.channels.len())
                .filter(|index| !visited.contains(&self.channels[*index].id))
                .collect();
            if orphans.is_empty() {
                break;
            }
            recent_first(&mut orphans, &self.channels);
            stack = orphans.into_iter().rev().collect();
        }

        let channels = std::mem::take(&mut self.channels);
        self.channels = order
            .into_iter()
            .map(|index| channels[index].clone())
            .collect();
    }

    /// Re-rank the channels against the query, keeping the highlight on the channel it
    /// was on whenever that channel survives the narrower list — a keystroke that only
    /// appends narrows, and jumping to the top would lose the channel being typed
    /// towards.
    fn rebuild(&mut self) {
        let previous = self.matches.get(self.selected).copied();
        // One haystack of title and handle: the query has to find a channel either way,
        // since a handle is what the transcript's `@`-mentions use and a title is often
        // a sentence of the first prompt.
        self.matches = self.search.filter_indices(self.channels.len(), |i| {
            let channel = &self.channels[i];
            format!("{} {}", channel.title, channel.name)
        });
        self.selected = previous
            .and_then(|channel| self.matches.iter().position(|i| *i == channel))
            .unwrap_or(0);
        self.offset = 0;
        self.recompute_offset();
    }

    fn next(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + 1).min(self.matches.len() - 1);
            self.recompute_offset();
        }
    }

    fn prev(&mut self) {
        if !self.matches.is_empty() {
            self.selected = self.selected.saturating_sub(1);
            self.recompute_offset();
        }
    }

    fn recompute_offset(&mut self) {
        let vh = self.viewport_height as usize;
        let len = self.matches.len();
        self.offset = scroll_offset_for(self.selected, self.offset, vh, len);
    }

    pub fn map_event(&self, key: &KeyEvent) -> Option<SessionPickerMessage> {
        if self.confirm_delete {
            return match key.code {
                KeyCode::Char('d') if ctrl(key) => Some(SessionPickerMessage::ToggleDelete),
                KeyCode::Escape => Some(SessionPickerMessage::CancelDelete),
                _ => None,
            };
        }
        if ctrl(key) {
            return match key.code {
                KeyCode::Char('n') => Some(SessionPickerMessage::Next),
                KeyCode::Char('p') => Some(SessionPickerMessage::Prev),
                KeyCode::Char('d') => Some(SessionPickerMessage::ToggleDelete),
                // The query row owns every plain character, so "new" and "refresh" need
                // a chord: `Ctrl+O` opens a channel without one to resume, `Ctrl+R`
                // re-reads the catalogue under the dialog.
                KeyCode::Char('o') => Some(SessionPickerMessage::NewSession),
                KeyCode::Char('r') => Some(SessionPickerMessage::Reload),
                _ => None,
            };
        }
        match key.code {
            KeyCode::Escape => Some(SessionPickerMessage::Close),
            KeyCode::Down => Some(SessionPickerMessage::Next),
            KeyCode::Up => Some(SessionPickerMessage::Prev),
            KeyCode::Enter => Some(SessionPickerMessage::Select),
            KeyCode::Backspace => Some(SessionPickerMessage::Search(SearchMessage::Backspace)),
            KeyCode::Char(c) => Some(SessionPickerMessage::Search(SearchMessage::Input(c))),
            _ => None,
        }
    }

    pub fn update(&mut self, msg: SessionPickerMessage) -> Option<SessionPickerEffect> {
        if !self.open && !matches!(msg, SessionPickerMessage::Close) {
            return None;
        }
        match msg {
            SessionPickerMessage::Close => {
                self.close();
                Some(SessionPickerEffect::Close)
            }
            SessionPickerMessage::Search(m) => {
                self.search.update(m);
                self.rebuild();
                None
            }
            SessionPickerMessage::Next => {
                self.next();
                None
            }
            SessionPickerMessage::Prev => {
                self.prev();
                None
            }
            SessionPickerMessage::Select => {
                // A hosted channel is *attachable*, not locked: attaching to one is how a
                // client watches a turn it does not own.
                let id = self.selected_channel()?.id;
                self.close();
                Some(SessionPickerEffect::LoadSession { id })
            }
            SessionPickerMessage::ToggleDelete => {
                let channel = self.selected_channel()?;
                if channel.hosted {
                    return None;
                }
                if self.confirm_delete {
                    let id = channel.id;
                    self.confirm_delete = false;
                    Some(SessionPickerEffect::DeleteSession { id })
                } else {
                    self.confirm_delete = true;
                    None
                }
            }
            SessionPickerMessage::CancelDelete => {
                self.confirm_delete = false;
                None
            }
            SessionPickerMessage::NewSession => {
                self.close();
                Some(SessionPickerEffect::NewSession)
            }
            SessionPickerMessage::Reload => {
                // The rows on screen stay up until the reply replaces them, so a refresh
                // does not flash an empty list.
                self.loading = true;
                Some(SessionPickerEffect::LoadCatalogue)
            }
            SessionPickerMessage::Resize { viewport_height } => {
                if self.viewport_height != viewport_height {
                    self.viewport_height = viewport_height;
                    self.recompute_offset();
                }
                None
            }
        }
    }

    pub fn view(&self, frame: &mut Frame<'_>, area: Rect, dimmed: bool) {
        if !self.open {
            return;
        }
        let popup = centered_rect(64, 36, area);
        popup::dialog(frame, popup, "Channels", dimmed, |inner, buf| {
            let [query_area, list_area, hint_area] =
                Layout::vertical([Length(1), Min(0), Length(1)]).areas(inner);

            self.search.view(buf, query_area, "Type to filter channels");

            if self.loading && self.channels.is_empty() {
                Paragraph::new(Line::from(vec![
                    super::spinner::spinner(),
                    Span::raw(" Loading channels...").fg(theme::text_muted()),
                ]))
                .render(list_area, buf);
            } else if self.matches.is_empty() && !self.search.is_empty() {
                Paragraph::new(Span::raw("  no matching channel").fg(theme::text_muted()))
                    .render(list_area, buf);
            } else {
                let offset = scroll_offset_for(
                    self.selected,
                    self.offset,
                    list_area.height as usize,
                    self.matches.len(),
                );
                let visible: Vec<ListItem> = self
                    .matches
                    .iter()
                    .enumerate()
                    .skip(offset)
                    .take(list_area.height as usize)
                    .map(|(idx, channel)| {
                        let channel = &self.channels[*channel];
                        let marker = theme::active_marker(Some(channel.id) == self.active_id);
                        let nest = if self.has_parent(channel) {
                            CHILD_PREFIX
                        } else {
                            ""
                        };
                        let head = format!(
                            "{marker}{nest}{} · {} msgs",
                            channel.title, channel.message_count
                        );
                        if channel.hosted {
                            // The whole row goes quiet: hosted means a turn is running
                            // elsewhere, which is context for the row, not a warning.
                            render_list_item_dim(
                                format!("{head} · @{} · in use", channel.name),
                                idx == self.selected,
                            )
                        } else {
                            // `render_list_item_line` is the span-wise half of the pair in
                            // `list`: the handle is dimmed rather than the whole row.
                            render_list_item_line(
                                Line::from(vec![
                                    Span::raw(head).fg(theme::text()),
                                    Span::raw(format!(" · @{}", channel.name))
                                        .fg(theme::text_muted()),
                                ]),
                                idx == self.selected,
                            )
                        }
                    })
                    .collect();
                Widget::render(List::new(visible), list_area, buf);
            }

            let hint = if self.confirm_delete {
                theme::help_line(&[("Ctrl+D", "confirm delete"), ("Esc", "cancel")])
            } else if self.channels.is_empty() {
                theme::help_line(&[("Ctrl+O", "new channel"), ("Esc", "close")])
            } else {
                theme::help_line(&[
                    ("Enter", "open"),
                    ("Ctrl+D", "delete"),
                    ("Ctrl+O", "new"),
                    ("Ctrl+R", "refresh"),
                    ("Esc", "close"),
                ])
            };
            Paragraph::new(hint)
                .fg(theme::text_muted())
                .render(hint_area, buf);
        });
    }
}

impl Default for SessionPicker {
    fn default() -> Self {
        Self::new()
    }
}

/// Orders one level of the tree: newest first, ties broken by id so a reload never
/// reshuffles rows that did not move.
fn recent_first(indices: &mut [usize], channels: &[ChannelEntry]) {
    indices.sort_by(|a, b| {
        let (a, b) = (&channels[*a], &channels[*b]);
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use termina::event::Modifiers;

    /// One catalogue row. `updated_at_ms` is the only field the ordering reads; the rest
    /// is what the daemon always fills in.
    fn channel(name: &str, title: &str, updated_at_ms: i64) -> ChannelEntry {
        ChannelEntry {
            id: uuid::Uuid::now_v7(),
            name: name.to_string(),
            title: title.to_string(),
            workspace: PathBuf::from("/home/me/proj"),
            parent_id: None,
            kind: "root".to_string(),
            approval: "ask".to_string(),
            updated_at_ms,
            message_count: 3,
            hosted: false,
        }
    }

    /// `child` as a worker channel hanging off `parent`.
    fn child_of(parent: &ChannelEntry, child: ChannelEntry) -> ChannelEntry {
        ChannelEntry {
            parent_id: Some(parent.id),
            kind: "worker".to_string(),
            ..child
        }
    }

    /// The same row with a live host behind it.
    fn hosted(channel: ChannelEntry) -> ChannelEntry {
        ChannelEntry {
            hosted: true,
            ..channel
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, Modifiers::NONE)
    }

    fn ctrl_key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), Modifiers::CONTROL)
    }

    /// A picker holding `channels`, opened the way the app opens it and answered with
    /// the catalogue the way the daemon does.
    fn picker(channels: Vec<ChannelEntry>) -> SessionPicker {
        let mut picker = SessionPicker::new();
        picker.open(None);
        picker.set_catalogue(channels);
        picker
    }

    fn visible_names(picker: &SessionPicker) -> Vec<String> {
        picker
            .matches
            .iter()
            .map(|i| picker.channels[*i].name.clone())
            .collect()
    }

    fn visible_titles(picker: &SessionPicker) -> Vec<String> {
        picker
            .matches
            .iter()
            .map(|i| picker.channels[*i].title.clone())
            .collect()
    }

    fn type_query(picker: &mut SessionPicker, query: &str) {
        for c in query.chars() {
            picker.update(SessionPickerMessage::Search(SearchMessage::Input(c)));
        }
    }

    #[test]
    fn the_catalogue_replaces_the_loading_state() {
        let mut picker = SessionPicker::new();
        picker.open(None);
        assert!(picker.loading, "an open dialog waits for the catalogue");
        assert!(picker.channels.is_empty());
        picker.set_catalogue(vec![channel("brisk-falcon", "a channel", 1)]);
        assert!(!picker.loading);
        assert_eq!(visible_names(&picker), vec!["brisk-falcon"]);
    }

    #[test]
    fn children_are_drawn_under_their_parent_not_as_siblings() {
        let root = channel("brisk-falcon", "refactor the parser", 100);
        // Newer than both roots, and it still belongs under its parent.
        let child = child_of(&root, channel("quiet-otter", "the worker", 900));
        let grandchild = child_of(&child, channel("still-heron", "a sub-worker", 50));
        let other = channel("calm-heron", "fix flaky test", 500);

        // The catalogue arrives flat, in no particular order.
        let picker = picker(vec![grandchild, other, child, root]);

        assert_eq!(
            visible_names(&picker),
            vec!["calm-heron", "brisk-falcon", "quiet-otter", "still-heron"],
            "roots by recency, each immediately followed by its whole subtree"
        );
    }

    #[test]
    fn a_child_whose_parent_is_absent_is_drawn_as_a_root() {
        let gone = uuid::Uuid::now_v7();
        let orphan = ChannelEntry {
            parent_id: Some(gone),
            kind: "worker".to_string(),
            ..channel("quiet-otter", "a worker with no root left", 800)
        };
        let root = channel("brisk-falcon", "a root", 100);

        let picker = picker(vec![root, orphan]);

        assert_eq!(
            visible_names(&picker),
            vec!["quiet-otter", "brisk-falcon"],
            "the orphan takes part in the root order by recency"
        );
        for channel in &picker.channels {
            assert!(
                !picker.has_parent(channel),
                "nothing to nest under is not nested"
            );
        }
    }

    #[test]
    fn a_cyclic_parent_chain_lists_every_channel_once() {
        // Two rows naming each other: no root at all, so the walk has to start
        // somewhere else rather than looping or dropping them.
        let mut first = channel("brisk-falcon", "first", 10);
        let mut second = channel("calm-heron", "second", 20);
        first.parent_id = Some(second.id);
        second.parent_id = Some(first.id);

        let picker = picker(vec![first, second]);

        let names = visible_names(&picker);
        assert_eq!(names.len(), 2, "both rows survive the malformed chain");
        assert!(names.contains(&"brisk-falcon".to_string()));
        assert!(names.contains(&"calm-heron".to_string()));
    }

    #[test]
    fn typing_a_query_narrows_the_list_to_matching_titles() {
        let mut picker = picker(vec![
            channel("brisk-falcon", "refactor the parser", 300),
            channel("calm-heron", "add a search box", 200),
            channel("quiet-otter", "fix flaky test", 100),
        ]);
        assert_eq!(
            visible_titles(&picker).len(),
            3,
            "no query lists everything"
        );

        type_query(&mut picker, "search");
        assert_eq!(visible_titles(&picker), vec!["add a search box"]);

        // Backspace widens the list again — the query is the only filter.
        while !picker.search.is_empty() {
            picker.update(SessionPickerMessage::Search(SearchMessage::Backspace));
        }
        assert_eq!(visible_titles(&picker).len(), 3);
    }

    #[test]
    fn a_query_matches_a_handle_as_well_as_a_title() {
        let mut picker = picker(vec![
            channel("brisk-falcon", "refactor the parser", 300),
            channel("calm-heron", "fix flaky test", 200),
        ]);

        // The handle is what `@`-mentions use, so typing it has to find the channel.
        type_query(&mut picker, "quiet-otter");
        assert!(visible_names(&picker).is_empty(), "nobody has that handle");

        picker.update(SessionPickerMessage::Search(SearchMessage::Clear));
        type_query(&mut picker, "brisk");
        assert_eq!(visible_names(&picker), vec!["brisk-falcon"]);

        // ...and a word of the title still works.
        picker.update(SessionPickerMessage::Search(SearchMessage::Clear));
        type_query(&mut picker, "flaky");
        assert_eq!(visible_names(&picker), vec!["calm-heron"]);
    }

    #[test]
    fn a_plain_n_is_a_search_character_and_ctrl_o_starts_a_channel() {
        let picker = picker(vec![channel("brisk-falcon", "one", 1)]);
        let typed = picker.map_event(&key(KeyCode::Char('n'))).expect("mapped");
        assert!(matches!(
            typed,
            SessionPickerMessage::Search(SearchMessage::Input('n'))
        ));
        let new = picker.map_event(&ctrl_key('o')).expect("mapped");
        assert!(matches!(new, SessionPickerMessage::NewSession));
    }

    #[test]
    fn ctrl_r_asks_the_daemon_for_the_catalogue_again() {
        let mut picker = picker(vec![channel("brisk-falcon", "one", 1)]);
        let reload = picker.map_event(&ctrl_key('r')).expect("mapped");
        assert!(matches!(reload, SessionPickerMessage::Reload));
        assert_eq!(
            picker.update(reload),
            Some(SessionPickerEffect::LoadCatalogue)
        );
        assert!(picker.open, "a refresh keeps the dialog up");
        assert!(picker.loading, "the reply is what ends the load");
    }

    #[test]
    fn the_highlight_follows_its_channel_through_a_narrower_query() {
        let mut picker = picker(vec![
            channel("brisk-falcon", "alpha", 300),
            channel("calm-heron", "beta", 200),
            channel("quiet-otter", "gamma", 100),
        ]);
        picker.update(SessionPickerMessage::Next);
        picker.update(SessionPickerMessage::Next);
        let gamma = picker.selected_channel().expect("a selection").id;

        // A query that keeps the highlighted channel leaves the highlight on it.
        type_query(&mut picker, "gam");
        assert_eq!(
            picker.selected_channel().expect("still selected").id,
            gamma,
            "narrowing keeps the row being typed towards"
        );

        // A query that drops it falls back to the best match.
        picker.update(SessionPickerMessage::Search(SearchMessage::Clear));
        type_query(&mut picker, "bet");
        assert_eq!(visible_titles(&picker), vec!["beta"]);
        assert_eq!(
            picker.selected, 0,
            "a dropped highlight falls back to the first row"
        );
    }

    #[test]
    fn selecting_opens_the_visible_row() {
        let mut picker = picker(vec![
            channel("brisk-falcon", "alpha", 300),
            channel("calm-heron", "beta", 200),
        ]);
        type_query(&mut picker, "bet");
        let Some(SessionPickerEffect::LoadSession { id }) =
            picker.update(SessionPickerMessage::Select)
        else {
            panic!("the filtered row opens");
        };
        assert_eq!(id, picker.channels[1].id);
        assert!(!picker.open, "opening a channel closes the dialog");
    }

    #[test]
    fn a_hosted_channel_can_be_watched() {
        let mut picker = picker(vec![hosted(channel("brisk-falcon", "running", 1))]);
        let Some(SessionPickerEffect::LoadSession { id }) =
            picker.update(SessionPickerMessage::Select)
        else {
            panic!("attaching to a hosted channel is how a client watches it");
        };
        assert_eq!(id, picker.channels[0].id);
        assert!(!picker.open);
    }

    #[test]
    fn a_hosted_channel_cannot_be_deleted() {
        let mut picker = picker(vec![hosted(channel("brisk-falcon", "running", 1))]);
        assert!(
            picker.update(SessionPickerMessage::ToggleDelete).is_none(),
            "the daemon is hosting it"
        );
        assert!(!picker.confirm_delete, "and nothing is armed");
    }

    #[test]
    fn deleting_needs_a_second_ctrl_d_and_targets_the_visible_row() {
        let mut picker = picker(vec![
            channel("brisk-falcon", "alpha", 300),
            channel("calm-heron", "beta", 200),
        ]);
        type_query(&mut picker, "bet");
        assert!(picker.update(SessionPickerMessage::ToggleDelete).is_none());
        assert!(picker.confirm_delete);
        let Some(SessionPickerEffect::DeleteSession { id }) =
            picker.update(SessionPickerMessage::ToggleDelete)
        else {
            panic!("the second press deletes");
        };
        assert_eq!(id, picker.channels[1].id, "the row shown, not row 0");
        assert!(!picker.confirm_delete);
    }

    #[test]
    fn the_successor_of_a_deleted_channel_comes_from_the_list_on_screen() {
        let mut picker = picker(vec![
            channel("brisk-falcon", "plan one", 300),
            channel("calm-heron", "plan two", 200),
            channel("quiet-otter", "other", 100),
        ]);
        // Newest first, and `plan` keeps the two at the top of the list.
        type_query(&mut picker, "plan");
        assert_eq!(visible_titles(&picker), vec!["plan one", "plan two"]);
        let first = picker.channels[0].id;
        let second = picker.channels[1].id;

        // The neighbour below wins...
        assert_eq!(picker.channel_after(first), Some(second));
        // ...and the last visible row falls back to the one above it, never to a row
        // the query filtered out.
        assert_eq!(picker.channel_after(second), Some(first));
        assert_eq!(picker.channel_after(uuid::Uuid::now_v7()), None);
    }

    #[test]
    fn reopening_clears_the_previous_query() {
        let mut picker = picker(vec![
            channel("brisk-falcon", "alpha", 300),
            channel("calm-heron", "beta", 200),
        ]);
        type_query(&mut picker, "alpha");
        assert!(picker.update(SessionPickerMessage::Close).is_some());
        picker.open(None);
        assert!(picker.search.is_empty(), "a fresh open is unfiltered");
        picker.set_catalogue(vec![
            channel("brisk-falcon", "alpha", 300),
            channel("calm-heron", "beta", 200),
        ]);
        assert_eq!(visible_titles(&picker).len(), 2);
    }
}
