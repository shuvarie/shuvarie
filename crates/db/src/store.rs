use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    dir_map::{SESSION_DIR_MAP_FILE, SessionDirMap},
    driver::{new_default_driver, new_default_in_memory_driver},
    error::{DbError, Result},
    model::*,
    session_file::{FileAttachment, FileMessage, SessionFile, timestamp_from_millis},
};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use shuvarie_types::{Role, TokenUsage};
use toasty::{db::Driver, schema::db, stmt::Type};

static MIGRATIONS: toasty::migration::MigrationSet = toasty::embed_migrations!();

pub use shuvarie_config::WORKSPACE_DIR_NAME;

pub const SESSION_LOCK_TTL_MS: i64 = 30_000;

/// The global store's DB file name inside the data dir.
pub const GLOBAL_DB_FILE: &str = "data.db";

pub const SESSION_LOCK_HEARTBEAT_MS: u64 = 10_000;

/// Marker within a [`DbError::Open`] message for the failure Turso reports
/// when the multiprocess-WAL authority file (`-tshm`) claims WAL frames the
/// `-wal` file no longer holds (tursodatabase/turso#8536).
const WAL_SHORT_READ_ERROR: &str = "short read on WAL frame";

/// File suffix of Turso's multiprocess-WAL coordination map, created next to
/// the database file when the driver enables `experimental_multiprocess_wal`.
const TSHM_SUFFIX: &str = "-tshm";

/// File suffix of the write-ahead log next to the database file.
const WAL_SUFFIX: &str = "-wal";

/// The `sessions.leaf_id` value marking a deliberately cleared (empty) active
/// path: forking before the root prompt stores it, and loading treats it as
/// "the path is empty". A `NULL` leaf, by contrast, only occurs in legacy rows
/// and freshly created sessions, where loading falls back to the newest
/// message. Safe as a sentinel because message ids are AUTOINCREMENT rowids
/// and never 0.
pub const EMPTY_LEAF: u64 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockAcquire {
    Acquired,
    Ours,
    Held,
}

#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub id: uuid::Uuid,
    pub title: String,
    pub message_count: u64,
    pub updated_at_epoch_ms: i64,
    pub in_use: bool,
}

/// Persisted chat scroll position of a session: whether the viewport was
/// pinned to the bottom of the history, and — when released from the bottom —
/// the content anchor it was held at (`turn` = dense message index, `row` =
/// wrapped row within that turn).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoredScroll {
    pub sticky: bool,
    pub anchor: Option<(u64, u64)>,
}

#[derive(Debug, Clone)]
pub struct StoredSession {
    pub id: uuid::Uuid,
    pub title: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// The session's active scene; `None` = the built-in default scene.
    pub scene: Option<String>,
    /// The linked git worktree the session ran in (`None` = main worktree).
    pub worktree: Option<String>,
    /// Message id of the active branch's tip; the parent chain from it up to
    /// the root is the active path.
    ///
    /// [`EMPTY_LEAF`] marks a cleared path; `None` is a legacy unset leaf
    /// (or a fresh session without messages).
    pub leaf_id: Option<u64>,
    /// The checkpoint standing in for the messages before
    /// [`summary_cut_id`](Self::summary_cut_id), if the session has been
    /// compacted. Nothing is reparented: the transcript stays whole and the
    /// request view is rebuilt from these pointers.
    pub summary_id: Option<u64>,
    /// The first message the checkpoint keeps verbatim.
    pub summary_cut_id: Option<u64>,
    /// The checkpoint the newest one replaced, which undo restores.
    pub prev_summary_id: Option<u64>,
    /// That checkpoint's cut.
    pub prev_cut_id: Option<u64>,
    pub messages: Vec<StoredMessage>,
    pub tool_calls: Vec<StoredToolCall>,
    pub scroll: StoredScroll,
    pub created_at: jiff::Timestamp,
    pub updated_at: jiff::Timestamp,
}

#[derive(Debug, Clone)]
pub struct StoredMessage {
    pub id: u64,
    /// Parent message id in the session tree; `None` for root prompts.
    pub parent_id: Option<u64>,
    pub role: MsgRole,
    pub content: String,
    pub reasoning: Vec<ReasoningSegment>,
    /// The turn's text runs with the tool-call positions they streamed at, so
    /// a reload rebuilds the interleave; empty on older rows (the runs then
    /// fall back to the joined `content`).
    pub text_segments: Vec<TextSegment>,
    pub interrupted: bool,
    pub seq: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cached_input_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost: f64,
    pub summary: bool,
    /// Usage of the turn's last main-stream request, parsed from
    /// `request_json`; all-zero when the row has none.
    pub request: TokenUsage,
    /// The model's assisted-by code — the catalog's `org/model`, or the
    /// configured id for a custom model — that produced this assistant
    /// message; `None` for user rows, summaries, and pre-attribution data.
    pub model_code: Option<String>,
    /// Scene name under which the model produced this assistant message;
    /// `None` for the built-in Default scene (and for user rows).
    pub scene: Option<String>,
    /// Wall-clock duration of the turn that produced this assistant message
    /// (prompt accepted → reply committed); `None` for user rows, summaries,
    /// imports, and pre-column data.
    pub duration_ms: Option<u64>,
    /// Metadata of the message's attachments (images, documents), in
    /// attachment order; hydrated from `message_attachments` rows when the
    /// session is loaded, always empty in rows freshly appended by the
    /// writer methods (`attach_message_content` writes them afterwards).
    pub attachments: Vec<shuvarie_types::Attachment>,
}

/// Which model — and under which scene — produced an assistant message.
/// Persisted alongside the row so the `/assisted-by` popup survives restarts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attribution {
    /// The model's assisted-by code: the catalog's `org/model`, or the
    /// configured id for a custom model outside the catalog.
    pub model_code: Option<String>,
    /// Scene name; `None` = the built-in Default scene.
    pub scene: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StoredToolCall {
    pub id: u64,
    pub message_id: u64,
    pub session_id: uuid::Uuid,
    pub seq: u64,
    pub name: String,
    pub args_json: String,
    pub output: String,
    pub stderr: String,
    pub ok: bool,
    /// The call was cut off before it could finish (turn interrupted).
    pub killed: bool,
    pub worker: Option<String>,
    pub file_change_json: String,
    pub original_content: Option<String>,
    pub new_content: Option<String>,
    pub duration_ms: u64,
    /// A subagent call's inner chat (JSON), empty for other calls.
    pub transcript: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchSource {
    Fts,
    Semantic,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub message_id: u64,
    pub session_id: uuid::Uuid,
    pub seq: u64,
    pub role: MsgRole,
    pub content: String,
    pub session_title: String,
    pub score: f64,
    pub source: SearchSource,
}

#[derive(Debug, Clone)]
pub struct EmbeddableMessage {
    pub id: u64,
    pub session_id: uuid::Uuid,
    pub seq: u64,
    pub content: String,
}

impl From<Message> for StoredMessage {
    fn from(m: Message) -> Self {
        Self {
            id: m.id,
            parent_id: m.parent_id,
            role: m.role,
            content: m.content,
            reasoning: parse_reasoning(&m.reasoning),
            text_segments: parse_text_segments(&m.text_segments),
            interrupted: m.interrupted,
            seq: m.seq,
            input_tokens: m.input_tokens,
            output_tokens: m.output_tokens,
            total_tokens: m.total_tokens,
            cached_input_tokens: m.cached_input_tokens,
            reasoning_tokens: m.reasoning_tokens,
            cost: m.cost,
            summary: m.summary,
            request: serde_json::from_str(&m.request_json).unwrap_or_default(),
            model_code: m.model_code,
            scene: m.scene,
            duration_ms: m.duration_ms,
            attachments: Vec::new(),
        }
    }
}

impl From<ToolCall> for StoredToolCall {
    fn from(t: ToolCall) -> Self {
        Self {
            id: t.id,
            message_id: t.message_id,
            session_id: t.session_id,
            seq: t.seq,
            name: t.name,
            args_json: t.args_json,
            output: t.output,
            stderr: t.stderr,
            ok: t.ok,
            killed: t.killed,
            worker: t.worker,
            file_change_json: t.file_change_json,
            original_content: t.original_content,
            new_content: t.new_content,
            duration_ms: t.duration_ms,
            transcript: t.transcript,
        }
    }
}

#[derive(Clone)]
pub struct Store {
    db: toasty::Db,
    client_id: Option<Arc<str>>,
    /// Set only when the store is the shared global one: the data dir's
    /// directory-session map plus this process's workspace dir. Drives the
    /// claim/unclaim hooks and the per-dir session listing.
    dir_map: Option<DirTracking>,
}

/// The global store's directory-session tracking: the shared
/// `session-dir.kdl` map and the workspace directory this process runs in,
/// captured (canonicalized) at open time.
#[derive(Clone)]
struct DirTracking {
    map: SessionDirMap,
    workspace: PathBuf,
}

mod blobs;
mod import;
mod locks;
mod messages;
mod open;
mod search;
mod sessions;
#[cfg(test)]
mod tests;
mod tree;

fn scroll_of(session: &Session) -> StoredScroll {
    StoredScroll {
        sticky: session.scroll_sticky,
        anchor: session.scroll_turn.zip(session.scroll_row),
    }
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}
