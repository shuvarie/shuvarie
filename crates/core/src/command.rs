use shuvarie_config::{CodemodeEnabled, CodemodeMode, ProviderConfig, SettingEdit, SettingsScope};
use shuvarie_db::StoredScroll;

#[derive(Debug, Clone)]
pub enum Command {
    Ping,
    ListModels {
        provider_name: String,
    },
    AddProvider {
        id: String,
        config: ProviderConfig,
    },
    /// Register or overwrite a decision-model connection and make it the
    /// active one. The two halves are written together —
    /// `decision-providers { provider "<name>" { … } }` and
    /// `decision { provider "<name>"; model "<model>" }` — because a decision
    /// connection is unusable without a model. `connections.kdl` is the only
    /// store: Selune has no decision-vendor registry, so `model` is free text
    /// and nothing validates it until the first call.
    SetDecisionProvider {
        name: String,
        api_key: Option<String>,
        base_url: Option<String>,
        model: String,
    },
    /// Sign in to an OAuth-backed provider (`chatgpt`, `copilot`) through the
    /// device flow: the verification URL + user code surface as
    /// [`crate::Event::AuthPrompt`], and completion or failure arrives as
    /// [`crate::Event::AuthSuccess`] / [`crate::Event::AuthFailed`]. A cached
    /// or pasted credential is verified in place; providers without OAuth
    /// sign-in report a failure explaining that.
    AuthProviderLogin {
        name: String,
    },
    RemoveProvider {
        name: String,
    },
    SetActiveProvider {
        name: String,
    },
    SetActiveModel {
        model: String,
    },
    /// Cycle the active model's reasoning-effort variant (Ctrl+T): forward
    /// through the Selune catalog's variants, wrapping past the last back to
    /// the unset default. A no-op when the active model is not in the catalog.
    CycleVariant,
    /// Set the active model's reasoning-effort variant directly
    /// (`/variant [name]`). The TUI validates the value against the catalog
    /// before sending; `None` selects the unset default.
    SelectVariant {
        variant: Option<String>,
    },
    /// Set the configured TUI theme (`/theme [name[:variant]]`): writes
    /// `ui.theme` to the config file, `None` returning to the default
    /// (built-in Faerun by the terminal's mode). The TUI validates the value
    /// against the theme set before sending and reports the swap itself;
    /// the core reports [`crate::Event::ConfigSaved`] once the file is
    /// written.
    SetUiTheme {
        pref: Option<String>,
    },
    /// Set the `/codemode` switches that belong in the config file (`enabled`,
    /// `mode`, `store`) and persist them. The overlays' numeric budgets are
    /// deliberately not reachable from here: they are a one-time decision about
    /// cost and are edited where the rest of the numbers live, in
    /// `shuvarie.kdl`. The core reports [`crate::Event::ConfigSaved`] once the
    /// file is written; a request that matches the current settings is a no-op
    /// and writes nothing.
    SetCodemode {
        enabled: CodemodeEnabled,
        mode: CodemodeMode,
        store: bool,
    },
    /// Read both config layers and the merged config for the `/settings`
    /// overlay. The reply is [`crate::Event::SettingsLoaded`] with a snapshot
    /// carrying each layer's own file, the effective config, the paths, and
    /// whether the local layer may be written.
    LoadSettings,
    /// Apply a batch of staged `/settings` edits to one config layer and
    /// persist it. `None` resets a setting to its default (which removes the
    /// field from the file). The core reloads its own config on success and
    /// replies with [`crate::Event::SettingsLoaded`]; failures report
    /// [`crate::Event::ConfigError`].
    ApplySettings {
        scope: SettingsScope,
        edits: Vec<SettingEdit>,
    },
    /// Re-read this core's config chain and refresh the values cached from it,
    /// after another tab's core saved a `/settings` change.
    ReloadConfig,
    SaveConfig,
    NewSession,
    /// Start a user turn. `model` optionally overrides the streaming target
    /// for this turn only: a `<provider_kind>/<model>` spec resolved to a
    /// provider connection through the `default-providers` config (see
    /// `resolve_model_override`); `None` streams on the active provider.
    /// An unresolvable spec reports [`crate::Event::StreamError`]. A prompt
    /// queued behind a busy agent (steered) keeps its override.
    SendMessage {
        content: String,
        /// The composer's pending attachment paths for this turn: relative
        /// paths resolve against the workspace root, absolute paths are user
        /// intent. The core resolves them (sniffs, bounds images, converts
        /// documents) before the turn starts; any failure reports
        /// [`crate::Event::StreamError`] and aborts the send without
        /// persisting anything.
        attachments: Vec<String>,
        model: Option<String>,
    },
    /// Ask a side question (`/btw <question>`): fork the active conversation
    /// in memory and run one side turn on a copy of the history, leaving the
    /// main session, its in-flight turn, and the database untouched. Nothing
    /// the side run produces is written back. `id` is the fork's identity,
    /// assigned by the TUI (which puts the fork in its own tab) and carried
    /// by every [`crate::Event::SideQuestion`] update and by the fork's
    /// permission/passphrase asks. Several forks may run at once.
    SideQuestion {
        id: u64,
        question: String,
    },
    /// Start goal mode for `objective` (`/goal <objective>`): record it as the
    /// conversation's active goal (cancelling any goal that was active), then
    /// send it as a user turn — `/goal <objective>` is what the transcript and
    /// the model see. The turn runs under the goal-mode preamble with the
    /// `goal` tool offered, and once it ends the stop hook keeps starting new
    /// turns until the goal is completed or cancelled (or the user interrupts
    /// it). `objective` is trimmed; an empty one reports the usage as
    /// [`crate::Event::StreamError`].
    SetGoal {
        objective: String,
    },
    /// Stop the side question `id`, if it is still running. The side run never
    /// persists anything, so stopping it needs no cleanup.
    CancelSideQuestion {
        id: u64,
    },
    /// Switch the core into headless (non-interactive) mode, as `shuvarie run`
    /// does: the `question` tool is dropped from every turn's roster and the
    /// system preamble tells the model nobody can answer, so it picks the
    /// option it judges best and proceeds. Sent before the first
    /// [`Command::SendMessage`]; one-way for the lifetime of the core task.
    SetHeadless,
    /// Run a bash-mode (`!`-prefixed) command through the resolved shell.
    /// Display-only: the output never persists or reaches the model.
    RunBash {
        command: String,
    },
    CancelStream,
    ListSessions,
    /// Fetch attachment blob bytes for the TUI's display. The reply is one
    /// [`crate::Event::AttachmentMedia`] event whose items carry each hash's
    /// bytes (or `None` when the store cannot serve it). Only sent from the
    /// TUI; the request itself is read-only.
    LoadAttachmentMedia {
        hashes: Vec<String>,
    },
    /// Preview the composer's pending attachment paths for the attach strip:
    /// per-path existence/size/kind metadata only — no reads or conversion
    /// (the authoritative preparation runs at send time), so the handler
    /// answers directly instead of using the blocking pool. Reply:
    /// [`crate::Event::AttachmentsProbed`], matched by `token`. Read-only.
    ProbeAttachments {
        token: u64,
        paths: Vec<String>,
    },
    /// Rank files for the composer's `/attach` fuzzy finder (reply:
    /// [`crate::Event::AttachmentCandidates`], matched by `token`). `dir` is
    /// the directory to search — the command's argument, resolved like an
    /// attachment path (workspace-relative, absolute, or `~`-prefixed);
    /// `None`/empty searches the workspace root. The core keeps one file list
    /// per searched directory, so only the first request for a directory (or
    /// one pointing elsewhere) pays for the tree walk; the rest re-rank it.
    /// The walk runs on the blocking pool. Read-only.
    SearchAttachments {
        token: u64,
        dir: Option<String>,
        query: String,
    },
    /// Directory hints for the composer's attachment directory prompt (reply:
    /// [`crate::Event::DirectoryCandidates`], matched by `token`). `path` is the
    /// text being typed — an optional directory part plus a name prefix, in any
    /// of the forms an attachment path takes (workspace-relative, absolute, or
    /// `~`-prefixed) — and the reply completes each matching subdirectory in
    /// that same form. The handler answers directly: one `read_dir`, no blocking
    /// pool. Read-only.
    ListDirectories {
        token: u64,
        path: String,
    },
    /// Read an image off the system clipboard for the composer's
    /// paste-from-clipboard keybinding: run the configured or auto-detected
    /// reader program, sniff and fit its stdout, and stage the result to a temp
    /// file. Reply: [`crate::Event::ClipboardImage`] on success, or
    /// [`crate::Event::AttachmentNotice`] with the reason on failure. Runs on
    /// the blocking pool (it spawns a process).
    AttachClipboard,
    LoadSession {
        id: uuid::Uuid,
    },
    /// Persist the chat pane's last scroll position for a session, sent by
    /// the TUI when it is about to leave the session (switch or quit).
    SaveScroll {
        id: uuid::Uuid,
        scroll: StoredScroll,
    },
    DeleteSession {
        id: uuid::Uuid,
    },
    /// Rename the active session. The core trims the title; an empty (or
    /// unchanged) title is a no-op.
    SetTitle {
        title: String,
    },
    /// Draft the active session's title with the LLM configured under
    /// `ui.title` `llm` (defaults: the active provider's catalog small model
    /// and the built-in title prompt), from the active path's first user
    /// prompt. Reports [`crate::Event::SessionTitleChanged`] on success and
    /// [`crate::Event::SessionError`] when there is no session, no user
    /// prompt, or no resolvable model. A manual rename that lands while the
    /// call runs wins over the generated title.
    GenTitle,
    SearchHistory {
        query: String,
    },
    AnswerQuestion {
        id: u64,
        /// `None` when the user dismissed the question.
        answers: Option<Vec<Vec<String>>>,
    },
    /// The user's answer to a pending `ask` permission prompt (`id` from
    /// [`crate::Event::PermissionRequested`]). `Allow` grants one call,
    /// `AllowSession` also remembers the ask's scope for the rest of the
    /// run, `AllowDirSession` remembers the path's whole directory tree
    /// (path asks), and `Deny` cuts the turn. A missing id is a no-op.
    PermissionDecide {
        id: u64,
        decision: crate::permissions::PermissionAnswer,
    },
    /// The user's answer to a pending GPG passphrase prompt (`id` from
    /// [`crate::Event::PassphraseRequested`]). `None` cancels the prompt.
    PassphraseAnswer {
        id: u64,
        passphrase: Option<String>,
    },
    /// Fork the session: with `node: None`, walk to the active path's last
    /// user prompt (`/undo`); otherwise the fork targets `node`. Turn nodes
    /// fork *before* themselves — their parent becomes the tip and their
    /// content is recalled into the input — while summary/system nodes walk
    /// to themselves. With `after`, the targeted turn node is walked to
    /// instead: it becomes the tip and nothing is recalled (the tree's tool
    /// rows walk to their reply and reply rows walk to themselves this
    /// way). When `summarize`, an LLM summary of the prefix before the fork
    /// point is created first and the forked-away node is reparented under
    /// it.
    ForkSession {
        node: Option<u64>,
        summarize: bool,
        /// Fork *after* the node's turn instead of before it: the node
        /// itself becomes the tip and nothing is recalled into the input.
        after: bool,
    },
    /// Delete a subtree of the session tree: the node and all of its
    /// descendants, with their tool calls and embeddings. Deleting a node on
    /// the active path rewinds the path to the node's parent first (a root's
    /// deletion leaves an empty conversation) and reloads the chat pane;
    /// off-path deletions only refresh the tree. Refused while a turn runs.
    DeleteBranch {
        node: u64,
    },
    /// Manually compact the active session (`/compact [instruction]`): run
    /// the standard compaction flow over the active path (keep the recent
    /// tail within `keep_recent_tokens`, summarize the head, record the result
    /// as a checkpoint the request view sends in place of those rows) and
    /// reload the session, reporting [`crate::Event::SessionCompacted`].
    /// `instruction` optionally focuses the summary. Refused with
    /// [`crate::Event::SessionError`] while a turn is in flight, without an
    /// active session/provider/model, or when there is no summarizable span.
    CompactSession {
        instruction: Option<String>,
    },
    /// Undo the newest compaction (`/uncompact`): the session drops back to the
    /// checkpoint it replaced, or to its whole transcript when it was the first
    /// one. The transcript was never rewritten, so this is a pointer write; it
    /// reloads the session and reports [`crate::Event::SessionCompacted`].
    /// Refused while a turn is in flight, and reported as a no-op when the
    /// session has no checkpoint.
    RestoreCompaction,
    /// Load the active session's tree for the `/tree` popup; reports
    /// [`crate::Event::SessionTree`].
    OpenTree,
    /// Write the active session to a JSON file (`/export [path]`); `None`
    /// picks `<session_id>-<timestamp>.json` in the working directory.
    /// Reports [`crate::Event::SessionExported`] or
    /// [`crate::Event::SessionError`].
    ExportSession {
        path: Option<std::path::PathBuf>,
    },
    /// Switch the active session's scene (`None` = the built-in default
    /// scene). Refused with [`crate::Event::SceneError`] while a stream is
    /// busy or the name does not resolve.
    SwitchScene {
        name: Option<String>,
    },
    Replay,
    Reload,
    /// Recall the most recently steered prompt into the input area. `stacked`
    /// (Alt+Shift+Up) prepends the content to the existing text (separated by
    /// two line feeds) instead of overwriting it.
    RecallSteered {
        stacked: bool,
    },
    LspStart {
        name: String,
    },
    LspStop {
        name: String,
    },
    LspRestart {
        name: String,
    },
    LspList {
        all: bool,
        filter: Option<String>,
    },
    /// Snapshot the configured MCP servers' states and report
    /// [`crate::Event::McpStatus`] (`/mcp`).
    McpList,
    /// Force a fresh connection to an MCP server, dropping any existing one.
    /// Reports [`crate::Event::McpStatus`] on success; on failure
    /// [`crate::Event::McpError`] plus a status snapshot in which the server
    /// carries its failure detail.
    McpReconnect {
        name: String,
    },
    /// Sync one registry on demand from the chosen source: the built-in
    /// (Selune) registry — from its hosted source or from Selune's bundled
    /// catalog, which also refreshes the local save file — or a custom
    /// `[registries]` one from its `url`. A disabled registry, one without the
    /// requested source, or a built-in sync for a custom registry is reported
    /// as an error. Reports [`Event::RegistryLoaded`] or
    /// [`Event::RegistryError`], tagged with the registry id.
    SyncRegistry {
        /// The registry id (`selune` for the built-in one).
        registry: String,
        /// Which copy to sync from.
        source: crate::catalog::RegistrySource,
    },
}
