use shuvarie_db::SessionSummary;
use shuvarie_llm::FileChange;
use shuvarie_llm::{Attachment, Model, ShellStreams, TokenUsage};

use crate::question::QuestionPrompt;

#[derive(Debug, Clone)]
pub enum Event {
    Pong,
    ModelsLoaded {
        provider_name: String,
        models: Vec<Model>,
    },
    ModelsError {
        provider_name: String,
        error: String,
    },
    /// A registry's sync (on demand or `remote-first` at startup) succeeded:
    /// the providers it now holds.
    RegistryLoaded {
        /// The registry id (`selune` for the built-in one).
        registry: String,
        providers: Vec<selune::Provider>,
    },
    /// A registry's sync (on demand or `remote-first` at startup) failed. The
    /// built-in registry keeps serving the copy its local save holds.
    RegistryError {
        /// The registry id (`selune` for the built-in one).
        registry: String,
        error: String,
    },
    ConfigSaved,
    ConfigError {
        error: String,
    },
    /// A `/settings` snapshot (reply to `Command::LoadSettings`, or the fresh
    /// state after `Command::ApplySettings`): both config layers, the merged
    /// config, their paths, and whether the local layer is writable.
    SettingsLoaded {
        snapshot: Box<shuvarie_config::SettingsSnapshot>,
    },
    SessionStarted,
    SessionCreated {
        id: uuid::Uuid,
        title: String,
        scene: Option<String>,
    },
    TokenReceived {
        content: String,
    },
    ReasoningReceived {
        content: String,
    },
    ContextLoaded {
        paths: Vec<String>,
    },
    ToolStarted {
        name: String,
        args: serde_json::Value,
        /// The subagent spawn the call happened inside (`None` for the main
        /// agent's own calls — a `subagent` spawn's own call included): several
        /// spawns running at once keep their inner tool calls apart by it.
        parent: Option<String>,
        call_id: String,
        /// The call is queued behind its batch's tool-concurrency limit: the
        /// calls the model emitted before it still hold every slot, so none of
        /// it has begun executing. The block still appears (the model asked for
        /// it), but as waiting rather than running; [`Event::ToolRunning`]
        /// follows when a slot frees.
        waiting: bool,
    },
    /// A queued tool call took a free concurrency slot and began executing: the
    /// block [`Event::ToolStarted`] created for it leaves its waiting state and
    /// starts animating. Sent for calls that were announced `waiting`, never
    /// for one that ran from the start.
    ToolRunning {
        name: String,
        parent: Option<String>,
        call_id: String,
    },
    ToolFinished {
        name: String,
        ok: bool,
        output: String,
        parent: Option<String>,
        file_change: Option<FileChange>,
        streams: Option<ShellStreams>,
        duration_ms: u64,
        call_id: String,
    },
    ToolOutput {
        tool: String,
        parent: Option<String>,
        /// The `run_shell` call this streamed chunk belongs to, resolved by
        /// the core from the chunk's command against the still-running calls;
        /// `None` when ambiguous or already settled, in which case the UI
        /// falls back to the parent+name match.
        call_id: Option<String>,
        stdout: String,
        stderr: String,
    },
    /// A file change a tool made, streamed the moment the write landed — the
    /// edit tools may still wait (bounded) for LSP diagnostics before their
    /// [`Event::ToolFinished`], and the block shows the diff (and live
    /// diagnostics) from this event on.
    ToolFileChange {
        tool: String,
        parent: Option<String>,
        /// The provider call id of the still-running call the change belongs
        /// to: batched edits of one file resolve to their own blocks by it.
        call_id: String,
        file_change: FileChange,
    },
    /// A still-running tool is blocked waiting on something external — e.g.
    /// the language server publishing diagnostics for a file it just edited —
    /// so the block can show what it is waiting on at its bottom.
    ToolWaiting {
        tool: String,
        parent: Option<String>,
        call_id: String,
        waiting_for: String,
    },
    /// A bash-mode (`!`) command started running; display-only, never
    /// persisted or sent to the model. `id` routes the follow-up events.
    BashStarted {
        id: u64,
        command: String,
    },
    /// Live output tails for a running bash-mode command.
    BashOutput {
        id: u64,
        stdout: String,
        stderr: String,
    },
    /// A bash-mode command finished. `exit` is `None` when the process died
    /// to a signal (or failed to spawn, in which case `stdout` carries the
    /// spawn error).
    BashFinished {
        id: u64,
        ok: bool,
        exit: Option<i32>,
        stdout: String,
        stderr: String,
        duration_ms: u64,
    },
    /// The main agent called the `subagent` tool: a spawn opened and the chat
    /// shows its block. `title` is the short label the main agent gave the
    /// spawn (empty when it left one out: consumers fall back to the
    /// instruction's first line). `call_id` is the spawn's identity — its inner activity
    /// ([`Event::SubagentText`], [`Event::SubagentReasoning`], and the
    /// [`Event::ToolStarted`] / [`Event::ToolFinished`] items carrying
    /// `parent: Some(call_id)`) is grouped onto it, and [`Event::SubagentFinished`]
    /// closes it.
    SubagentStarted {
        title: String,
        instruction: String,
        call_id: String,
        /// The spawned call is queued behind the batch's tool-concurrency
        /// limit, like [`Event::ToolStarted`]'s `waiting`: a spawn is a tool
        /// call of the main agent's batch.
        waiting: bool,
    },
    /// The subagent spawn answered: its final report (`output`) is the tool
    /// result the main agent's model receives.
    SubagentFinished {
        ok: bool,
        output: String,
        duration_ms: u64,
        call_id: String,
    },
    /// A fragment of one subagent spawn's own reply text, streamed for the
    /// drawer's inner chat.
    SubagentText {
        parent: String,
        text: String,
    },
    /// A fragment of one subagent spawn's own reasoning.
    SubagentReasoning {
        parent: String,
        text: String,
    },
    StreamDone {
        text: String,
        usage: TokenUsage,
    },
    /// The turn's display metadata, sent immediately before its terminal event
    /// ([`Event::StreamDone`] / [`Event::StreamCancelled`]) so the TUI's
    /// in-flight turn still owns it when the reply is committed: the model and
    /// scene the turn ran under, and how long it took. The TUI renders it as
    /// the dimmed footer under the assistant turn.
    TurnMeta {
        meta: crate::session::MessageMeta,
    },
    /// The agent is busy, so a submitted prompt was queued (steered) instead
    /// of starting a new turn; it will be sent as the next user turn once the
    /// agent finishes its current action (tool call, thinking, or text
    /// segment), or when the turn completes.
    PromptSteered {
        content: String,
    },
    /// A new user turn started streaming: either an accepted `SendMessage`
    /// (`steered: false`) or a dispatched steered prompt (`steered: true`, in
    /// which case the first queued entry must leave the chat display).
    /// `attachments` are the turn's attachment metadata (the media lives in
    /// the blob store; the TUI requests it with `LoadAttachmentMedia`).
    TurnStarted {
        content: String,
        attachments: Vec<Attachment>,
        steered: bool,
    },
    /// Reply to [`Command::LoadAttachmentMedia`]: the requested blobs. An
    /// absent blob (`bytes: None`) means the store cannot serve it (pruned
    /// or failed to load) — the TUI keeps its unloaded chip.
    AttachmentMedia {
        items: Vec<LoadedAttachment>,
    },
    /// Reply to [`Command::ProbeAttachments`]: the attach strip's per-path
    /// preview, order-aligned with the requested paths. The composer drops
    /// stale replies (an older `token`) when the pending set changed again.
    AttachmentsProbed {
        token: u64,
        items: Vec<crate::attachments::AttachmentProbe>,
    },
    /// Reply to [`Command::SearchAttachments`]: the files the `/attach` finder
    /// ranks for the query, best match first and already in attachment form
    /// (workspace-relative, or absolute outside the workspace). `error` carries
    /// the reason the directory could not be indexed instead. Stale replies (an
    /// older `token`) are dropped the same way as the probe's.
    AttachmentCandidates {
        token: u64,
        items: Vec<String>,
        error: Option<String>,
    },
    /// Reply to [`Command::ListDirectories`]: the subdirectories matching the
    /// typed path, already completed in the form being typed (`docs`,
    /// `~/shots`, `/tmp/x`). Stale replies (an older `token`) drop.
    DirectoryCandidates {
        token: u64,
        items: Vec<String>,
    },
    /// Reply to [`Command::AttachClipboard`]: an image read off the system
    /// clipboard and staged to a temp file, ready to enter the composer as a
    /// pending attachment. Failures are reported as [`Event::AttachmentNotice`]
    /// instead, so this event is only sent on success.
    ClipboardImage {
        attachment: crate::attachments::ClipboardAttachment,
    },
    /// A send-side attachment accommodation the user should know about
    /// (history images trimmed to the request budget or degraded to notes on
    /// a text-only target): shown in the status row until the next
    /// busy-state event replaces it.
    AttachmentNotice {
        text: String,
    },
    /// Reply to [`Command::RecallSteered`]: the recalled prompt content, or
    /// `None` when nothing was queued.
    SteeredRecalled {
        stacked: bool,
        content: Option<String>,
    },
    /// The steered queue was wiped by a session-level transition (new,
    /// loaded, or deleted session).
    SteeredCleared,
    StreamError {
        error: String,
    },
    StreamCancelled,
    /// The context budget overflowed and an LLM compaction summarizer call
    /// is now running (also brackets fork-with-summary and a manual
    /// `/compact`). No stream events arrive until the matching
    /// [`Event::CompactionFinished`], so the TUI must keep its busy indicator
    /// armed for the whole window.
    CompactionStarted,
    /// The compaction summarizer call finished (success or failure); the
    /// core task replays the interrupted turn (auto compaction), reloads the
    /// forked session (fork with summary), or reports
    /// [`Event::SessionCompacted`] (manual `/compact`) afterwards.
    CompactionFinished,
    /// A compaction did something the user should know about without it being a
    /// failure: a retained tail larger than its ceiling, so the session is still
    /// over budget and the next turn will compact again.
    CompactionNotice {
        text: String,
    },
    /// A manual compaction (`/compact`) finished and the session was
    /// reloaded: the summary message sits in the active path with the kept
    /// tail hanging under it, and the leaf points at the tail's tip so the
    /// compacted history stays fully on the active path. `session` is the
    /// reloaded in-memory state for the chat display and sidebar. Unlike
    /// [`Event::Forked`], no turn resumes afterwards.
    SessionCompacted {
        session: crate::Session,
    },
    /// The turn failed with a retryable error; the core task will re-send
    /// the turn after `delay_ms`. `message` is the failure's own text, which
    /// the TUI shows in its retry row; `reason` is a short kind label (the
    /// connection-failure kind, or the generic `Turn error`) that run mode
    /// prints. `attempt` is the upcoming retry number (1-based) out of
    /// `max_attempts` (from `[retry].max-retries`).
    RetryScheduled {
        reason: String,
        message: String,
        attempt: usize,
        max_attempts: usize,
        delay_ms: u64,
    },
    /// Per-request usage for one completed LLM request (main stream or
    /// worker), added to the session's running totals. `context_tokens` is
    /// the request's context footprint (see
    /// `shuvarie_llm::context_footprint`), reported for every request so the
    /// UI can anchor its context-occupancy display on the latest one from any
    /// agent; a worker's conversation is its own, so the session's compaction
    /// anchor and persisted request payload stay main-only.
    UsageUpdate {
        usage: TokenUsage,
        cost: f64,
        context_tokens: Option<u64>,
    },
    /// Authoritative cumulative usage for the active session, sent after a
    /// turn commits. Replaces (rather than adds to) any client-side running
    /// totals so live per-request updates resync to the persisted numbers.
    UsageSnapshot {
        usage: TokenUsage,
        cost: f64,
    },
    SessionsLoaded {
        sessions: Vec<SessionSummary>,
    },
    SessionLoaded {
        id: uuid::Uuid,
        title: String,
        session: crate::Session,
    },
    SessionDeleted {
        id: uuid::Uuid,
    },
    /// A session's title changed: a `/title` edit, or a background
    /// small-model generation replacing the provisional first-prompt
    /// heuristic. The TUI updates its title bar and terminal tab title when
    /// the changed session is the active one.
    SessionTitleChanged {
        id: uuid::Uuid,
        title: String,
    },
    /// An LLM title draft failed (no model resolved, the provider client could
    /// not be built, or the call itself errored). The session keeps its current
    /// title; the TUI shows `error` in the status bar.
    TitleError {
        error: String,
    },
    SessionError {
        error: String,
    },
    /// A session could not be entered (or its lock was lost mid-session):
    /// another live client holds the session-wide lock. The session list
    /// refreshes so the picker can show it as in use.
    SessionLocked {
        id: uuid::Uuid,
    },
    /// The session forked: the active path now ends at a different node (an
    /// `/undo` fork before the last user prompt, a `/tree` fork before a
    /// turn node, a `/tree` tool row walking to its reply, or a `/tree`
    /// delete of an on-path node rewinding to its parent). Carries the
    /// reloaded session plus the forked-away node's content to recall into
    /// the input (`prompt: Some`) or `None` for marker forks, walk-to-reply
    /// forks, rewinds, and automatic resumes (a replay, or the overflow
    /// continue after compaction — a plain turn retry keeps the pane's
    /// in-flight turn instead, since it finishes the interrupted reply rather
    /// than reloading the session).
    Forked {
        session: crate::Session,
        prompt: Option<String>,
    },
    /// Reply to [`Command::OpenTree`]: the freshly loaded session tree for
    /// the popup. Never touches the chat pane's state.
    SessionTree {
        session: crate::Session,
    },
    /// The active session was written to a JSON file (`/export`); `path` is
    /// the file it was written to.
    SessionExported {
        path: std::path::PathBuf,
    },
    SearchResults {
        hits: Vec<shuvarie_db::SearchHit>,
    },
    SearchError {
        error: String,
    },
    QuestionAsked {
        id: u64,
        questions: Vec<QuestionPrompt>,
    },
    /// A tool call hit an `ask` permission rule and is paused until the user
    /// answers; the TUI shows the `description` (the action plus the matched
    /// rule) and replies with [`Command::PermissionDecide`]. `allow_session`
    /// marks asks the user can grant for the rest of the session (paths and
    /// commands; scene confirmations are one-shot), and `allow_dir` marks
    /// path asks the user can additionally widen to everything in the asked
    /// file's directory for the session.
    PermissionRequested {
        id: u64,
        /// The `/btw` side-question fork that asked, when one did: the TUI
        /// routes the prompt to that fork's tab rather than the main turn.
        /// `None` for the main turn's own tools.
        side: Option<u64>,
        description: String,
        allow_session: bool,
        allow_dir: bool,
    },
    /// A command running in a shell tool wrote a GPG passphrase prompt to its
    /// controlling terminal (pinentry loopback mode) and is paused until the
    /// user answers. `prompt` is the text GPG printed, `command` the shell
    /// command that triggered it, and `attempt`/`max_attempts` the retry
    /// position (loopback pinentry exits on a wrong passphrase, so the command
    /// is re-run and asks again with the attempt bumped); the TUI replies
    /// with [`Command::PassphraseAnswer`].
    PassphraseRequested {
        id: u64,
        /// The `/btw` side-question fork that asked, when one did (see
        /// [`Event::PermissionRequested::side`]).
        side: Option<u64>,
        prompt: String,
        command: String,
        /// 1-based attempt number for the command run.
        attempt: usize,
        /// The attempt count the run gives up at.
        max_attempts: usize,
    },
    LspStatus {
        servers: Vec<shuvarie_lsp::LspStatus>,
    },
    LspDiagnostics {
        path: String,
        diagnostics: Vec<shuvarie_lsp::DiagnosticInfo>,
    },
    LspError {
        error: String,
    },
    /// The state of every configured MCP server: emitted at startup, after
    /// each turn's MCP connect pass, and by [`Command::McpList`] /
    /// [`Command::McpReconnect`]. The sidebar's MCP section renders it.
    McpStatus {
        servers: Vec<shuvarie_mcp::McpStatus>,
    },
    /// An MCP lifecycle action failed (unknown server name, or a connection
    /// attempt that did not complete). The per-server failure detail is
    /// carried by the following [`Event::McpStatus`].
    McpError {
        error: String,
    },
    SkillsLoaded {
        skills: Vec<crate::Skill>,
        warnings: Vec<crate::SkillWarning>,
    },
    /// The custom-command roster (`.shuvarie/commands` + the global config
    /// dir's `commands`), sent at startup and refreshed by
    /// [`Command::Reload`]. The TUI turns them into slash-menu entries and
    /// expands their templates on invocation.
    CustomCommandsLoaded {
        commands: Vec<crate::custom_commands::CustomCommand>,
        warnings: Vec<crate::custom_commands::CustomCommandWarning>,
    },
    /// A warning surfaced as a dismissible popup: the `shell.path` configured
    /// in config.kdl was not found (so `run_shell` falls back to the platform
    /// default shell), or a decision-model shell check is configured but
    /// cannot run (no decision provider selected, an unknown decision name, a
    /// rubric the protocol rejects).
    ShellWarning {
        message: String,
    },
    /// An OAuth-backed provider (ChatGPT, Copilot) started a device-code
    /// sign-in: the user must visit `verification_uri` and enter `user_code`
    /// in the browser; the provider completes sign-in automatically while it
    /// polls. Surfaced as a dismissible popup like [`Event::ShellWarning`].
    AuthPrompt {
        provider: String,
        verification_uri: String,
        user_code: String,
    },
    /// An OAuth device-flow sign-in completed: the provider holds a usable
    /// credential (a fresh browser authorization, or a cached/refreshed token
    /// accepted during a [`Command::AuthProviderLogin`] check).
    AuthSuccess {
        provider: String,
    },
    /// An OAuth sign-in failed or the client could not authorize: the device
    /// flow timed out or was declined, the provider does not use OAuth sign-in
    /// (an API key is required), or the connection name is unknown.
    AuthFailed {
        provider: String,
        error: String,
    },
    /// The configured scene set for the scene switcher, sent at startup:
    /// the built-in Default first, then the configured scenes in name order
    /// with their optional descriptions. Entries carry their switch identity
    /// (`SceneListEntry::id`, `None` = built-in Default) rather than bare
    /// names, so a configured scene named "Default" stays switchable.
    /// `default` is the scene new sessions start under (`None` = built-in
    /// Default). `warnings` carries one message per same-level scene
    /// conflict (a name defined by more than one source of the global or
    /// local config loads neither copy).
    ScenesLoaded {
        scenes: Vec<crate::scenes::SceneListEntry>,
        default: Option<String>,
        warnings: Vec<String>,
    },
    /// The active session's scene changed (`None` = built-in Default).
    SceneChanged {
        name: Option<String>,
    },
    /// The conversation's goals (`/goal`) changed: a `/goal` started one, the
    /// `goal` tool completed or cancelled it, the stop hook recorded a
    /// continuation, or the session was reset/loaded. `goals` is the whole
    /// board, oldest first, with at most one Active entry — the TUI renders the
    /// active goal above the composer and lists the rest in the sidebar.
    GoalChanged {
        goals: Vec<crate::goal::Goal>,
    },
    /// A scene switch failed: the agent is busy, or the scene name no longer
    /// resolves.
    SceneError {
        error: String,
    },
    /// The session's per-model usage changed: an assistant message carrying
    /// attribution was persisted (a committed turn, or a partial one cut by a
    /// cancel/error). `models` is the full deduped list, first-use ordered;
    /// `session_id` lets a stale event from a just-left session be dropped.
    ModelUsed {
        session_id: uuid::Uuid,
        models: Vec<crate::session::ModelUsage>,
    },
    /// A `/btw` side question's update. `id` names the fork (see
    /// [`Command::SideQuestion`]) whose own tab draws the event; the side run
    /// forks the conversation in memory and never writes to the store or the
    /// main session.
    SideQuestion {
        id: u64,
        event: SideQuestionEvent,
    },
}

/// One update from a `/btw` side-question run. These mirror the main turn's
/// stream events, but they belong to a detached fork: the TUI renders them in
/// the side-question panel and never commits them to the chat or the store.
#[derive(Debug, Clone)]
pub enum SideQuestionEvent {
    Started {
        question: String,
    },
    Token {
        content: String,
    },
    Reasoning {
        content: String,
    },
    ToolStarted {
        name: String,
        args: serde_json::Value,
        parent: Option<String>,
        call_id: String,
        waiting: bool,
    },
    ToolRunning {
        name: String,
        parent: Option<String>,
        call_id: String,
    },
    ToolFinished {
        name: String,
        ok: bool,
        output: String,
        parent: Option<String>,
        file_change: Option<FileChange>,
        streams: Option<ShellStreams>,
        duration_ms: u64,
        call_id: String,
    },
    ToolOutput {
        tool: String,
        parent: Option<String>,
        call_id: Option<String>,
        stdout: String,
        stderr: String,
    },
    ToolFileChange {
        tool: String,
        parent: Option<String>,
        call_id: String,
        file_change: FileChange,
    },
    ToolWaiting {
        tool: String,
        parent: Option<String>,
        call_id: String,
        waiting_for: String,
    },
    SubagentStarted {
        title: String,
        instruction: String,
        call_id: String,
        waiting: bool,
    },
    SubagentFinished {
        ok: bool,
        output: String,
        duration_ms: u64,
        call_id: String,
    },
    SubagentText {
        parent: String,
        text: String,
    },
    SubagentReasoning {
        parent: String,
        text: String,
    },
    Done,
    Cancelled,
    Error {
        error: String,
    },
}

/// One blob of a [`Event::AttachmentMedia`] reply.
#[derive(Debug, Clone)]
pub struct LoadedAttachment {
    pub sha256: String,
    /// The blob's bytes, or `None` when the store cannot serve it (pruned by
    /// garbage collection, or the read failed).
    pub bytes: Option<Vec<u8>>,
}
