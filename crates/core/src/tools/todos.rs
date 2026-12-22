//! The session todo list: the `todo` agent tool plus its shared state.
//!
//! Todos are grouped into chapters — one list per phase of work. A session
//! starts on an empty, untitled chapter 1; `new` names it rather than leaving
//! an empty chapter behind, and once it holds work it starts a fresh chapter
//! instead (the old list is kept as a previous chapter). `switch` makes an
//! earlier chapter current again. Only the current chapter can be changed, and
//! it is the one surfaced to the user in the chat pane, the sidebar, and the
//! `/todo` popup.
//!
//! Item ids come from one session-wide counter, so they stay unique across
//! chapters: a stale id from a previous chapter never aliases an item in the
//! current one — it just isn't found.
//!
//! Chapters are derived state — they are never persisted on their own. They
//! are replayed from the persisted `todo` tool-call records whenever a session
//! is loaded, undone, redone, or resumed, and a fresh state is computed at
//! every send from the session's tool records.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use shuvarie_llm::{Tool, ToolContext, ToolExecutionError, ToolOutput};

use crate::tool_record::ToolRecord;

const MAX_TODOS: usize = 100;
const MAX_CHAPTERS: usize = 50;
const MAX_TEXT_CHARS: usize = 500;
const MAX_TITLE_CHARS: usize = 80;
const TOOL_NAME: &str = "todo";
/// The chapter a fresh session starts on.
const FIRST_CHAPTER: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TodoStatus {
    Pending,
    InProgress,
    Done,
}

impl TodoStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TodoStatus::Pending => "pending",
            TodoStatus::InProgress => "in_progress",
            TodoStatus::Done => "done",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(TodoStatus::Pending),
            "in_progress" => Some(TodoStatus::InProgress),
            "done" => Some(TodoStatus::Done),
            _ => None,
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            TodoStatus::Pending => " ",
            TodoStatus::InProgress => "~",
            TodoStatus::Done => "x",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoItem {
    pub id: u64,
    pub text: String,
    pub status: TodoStatus,
}

/// One todo list. Chapters are identified by a stable, monotonic `id`; the
/// session starts on chapter 1 and never drops one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoChapter {
    pub id: u64,
    pub title: String,
    pub items: Vec<TodoItem>,
}

impl TodoChapter {
    fn new(id: u64, title: impl Into<String>) -> Self {
        Self {
            id,
            title: title.into(),
            items: Vec::new(),
        }
    }
}

/// The chapter a rendered tool output belongs to: the id and title its
/// `Chapter N "title"` header carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterRef {
    pub id: u64,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TodoOp {
    Add {
        text: String,
        status: TodoStatus,
    },
    Update {
        id: u64,
        text: Option<String>,
        status: Option<TodoStatus>,
    },
    Remove {
        id: u64,
    },
    List,
    /// Start a new chapter and make it current; the previous one is kept.
    New {
        title: String,
    },
    /// Make an existing chapter current.
    Switch {
        chapter: u64,
    },
    /// Retitle the current chapter.
    Rename {
        title: String,
    },
    /// List every chapter with its counts (a read-only view).
    Chapters,
}

/// Which list section the tool output ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TodoView {
    Chapter,
    Chapters,
}

#[derive(Debug)]
pub struct TodoOutcome {
    pub summary: String,
    pub board: TodoBoard,
    pub view: TodoView,
}

/// Parse one flat operation object into a [`TodoOp`]. Lenient about missing optional
/// fields, strict about the ones the operation needs.
pub fn parse_op(args: &Value) -> Result<TodoOp, String> {
    let op = args
        .get("op")
        .and_then(Value::as_str)
        .ok_or("missing string argument 'op'")?;
    match op {
        "add" => {
            let text = clean_text(str_arg(args, "text")?)?;
            let status = status_arg(args)?.unwrap_or(TodoStatus::Pending);
            Ok(TodoOp::Add { text, status })
        }
        "update" => {
            let id = int_arg(args, "id")?;
            let text = match args.get("text") {
                Some(Value::String(raw)) => Some(clean_text(raw)?),
                Some(Value::Null) | None => None,
                Some(_) => return Err("argument 'text' must be a string".into()),
            };
            let status = status_arg(args)?;
            if text.is_none() && status.is_none() {
                return Err("update needs a 'text' or 'status' argument".into());
            }
            Ok(TodoOp::Update { id, text, status })
        }
        "remove" => Ok(TodoOp::Remove {
            id: int_arg(args, "id")?,
        }),
        "list" => Ok(TodoOp::List),
        "new" => Ok(TodoOp::New {
            title: clean_title(str_arg(args, "title")?)?,
        }),
        "switch" => Ok(TodoOp::Switch {
            chapter: int_arg(args, "chapter")?,
        }),
        "rename" => Ok(TodoOp::Rename {
            title: clean_title(str_arg(args, "title")?)?,
        }),
        "chapters" => Ok(TodoOp::Chapters),
        other => Err(format!(
            "unknown op '{other}' (expected add, update, remove, list, new, switch, rename, or chapters)"
        )),
    }
}

/// Parse the tool arguments into a sequence of [`TodoOp`]s. A batch is passed
/// as `items` (an array of per-op objects, applied in order); without it, the
/// flat top-level arguments describe a single operation.
pub fn parse_ops(args: &Value) -> Result<Vec<TodoOp>, String> {
    match args.get("items") {
        Some(Value::Array(entries)) if entries.is_empty() => {
            Err("argument 'items' cannot be empty (use op 'list' to show the list)".into())
        }
        Some(Value::Array(entries)) => entries.iter().map(parse_op).collect(),
        Some(_) => Err("argument 'items' must be an array of operations".into()),
        None => Ok(vec![parse_op(args)?]),
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument '{key}'"))
}

fn int_arg(args: &Value, key: &str) -> Result<u64, String> {
    args.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("missing integer argument '{key}'"))
}

fn status_arg(args: &Value) -> Result<Option<TodoStatus>, String> {
    match args.get("status") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => TodoStatus::parse(raw).map(Some).ok_or_else(|| {
            format!("unknown status '{raw}' (expected pending, in_progress, or done)")
        }),
        Some(_) => Err("argument 'status' must be a string".into()),
    }
}

/// Collapse whitespace so a todo never spans rows in the list display.
fn one_line(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_text(raw: &str) -> Result<String, String> {
    let text = one_line(raw);
    if text.is_empty() {
        return Err("todo text cannot be empty".into());
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(format!("todo text exceeds {MAX_TEXT_CHARS} chars"));
    }
    Ok(text)
}

/// Normalize a chapter title. Double quotes become single ones so the title
/// round-trips through the `Chapter N "title"` display header.
fn clean_title(raw: &str) -> Result<String, String> {
    let title = one_line(raw).replace('"', "'");
    if title.is_empty() {
        return Err("chapter title cannot be empty".into());
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(format!("chapter title exceeds {MAX_TITLE_CHARS} chars"));
    }
    Ok(title)
}

/// Apply one operation to the state. `Ok(None)` for the read-only ops
/// (`list`, `chapters`). Only the current chapter's items are ever touched.
fn apply_op(inner: &mut TodoInner, op: &TodoOp) -> Result<Option<String>, String> {
    /// A chapter that holds neither a title nor an item: the state a session
    /// starts in, and the one `new` reuses rather than leaving behind.
    fn is_pristine(chapter: &TodoChapter) -> bool {
        chapter.title.is_empty() && chapter.items.is_empty()
    }

    let unknown_id = |id: u64, chapter: u64| {
        format!("unknown todo id {id} in chapter {chapter} (ids are session-wide, not per chapter)")
    };

    match op {
        TodoOp::Add { text, status } => {
            if inner.current().items.len() >= MAX_TODOS {
                return Err(format!("the chapter is full ({MAX_TODOS} items)"));
            }
            let id = inner.next_item_id;
            inner.next_item_id += 1;
            inner.current_mut().items.push(TodoItem {
                id,
                text: text.clone(),
                status: *status,
            });
            Ok(Some(format!("Added #{id} \"{text}\"")))
        }
        TodoOp::Update { id, text, status } => {
            let chapter = inner.current().id;
            let item = inner
                .current_mut()
                .items
                .iter_mut()
                .find(|i| i.id == *id)
                .ok_or_else(|| unknown_id(*id, chapter))?;
            let mut parts: Vec<String> = Vec::new();
            if let Some(t) = text {
                item.text = t.clone();
                parts.push(format!("text \"{t}\""));
            }
            if let Some(s) = status {
                item.status = *s;
                parts.push(format!("status {}", s.as_str()));
            }
            Ok(Some(format!("Updated #{id} ({})", parts.join(", "))))
        }
        TodoOp::Remove { id } => {
            let chapter = inner.current().id;
            let items = &mut inner.current_mut().items;
            let before = items.len();
            items.retain(|i| i.id != *id);
            if items.len() == before {
                return Err(unknown_id(*id, chapter));
            }
            Ok(Some(format!("Removed #{id}")))
        }
        TodoOp::List => Ok(None),
        TodoOp::New { title } => {
            // A pristine chapter (the starting one, or one a previous `new`
            // opened and never filled) is named rather than duplicated, so the
            // first chapter the model asks for is chapter 1.
            if is_pristine(inner.current()) {
                let current = inner.current_mut();
                current.title = title.clone();
                return Ok(Some(format!("Started chapter {} \"{title}\"", current.id)));
            }
            if inner.chapters.len() >= MAX_CHAPTERS {
                return Err(format!("too many chapters ({MAX_CHAPTERS})"));
            }
            let id = inner.next_chapter_id;
            inner.next_chapter_id += 1;
            inner.chapters.push(TodoChapter::new(id, title.clone()));
            inner.current = inner.chapters.len() - 1;
            Ok(Some(format!("Started chapter {id} \"{title}\"")))
        }
        TodoOp::Switch { chapter } => {
            let index = inner
                .chapters
                .iter()
                .position(|c| c.id == *chapter)
                .ok_or_else(|| format!("unknown chapter {chapter}"))?;
            inner.current = index;
            let current = inner.current();
            let name = if current.title.is_empty() {
                format!("chapter {}", current.id)
            } else {
                format!("chapter {} \"{}\"", current.id, current.title)
            };
            Ok(Some(format!("Switched to {name}")))
        }
        TodoOp::Rename { title } => {
            let current = inner.current_mut();
            current.title = title.clone();
            Ok(Some(format!(
                "Renamed chapter {} to \"{title}\"",
                current.id
            )))
        }
        TodoOp::Chapters => Ok(None),
    }
}

/// The number of done items and the total.
pub fn done_total(items: &[TodoItem]) -> (usize, usize) {
    (
        items
            .iter()
            .filter(|i| i.status == TodoStatus::Done)
            .count(),
        items.len(),
    )
}

/// The rendered current chapter: a `Chapter N "title" (done/total done)`
/// header plus one row per item. Doubles as the display format the TUI parses
/// back into a chapter.
pub fn format_chapter(chapter: &TodoChapter) -> String {
    let (done, total) = done_total(&chapter.items);
    let mut out = format!("Chapter {}", chapter.id);
    if !chapter.title.is_empty() {
        out.push_str(&format!(" \"{}\"", chapter.title));
    }
    if total == 0 {
        out.push_str(" (none)");
    } else {
        out.push_str(&format!(" ({done}/{total} done)"));
    }
    for item in &chapter.items {
        out.push_str(&format!(
            "\n  #{} [{}] {}",
            item.id,
            item.status.glyph(),
            item.text
        ));
    }
    out
}

/// The rendered chapter overview: one row per chapter with its counts, the
/// current one marked. Carries no item rows (it is a different view).
fn format_chapters(board: &TodoBoard) -> String {
    let current = board.current().id;
    let mut out = format!("Chapters ({}, current #{current})", board.chapters().len());
    for chapter in board.chapters() {
        let (done, total) = done_total(&chapter.items);
        let marker = if chapter.id == current {
            " [current]"
        } else {
            ""
        };
        let title = if chapter.title.is_empty() {
            String::new()
        } else {
            format!(" \"{}\"", chapter.title)
        };
        let counts = if total == 0 {
            "(none)".to_string()
        } else {
            format!("({done}/{total} done)")
        };
        out.push_str(&format!("\n  #{}{marker}{title} {counts}", chapter.id));
    }
    out
}

fn format_outcome(outcome: &TodoOutcome) -> String {
    let body = match outcome.view {
        TodoView::Chapter => {
            let mut body = format_chapter(outcome.board.current());
            let others = outcome.board.chapters().len().saturating_sub(1);
            if others > 0 {
                let plural = if others == 1 { "chapter" } else { "chapters" };
                body.push_str(&format!(
                    "\n({others} more {plural} — op 'chapters' lists them)"
                ));
            }
            body
        }
        TodoView::Chapters => format_chapters(&outcome.board),
    };
    if outcome.summary.is_empty() {
        body
    } else {
        format!("{}\n\n{body}", outcome.summary)
    }
}

/// Parse a rendered todo list back into items — the current chapter's rows.
/// Returns `None` when the output carries no item rows (an empty chapter, a
/// chapter overview, or a failed call's error text).
pub fn parse_items(output: &str) -> Option<Vec<TodoItem>> {
    let items: Vec<TodoItem> = output.lines().filter_map(parse_item_line).collect();
    (!items.is_empty()).then_some(items)
}

fn parse_item_line(line: &str) -> Option<TodoItem> {
    let line = line.trim_start();
    let rest = line.strip_prefix('#')?;
    let (id_str, rest) = rest.split_once(' ')?;
    let id = id_str.parse().ok()?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('[')?;
    let (glyph, rest) = rest.split_once(']')?;
    let status = match glyph {
        "x" => TodoStatus::Done,
        "~" => TodoStatus::InProgress,
        " " => TodoStatus::Pending,
        _ => return None,
    };
    Some(TodoItem {
        id,
        text: rest.trim_start().to_string(),
        status,
    })
}

/// Parse the `Chapter N "title"` header of a rendered output. Returns `None`
/// for anything else (a chapter overview, or a failed call's error text).
pub fn parse_chapter(output: &str) -> Option<ChapterRef> {
    output.lines().find_map(parse_chapter_line)
}

fn parse_chapter_line(line: &str) -> Option<ChapterRef> {
    let rest = line.trim_start().strip_prefix("Chapter ")?;
    let (id_str, rest) = rest.split_once(' ')?;
    let id = id_str.parse().ok()?;
    let title = match rest.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?.to_string(),
        None => String::new(),
    };
    Some(ChapterRef { id, title })
}

/// The chapters of a session and which one is current. Always holds at least
/// one chapter: a session starts on chapter 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoBoard {
    chapters: Vec<TodoChapter>,
    current: usize,
}

impl TodoBoard {
    pub fn chapters(&self) -> &[TodoChapter] {
        &self.chapters
    }

    pub fn current_index(&self) -> usize {
        self.current
    }

    pub fn current(&self) -> &TodoChapter {
        &self.chapters[self.current]
    }

    pub fn current_items(&self) -> &[TodoItem] {
        &self.current().items
    }

    /// Merge a chapter snapshot rendered by a finished `todo` call: replace
    /// the chapter with the same id (or append one the board has not seen) and
    /// make it current. The TUI folds each call's output in this way between
    /// replays; the board stays the same shape the records rebuild.
    pub fn absorb(&mut self, chapter: TodoChapter) {
        let id = chapter.id;
        match self.chapters.iter().position(|c| c.id == id) {
            Some(index) => self.chapters[index] = chapter,
            None => {
                self.chapters.push(chapter);
                self.chapters.sort_by_key(|c| c.id);
            }
        }
        self.current = self
            .chapters
            .iter()
            .position(|c| c.id == id)
            .unwrap_or_default();
    }
}

impl Default for TodoBoard {
    fn default() -> Self {
        Self {
            chapters: vec![TodoChapter::new(FIRST_CHAPTER, "")],
            current: 0,
        }
    }
}

/// The mutable side of the state: the chapters, the current one, and the
/// monotonic id counters. Cloned whole by [`TodoState::apply`] so a batch is
/// atomic and ids never rewind.
#[derive(Debug, Clone)]
struct TodoInner {
    chapters: Vec<TodoChapter>,
    current: usize,
    next_chapter_id: u64,
    next_item_id: u64,
}

impl TodoInner {
    fn new() -> Self {
        Self {
            chapters: vec![TodoChapter::new(FIRST_CHAPTER, "")],
            current: 0,
            next_chapter_id: FIRST_CHAPTER + 1,
            next_item_id: 1,
        }
    }

    fn current(&self) -> &TodoChapter {
        &self.chapters[self.current]
    }

    fn current_mut(&mut self) -> &mut TodoChapter {
        &mut self.chapters[self.current]
    }

    fn board(&self) -> TodoBoard {
        TodoBoard {
            chapters: self.chapters.clone(),
            current: self.current,
        }
    }
}

fn replay_inner(records: &[ToolRecord]) -> TodoInner {
    let mut inner = TodoInner::new();
    for record in records {
        if record.name != TOOL_NAME || !record.ok || record.worker.is_some() {
            continue;
        }
        let Ok(args) = serde_json::from_str::<Value>(&record.args_json) else {
            continue;
        };
        let Ok(ops) = parse_ops(&args) else {
            continue;
        };
        for op in &ops {
            let _ = apply_op(&mut inner, op);
        }
    }
    inner
}

/// The chapters a session's `todo` records rebuild, and which one is current.
/// Failed calls and worker-tagged records are skipped.
pub fn replay_board(records: &[ToolRecord]) -> TodoBoard {
    replay_inner(records).board()
}

/// The current chapter a session's `todo` records rebuild.
pub fn replay_chapter(records: &[ToolRecord]) -> TodoChapter {
    replay_inner(records).current().clone()
}

/// Shared todo state for the running session: mutated by the `todo` tool
/// during a turn, rebuilt from the session's tool records at every send.
#[derive(Debug, Clone)]
pub struct TodoState {
    inner: Arc<Mutex<TodoInner>>,
}

impl Default for TodoState {
    fn default() -> Self {
        Self::new()
    }
}

impl TodoState {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(TodoInner::new())),
        }
    }

    pub fn from_records(records: &[ToolRecord]) -> Self {
        Self {
            inner: Arc::new(Mutex::new(replay_inner(records))),
        }
    }

    pub fn apply(&self, ops: &[TodoOp]) -> Result<TodoOutcome, String> {
        let mut inner = self.inner.lock().unwrap();
        let mut draft = inner.clone();
        let mut summaries: Vec<String> = Vec::new();
        let mut view = TodoView::Chapter;
        for op in ops {
            if matches!(op, TodoOp::Chapters) {
                view = TodoView::Chapters;
            }
            if let Some(summary) = apply_op(&mut draft, op)? {
                summaries.push(summary);
            }
        }
        let board = draft.board();
        *inner = draft;
        Ok(TodoOutcome {
            summary: summaries.join("\n"),
            board,
            view,
        })
    }

    /// The current chapter's items.
    pub fn items(&self) -> Vec<TodoItem> {
        self.inner.lock().unwrap().current().items.clone()
    }
}

pub struct Todo {
    state: TodoState,
}

impl Todo {
    pub fn new(state: TodoState) -> Self {
        Self { state }
    }
}

impl Tool for Todo {
    const NAME: &'static str = "todo";

    type Args = Value;
    type Output = ToolOutput;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Maintain the session todo list that is surfaced to the user in the chat pane and the \
         sidebar. Todos live in chapters — one list per phase of work. The session starts on \
         chapter 1, empty and untitled. Op 'new' (title) names it when it is still empty, and \
         otherwise starts a fresh chapter and makes it current, keeping the old list as a \
         previous chapter; op 'switch' (chapter) makes an earlier chapter current again; op \
         'chapters' lists every chapter with its counts and marks the current one; op 'rename' \
         (title) retitles the current chapter. add, update (by id), remove (by id), and list act \
         on the current chapter only — item ids are session-wide, not per chapter, so switch to \
         a chapter before changing its items. Pass `items` (an array of {op, text, id, status, \
         chapter, title} objects) to run several operations in one call, applied in order; the \
         whole call fails atomically if any op is invalid. Statuses: pending, in_progress, done. \
         Use it for multi-step work: add a todo per step, keep exactly one in_progress while you \
         work on it, and mark each done as soon as it is finished. Start a new chapter when the \
         work moves on to a new phase instead of discarding finished items. Returns the current \
         chapter after every mutation."
            .to_string()
    }

    fn parameters(&self) -> Value {
        let op_schema = json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["add", "update", "remove", "list", "new", "switch", "rename", "chapters"], "description": "Operation to perform" },
                "text": { "type": "string", "description": "Todo text (add, or update to retitle)" },
                "id": { "type": "integer", "minimum": 1, "description": "Todo id (update/remove; in the current chapter)" },
                "status": { "type": "string", "enum": ["pending", "in_progress", "done"], "description": "Status to set (add: defaults to pending; update: optional)" },
                "chapter": { "type": "integer", "minimum": 1, "description": "Chapter id (switch)" },
                "title": { "type": "string", "description": "Chapter title (new/rename)" }
            },
            "required": ["op"]
        });
        json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["add", "update", "remove", "list", "new", "switch", "rename", "chapters"], "description": "Operation to perform (single-op form; ignored when items is given)" },
                "text": { "type": "string", "description": "Todo text (add, or update to retitle)" },
                "id": { "type": "integer", "minimum": 1, "description": "Todo id (update/remove; in the current chapter)" },
                "status": { "type": "string", "enum": ["pending", "in_progress", "done"], "description": "Status to set (add: defaults to pending; update: optional)" },
                "chapter": { "type": "integer", "minimum": 1, "description": "Chapter id (switch)" },
                "title": { "type": "string", "description": "Chapter title (new/rename)" },
                "items": {
                    "type": "array",
                    "description": "Batch form: operations applied in order (overrides the flat op/text/id/status/chapter/title arguments)",
                    "items": op_schema
                }
            }
        })
    }

    async fn call(
        &self,
        _ctx: &mut ToolContext,
        args: Value,
    ) -> Result<ToolOutput, ToolExecutionError> {
        let ops = parse_ops(&args).map_err(ToolExecutionError::other)?;
        let outcome = self.state.apply(&ops).map_err(ToolExecutionError::other)?;
        Ok(ToolOutput::text(format_outcome(&outcome)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_record::ToolRecord;

    fn op_value(json: &str) -> Value {
        serde_json::from_str(json).unwrap()
    }

    fn op(json: &str) -> TodoOp {
        parse_op(&op_value(json)).unwrap()
    }

    fn add(text: &str) -> TodoOp {
        TodoOp::Add {
            text: text.into(),
            status: TodoStatus::Pending,
        }
    }

    fn item(id: u64, text: &str, status: TodoStatus) -> TodoItem {
        TodoItem {
            id,
            text: text.into(),
            status,
        }
    }

    #[test]
    fn parse_op_add_defaults_to_pending() {
        let op = parse_op(&op_value(r#"{"op":"add","text":" write  tests "}"#)).unwrap();
        assert_eq!(op, add("write tests"));
    }

    #[test]
    fn parse_op_add_with_status() {
        let op = parse_op(&op_value(
            r#"{"op":"add","text":"x","status":"in_progress"}"#,
        ))
        .unwrap();
        assert_eq!(
            op,
            TodoOp::Add {
                text: "x".into(),
                status: TodoStatus::InProgress
            }
        );
    }

    #[test]
    fn parse_op_update_requires_a_field() {
        assert!(parse_op(&op_value(r#"{"op":"update","id":2}"#)).is_err());
        let op = parse_op(&op_value(r#"{"op":"update","id":2,"status":"done"}"#)).unwrap();
        assert_eq!(
            op,
            TodoOp::Update {
                id: 2,
                text: None,
                status: Some(TodoStatus::Done)
            }
        );
    }

    #[test]
    fn parse_op_rejects_unknown() {
        assert!(parse_op(&op_value(r#"{"op":"nope"}"#)).is_err());
        assert!(parse_op(&op_value(r#"{"text":"x"}"#)).is_err());
        assert!(parse_op(&op_value(r#"{"op":"add"}"#)).is_err());
    }

    #[test]
    fn parse_op_chapter_operations() {
        assert_eq!(
            op(r#"{"op":"new","title":" Auth  refactor "}"#),
            TodoOp::New {
                title: "Auth refactor".into()
            }
        );
        assert_eq!(
            op(r#"{"op":"switch","chapter":2}"#),
            TodoOp::Switch { chapter: 2 }
        );
        assert_eq!(
            op(r#"{"op":"rename","title":"Phase two"}"#),
            TodoOp::Rename {
                title: "Phase two".into()
            }
        );
        assert_eq!(op(r#"{"op":"chapters"}"#), TodoOp::Chapters);
        // A title is required, and cannot be blank.
        assert!(parse_op(&op_value(r#"{"op":"new"}"#)).is_err());
        assert!(parse_op(&op_value(r#"{"op":"new","title":"  "}"#)).is_err());
        assert!(parse_op(&op_value(r#"{"op":"rename"}"#)).is_err());
        assert!(parse_op(&op_value(r#"{"op":"switch"}"#)).is_err());
    }

    #[test]
    fn parse_op_sanitizes_quotes_in_titles() {
        assert_eq!(
            op(r#"{"op":"new","title":"say \"hi\""}"#),
            TodoOp::New {
                title: "say 'hi'".into()
            }
        );
    }

    #[test]
    fn parse_ops_batch_form() {
        let ops = parse_ops(&op_value(
            r#"{"items":[{"op":"add","text":"a"},{"op":"update","id":1,"status":"done"},{"op":"remove","id":2}]}"#,
        ))
        .unwrap();
        assert_eq!(
            ops,
            vec![
                add("a"),
                TodoOp::Update {
                    id: 1,
                    text: None,
                    status: Some(TodoStatus::Done)
                },
                TodoOp::Remove { id: 2 },
            ]
        );
        assert!(parse_ops(&op_value(r#"{"items":[]}"#)).is_err());
        assert!(parse_ops(&op_value(r#"{"items":{"op":"add"}}"#)).is_err());
        assert!(parse_ops(&op_value(r#"{"items":[{"text":"a"}]}"#)).is_err());
    }

    #[test]
    fn apply_round_trip() {
        let state = TodoState::new();
        let out = state.apply(&[add("one")]).unwrap();
        assert_eq!(out.summary, "Added #1 \"one\"");
        assert_eq!(out.board.current_items().len(), 1);
        let out = state
            .apply(&[TodoOp::Update {
                id: 1,
                text: None,
                status: Some(TodoStatus::Done),
            }])
            .unwrap();
        assert_eq!(out.board.current_items()[0].status, TodoStatus::Done);
        assert_eq!(done_total(out.board.current_items()), (1, 1));
        let out = state.apply(&[TodoOp::Remove { id: 1 }]).unwrap();
        assert!(out.board.current_items().is_empty());
        assert!(state.apply(&[TodoOp::Remove { id: 1 }]).is_err());
    }

    #[test]
    fn apply_batch_runs_in_order() {
        let state = TodoState::new();
        let out = state
            .apply(&[
                add("first"),
                TodoOp::Add {
                    text: "second".into(),
                    status: TodoStatus::InProgress,
                },
            ])
            .unwrap();
        assert_eq!(out.summary, "Added #1 \"first\"\nAdded #2 \"second\"");
        assert_eq!(out.board.current_items().len(), 2);
        assert_eq!(out.board.current_items()[1].status, TodoStatus::InProgress);
    }

    #[test]
    fn apply_batch_is_atomic() {
        let state = TodoState::new();
        assert!(state.apply(&[add("a"), TodoOp::Remove { id: 99 }]).is_err());
        assert!(state.items().is_empty());
        let out = state.apply(&[add("b")]).unwrap();
        assert_eq!(out.board.current_items()[0].id, 1);
    }

    #[test]
    fn ids_stay_monotonic_after_remove() {
        let state = TodoState::new();
        state.apply(&[add("a")]).unwrap();
        state.apply(&[TodoOp::Remove { id: 1 }]).unwrap();
        let out = state.apply(&[add("b")]).unwrap();
        assert_eq!(out.board.current_items()[0].id, 2);
    }

    #[test]
    fn new_starts_a_chapter_and_keeps_the_previous_one() {
        let state = TodoState::new();
        state.apply(&[add("plan")]).unwrap();
        let out = state
            .apply(&[op(r#"{"op":"new","title":"Auth refactor"}"#)])
            .unwrap();
        assert_eq!(out.summary, "Started chapter 2 \"Auth refactor\"");
        assert_eq!(out.board.chapters().len(), 2);
        assert_eq!(out.board.current().id, 2);
        assert!(out.board.current_items().is_empty());
        assert_eq!(
            out.board.chapters()[0].items.len(),
            1,
            "the previous chapter is kept"
        );
        // A second new chapter takes the next id.
        let out = state
            .apply(&[op(r#"{"op":"new","title":"Docs"}"#)])
            .unwrap();
        assert_eq!(out.board.current().id, 3);
    }

    /// The starting chapter is empty and untitled, so `new` names it instead of
    /// leaving a hollow chapter 1 behind and numbering the first real chapter 2.
    #[test]
    fn first_new_names_the_implicit_chapter() {
        let state = TodoState::new();
        let out = state
            .apply(&[op(r#"{"op":"new","title":"Setup"}"#)])
            .unwrap();
        assert_eq!(out.summary, "Started chapter 1 \"Setup\"");
        assert_eq!(out.board.chapters().len(), 1, "nothing left behind");
        assert_eq!(out.board.current().id, 1);
        assert_eq!(out.board.current().title, "Setup");

        // Named, it is a real chapter: the next `new` appends one.
        let out = state
            .apply(&[op(r#"{"op":"new","title":"Verify"}"#)])
            .unwrap();
        assert_eq!(out.summary, "Started chapter 2 \"Verify\"");
        assert_eq!(out.board.chapters().len(), 2);
        assert_eq!(out.board.chapters()[0].title, "Setup");
    }

    #[test]
    fn ops_only_touch_the_current_chapter() {
        let state = TodoState::new();
        state.apply(&[add("one")]).unwrap();
        state
            .apply(&[op(r#"{"op":"new","title":"second"}"#)])
            .unwrap();
        let out = state.apply(&[add("two")]).unwrap();
        assert_eq!(
            out.board.current_items()[0].id,
            2,
            "item ids are session-wide, so they never repeat across chapters"
        );
        assert_eq!(out.board.chapters()[0].items.len(), 1);
        assert_eq!(out.board.chapters()[1].items.len(), 1);

        let out = state
            .apply(&[op(r#"{"op":"switch","chapter":1}"#)])
            .unwrap();
        assert_eq!(out.summary, "Switched to chapter 1");
        assert_eq!(out.board.current().id, 1);
        assert_eq!(out.board.current_items()[0].text, "one");
        // Chapter 2's items are out of reach from chapter 1.
        let err = state.apply(&[TodoOp::Remove { id: 2 }]).unwrap_err();
        assert_eq!(
            err,
            "unknown todo id 2 in chapter 1 (ids are session-wide, not per chapter)"
        );
    }

    #[test]
    fn switch_reports_the_title_and_rejects_unknown_chapters() {
        let state = TodoState::new();
        state.apply(&[add("plan")]).unwrap();
        state
            .apply(&[op(r#"{"op":"new","title":"Auth refactor"}"#)])
            .unwrap();
        let out = state
            .apply(&[op(r#"{"op":"switch","chapter":2}"#)])
            .unwrap();
        assert_eq!(out.summary, "Switched to chapter 2 \"Auth refactor\"");
        assert!(
            state
                .apply(&[op(r#"{"op":"switch","chapter":9}"#)])
                .is_err()
        );
    }

    #[test]
    fn rename_retitles_only_the_current_chapter() {
        let state = TodoState::new();
        state.apply(&[add("plan")]).unwrap();
        state
            .apply(&[op(r#"{"op":"new","title":"second"}"#)])
            .unwrap();
        let out = state
            .apply(&[op(r#"{"op":"rename","title":"Phase two"}"#)])
            .unwrap();
        assert_eq!(out.summary, "Renamed chapter 2 to \"Phase two\"");
        assert_eq!(out.board.current().title, "Phase two");
        assert_eq!(out.board.chapters()[0].title, "");
    }

    #[test]
    fn chapters_view_lists_every_chapter() {
        let state = TodoState::new();
        state
            .apply(&[
                add("seed"),
                op(r#"{"op":"new","title":"Auth"}"#),
                add("one"),
            ])
            .unwrap();
        let out = state.apply(&[TodoOp::Chapters]).unwrap();
        assert_eq!(out.view, TodoView::Chapters);
        let text = format_outcome(&out);
        assert!(text.starts_with("Chapters (2, current #2)"), "{text}");
        assert!(text.contains("#1 (0/1 done)"), "{text}");
        assert!(text.contains("#2 [current] \"Auth\" (0/1 done)"), "{text}");
        // The overview carries no item rows, so nothing parses as a chapter.
        assert!(parse_items(&text).is_none());
        assert!(parse_chapter(&text).is_none());
    }

    #[test]
    fn chapter_output_mentions_the_other_chapters() {
        let state = TodoState::new();
        state.apply(&[add("one")]).unwrap();
        let text = format_outcome(&state.apply(&[TodoOp::List]).unwrap());
        assert!(!text.contains("more chapter"), "{text}");
        state
            .apply(&[op(r#"{"op":"new","title":"second"}"#)])
            .unwrap();
        let text = format_outcome(&state.apply(&[TodoOp::List]).unwrap());
        assert!(
            text.contains("(1 more chapter — op 'chapters' lists them)"),
            "{text}"
        );
    }

    /// The rendered shape is a contract: the TUI parses the header with
    /// [`parse_chapter`] and the rows with [`parse_items`].
    #[test]
    fn rendered_output_shape_is_stable() {
        let state = TodoState::new();
        // Seed the starting chapter so `new` opens a second one.
        state.apply(&[add("plan")]).unwrap();
        let out = state
            .apply(&[
                op(r#"{"op":"new","title":"Auth"}"#),
                add("one"),
                TodoOp::Add {
                    text: "two".into(),
                    status: TodoStatus::InProgress,
                },
            ])
            .unwrap();
        assert_eq!(
            format_outcome(&out),
            "Started chapter 2 \"Auth\"\nAdded #2 \"one\"\nAdded #3 \"two\"\n\n\
             Chapter 2 \"Auth\" (0/2 done)\n  #2 [ ] one\n  #3 [~] two\n\
             (1 more chapter — op 'chapters' lists them)"
        );

        let out = state.apply(&[TodoOp::Chapters]).unwrap();
        assert_eq!(
            format_outcome(&out),
            "Chapters (2, current #2)\n  #1 (0/1 done)\n  #2 [current] \"Auth\" (0/2 done)"
        );
    }

    #[test]
    fn format_then_parse_round_trips() {
        let state = TodoState::new();
        state
            .apply(&[TodoOp::Add {
                text: "set up schema".into(),
                status: TodoStatus::Done,
            }])
            .unwrap();
        state
            .apply(&[TodoOp::Add {
                text: "write migration".into(),
                status: TodoStatus::InProgress,
            }])
            .unwrap();
        state.apply(&[add("update UI")]).unwrap();
        let chapter = state.inner.lock().unwrap().current().clone();
        let rendered = format_chapter(&chapter);
        assert_eq!(parse_items(&rendered).unwrap(), chapter.items);
        assert_eq!(
            parse_chapter(&rendered),
            Some(ChapterRef {
                id: 1,
                title: String::new()
            })
        );
    }

    #[test]
    fn parse_items_returns_none_for_other_output() {
        assert!(parse_items("unknown todo id 7").is_none());
        assert!(parse_items("Chapter 1 (none)").is_none());
    }

    #[test]
    fn parse_chapter_reads_the_display_header() {
        let chapter = TodoChapter::new(2, "Auth refactor");
        assert_eq!(
            parse_chapter(&format_chapter(&chapter)),
            Some(ChapterRef {
                id: 2,
                title: "Auth refactor".into()
            })
        );
        assert_eq!(
            parse_chapter("Chapter 3 (none)"),
            Some(ChapterRef {
                id: 3,
                title: String::new()
            })
        );
        assert!(parse_chapter("Todos (none)").is_none());
        assert!(parse_chapter("Chapters (2, current #1)").is_none());
    }

    #[test]
    fn board_absorb_merges_a_rendered_chapter() {
        let mut board = TodoBoard::default();
        assert_eq!(board.current().id, 1);
        board.absorb(TodoChapter {
            id: 2,
            title: "next".into(),
            items: vec![item(1, "a", TodoStatus::Pending)],
        });
        assert_eq!(board.chapters().len(), 2);
        assert_eq!(board.current().id, 2);
        assert_eq!(board.current_index(), 1);
        board.absorb(TodoChapter {
            id: 1,
            title: String::new(),
            items: vec![item(2, "b", TodoStatus::Done)],
        });
        assert_eq!(board.current().id, 1);
        assert_eq!(board.chapters().len(), 2, "replaced, not appended");
        assert_eq!(board.current_items()[0].text, "b");
    }

    fn record(name: &str, args_json: &str, ok: bool, worker: Option<String>) -> ToolRecord {
        ToolRecord {
            name: name.into(),
            args_json: args_json.into(),
            output: String::new(),
            stderr: String::new(),
            ok,
            killed: false,
            worker,
            message_id: 1,
            message_seq: 0,
            file_change: None,
            original_content: None,
            new_content: None,
            duration_ms: 0,
            transcript: Vec::new(),
        }
    }

    #[test]
    fn replay_applies_batch_records() {
        let records = vec![record(
            "todo",
            r#"{"items":[{"op":"add","text":"a"},{"op":"add","text":"b","status":"done"}]}"#,
            true,
            None,
        )];
        let items = TodoState::from_records(&records).items();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].status, TodoStatus::Done);
    }

    #[test]
    fn replay_rebuilds_chapters_and_the_current_one() {
        let records = vec![
            record("todo", r#"{"op":"add","text":"a"}"#, true, None),
            record("todo", r#"{"op":"new","title":"second"}"#, true, None),
            record("todo", r#"{"op":"add","text":"b"}"#, true, None),
            record("todo", r#"{"op":"switch","chapter":1}"#, true, None),
        ];
        let board = replay_board(&records);
        assert_eq!(board.chapters().len(), 2);
        assert_eq!(board.current().id, 1);
        assert_eq!(board.current_items()[0].text, "a");
        assert_eq!(board.chapters()[1].items[0].text, "b");
        assert_eq!(replay_chapter(&records), board.current().clone());

        let state = TodoState::from_records(&records);
        assert_eq!(state.items()[0].text, "a");
    }

    #[test]
    fn replay_keeps_the_counters_moving() {
        let records = vec![
            record("todo", r#"{"op":"add","text":"a"}"#, true, None),
            record("todo", r#"{"op":"new","title":"second"}"#, true, None),
            record("todo", r#"{"op":"add","text":"b"}"#, true, None),
        ];
        let state = TodoState::from_records(&records);
        let out = state.apply(&[add("c")]).unwrap();
        assert_eq!(out.board.current_items()[1].id, 3, "item ids keep counting");
        assert_eq!(out.board.current().id, 2);
        let out = state
            .apply(&[op(r#"{"op":"new","title":"third"}"#)])
            .unwrap();
        assert_eq!(out.board.current().id, 3, "chapter ids keep counting");
    }

    #[test]
    fn replay_applies_successful_calls_in_order() {
        let records = vec![
            record("todo", r#"{"op":"add","text":"a"}"#, true, None),
            record("read_file", r#"{"path":"x"}"#, true, None),
            record(
                "todo",
                r#"{"op":"update","id":1,"status":"done"}"#,
                true,
                None,
            ),
            record("todo", r#"{"op":"add","text":"bad"}"#, false, None),
            record(
                "todo",
                r#"{"op":"add","text":"worker"}"#,
                true,
                Some("edit_files".into()),
            ),
        ];
        let state = TodoState::from_records(&records);
        let items = state.items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, 1);
        assert_eq!(items[0].status, TodoStatus::Done);
        assert_eq!(state.inner.lock().unwrap().next_item_id, 2);
    }
}
