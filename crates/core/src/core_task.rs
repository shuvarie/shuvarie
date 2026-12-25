use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Mutex;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use shuvarie_db::{LockAcquire, SESSION_LOCK_HEARTBEAT_MS, Store};
use shuvarie_llm::{ChatMsg, DeviceCodeHandler, FileChange, ProviderClient, TokenUsage};

use crate::command::Command;
use crate::core_task::steer::SteerSignal;
use crate::embeddings::{self, EmbeddingSetup};
use crate::event::{Event, SideQuestionEvent};
use crate::passphrase::{PassphraseGate, PassphraseRequest};
use crate::permissions::{
    Access, AskScope, DenyCut, PermissionAnswer, PermissionGate, PermissionRequest,
};
use crate::question::{AnswerResponse, QuestionGate, QuestionRequest};
use crate::session::{Continuation, ResumePlan, Session};
use crate::shell::Shell;
use crate::tool_record::SubagentItem;
use shuvarie_config::Config;
use shuvarie_config::{
    Category, Connections, ProviderConfig, SettingEdit, SettingsScope, SettingsSnapshot,
    TitleConfig, TrustGrants,
};

mod steer;
#[cfg(test)]
mod tests;

mod budget;
mod ctx;
mod goal_ops;
mod ops;
mod persist;
mod prompts;
mod run_loop;
mod session_ops;
mod settings;
mod state;
mod stream;
mod stream_helpers;

pub(crate) use self::persist::device_code_handler;
pub use self::run_loop::{run, run_in};
pub use self::state::StartupSession;

use self::budget::*;
use self::ops::*;
use self::persist::*;
use self::prompts::*;
use self::session_ops::*;
use self::settings::*;
use self::state::*;
use self::stream::*;
use self::stream_helpers::*;

/// Shared state owned by the core task's run loop, threaded through the
/// turn-streaming helpers. Bundles the long-lived run-loop state plus the
/// per-turn parameters derived once from config, so the helpers take a single
/// `&mut CoreCtx` instead of a long parameter list.
struct CoreCtx {
    store: Store,
    connections: Connections,
    clients: HashMap<String, ProviderClient>,
    embedding_setup: Option<EmbeddingSetup>,
    lsp: std::sync::Arc<tokio::sync::Mutex<shuvarie_lsp::LspManager>>,
    /// The configured MCP servers; connected lazily on first use, tools
    /// bridged into the roster per turn.
    mcp: shuvarie_mcp::SharedMcpManager,
    active_stream: Option<AbortHandle>,
    /// Control handle of the run behind `active_stream`: a user cancel asks it
    /// to stop at the next boundary, and only falls back to aborting the task
    /// when the run does not reach one.
    flow: Option<shuvarie_llm::FlowControl>,
    /// The `/btw` side-question runs, keyed by the fork id the TUI assigned:
    /// detached forks whose output goes only to their own tab. They never
    /// touch `session`, `store`, `turn_state`, or `active_stream`, and several
    /// may run at once (one per side-question tab).
    side_runs: HashMap<u64, SideRun>,
    turn_state: Option<Arc<Mutex<TurnState>>>,
    /// Wall clock of the turn being dispatched: set when a new user turn is
    /// accepted ([`CoreCtx::start_user_turn`]) so the spawned turn's
    /// [`TurnState`] records the whole turn's duration — and deliberately left
    /// in place across a retry's resume, so a retried turn's reply row still
    /// covers the attempts that failed before it.
    turn_started: Option<std::time::Instant>,
    event_tx: Sender<Event>,
    stream_done_tx: Sender<StreamOutcome>,
    question_tx: Sender<QuestionRequest>,
    passphrase_tx: Sender<PassphraseRequest>,
    access: Access,
    /// The decision service: the configured decisions and shell checks, plus
    /// the System One connection that answers them. Held here as well as on
    /// `Access` so option ranking and the `decide` tool can reach it without
    /// going through the permission engine.
    decisions: std::sync::Arc<crate::decisions::Decisions>,
    config: Config,
    /// The workspace trust decision made at startup: which categories load.
    trust: TrustGrants,
    /// The project directory the user opened: the base for the config
    /// chain, trust, store, skills, context files, and attachments. When the
    /// agent runs in a linked worktree this stays at the original checkout.
    project_root: PathBuf,
    /// The agent's working root: where tools resolve relative paths,
    /// `run_shell` starts, and the LSP servers are rooted. Equal to
    /// `project_root` outside a worktree.
    workspace_root: PathBuf,
    /// The linked worktree's name when this core runs in one (`None` = the
    /// main worktree), recorded on sessions it creates.
    worktree: Option<String>,
    shell: Shell,
    /// Whether `Event::ContextLoaded` was already sent for the current
    /// session; context files are announced once per chat, not per request.
    context_announced: bool,
    skills: crate::skills::Skills,
    session: Option<Arc<Mutex<Session>>>,
    locked_session: Option<uuid::Uuid>,
    manager_turns: usize,
    worker_turns: usize,
    max_output_chars: usize,
    max_output_bytes: usize,
    /// `store`/`load` behind a codemode script. The session's, not a turn's, so
    /// keys a chat's scripts write stay readable to the next script in it. In
    /// memory only; see `docs/designs/codemode.md`.
    codemode_store: std::sync::Arc<shuvarie_codemode::Store>,
    steer: SteerSignal,
    /// The conversation's goals (`/goal`): the active objective the stop hook
    /// keeps the agent working on, plus the goal history. Shared with the
    /// `goal` tool so a call during a turn moves the same board the run loop
    /// reads when the turn ends. Not persisted: a loaded conversation starts
    /// with no goals.
    goal: crate::goal::SharedGoal,
    /// Headless (non-interactive) mode, set by [`Command::SetHeadless`] for
    /// `shuvarie run`: the `question` tool is dropped from every turn's roster
    /// and the system preamble tells the model to pick the best option itself.
    headless: bool,
    /// The configured scene set (config chain + `scene.d` drop-ins).
    scenes: shuvarie_config::ScenesConfig,
}
