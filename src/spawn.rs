//! Spawning and stopping core tasks: one per workspace, which is one per TUI
//! tab.
//!
//! The process starts with a single core task in the directory it was launched
//! from. Every further tab spawns another through [`CoreSpawner`]: the same
//! `shuvarie_core::run` loop, but with everything the core used to read from
//! the process for itself — the workspace root, the permission rules, the
//! config chain, the store — resolved for that tab's directory instead. The
//! core reaches its root through its `Permissions`, so a second core needs no
//! process-wide state (`crates/core/src/permissions.rs`).
//!
//! Two pieces stay process-global on purpose:
//!
//! - the Selune catalog: `catalog::init` is idempotent per registry id, and the
//!   TUI reads the same catalog for its model pickers. Tabs are expected to
//!   agree on `registries`; a tab whose config disagrees changes lookups in
//!   every tab rather than only its own.
//! - `connections.kdl` and the `ui` prefs: the active provider, model, and theme
//!   are the user's, not a tab's. Each core loads `connections.kdl` itself, so
//!   the file remains the one authority.

use std::path::{Path, PathBuf};

use shuvarie_core::permissions::Permissions;
use shuvarie_core::{
    Command, Config, Connections, Event as CoreEvent, StartupSession, TrustFile, TrustGrants,
};
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::task::JoinHandle;

/// Depth of the command and event channels a core is driven through.
const COMMAND_BUFFER: usize = 64;
const EVENT_BUFFER: usize = 64;

/// One running core task: the channels that drive it and the task itself.
pub struct CoreHandle {
    /// Commands into this core.
    pub cmd_tx: Sender<Command>,
    /// Events out of it.
    pub event_rx: Receiver<CoreEvent>,
    /// The agent's working root: the workspace the core resolves tool paths
    /// and shell cwd against (a linked worktree when it runs in one).
    /// Canonicalized, so the permission rules (which canonicalize their own
    /// paths) and every resolved tool path agree on the same base.
    root: PathBuf,
    /// The project directory the user opened: the base for the config chain,
    /// trust, store, skills, context files, and attachments. Equal to `root`
    /// when the agent runs in the main worktree.
    project_root: PathBuf,
    /// The linked worktree's name when the core runs in one (`None` = main).
    worktree: Option<String>,
    join: JoinHandle<()>,
}

impl CoreHandle {
    /// The workspace this core runs in: what its tab's sidebar shows and what
    /// `/newtab` inherits when it is given no directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The project directory the core's config chain, trust, store, and
    /// context files are anchored to.
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// The linked worktree's name when this core runs in one.
    pub fn worktree(&self) -> Option<&str> {
        self.worktree.as_deref()
    }

    /// Splits the handle into what the render loop drives separately: the
    /// command sender (shared with the App), the event receiver (turned into the
    /// loop's stream), and the task that stops it. [`Self::shutdown`] is the
    /// fused form of the same thing, for the single-core callers.
    pub fn into_parts(self) -> CoreParts {
        let CoreHandle {
            cmd_tx,
            event_rx,
            root,
            join,
            ..
        } = self;
        CoreParts {
            cmd_tx,
            event_rx,
            root,
            join,
        }
    }

    /// Stops this core: drops its command sender and waits for the task, which
    /// releases its session lock and shuts its LSP and MCP managers down.
    ///
    /// Every other clone of `cmd_tx` must be gone first — the App holds one —
    /// or the core's select loop never sees its channel close.
    pub async fn shutdown(self) -> Result<(), String> {
        let CoreParts { cmd_tx, join, .. } = self.into_parts();
        drop(cmd_tx);
        join.await.map_err(|e| format!("core task failed: {e}"))
    }
}

/// A core's pieces, separated (see [`CoreHandle::into_parts`]).
pub struct CoreParts {
    pub cmd_tx: Sender<Command>,
    pub event_rx: Receiver<CoreEvent>,
    /// The workspace the core was spawned for.
    pub root: PathBuf,
    pub join: JoinHandle<()>,
}

/// Builds core tasks for workspaces other than the one the process started in.
///
/// Everything a spawn needs that is a property of the *process* rather than of a
/// workspace is captured here at startup; everything that is a property of the
/// workspace is resolved per spawn from the tab's directory.
#[derive(Clone)]
pub struct CoreSpawner {
    /// The `--config` file the process was started with, if any. An explicit
    /// file is a user override, so every tab reads it rather than discovering
    /// the chain of its own directory.
    config_path: Option<PathBuf>,
    /// The grants a workspace with no recorded trust decision starts under. A
    /// tab never prompts — opening one must not yank the terminal into a dialog
    /// from a key press — so an unrecorded workspace inherits the startup
    /// workspace's decision.
    fallback_grants: TrustGrants,
    /// `--transient`: every core runs on its own in-memory database.
    transient: bool,
}

impl CoreSpawner {
    pub fn new(
        config_path: Option<PathBuf>,
        fallback_grants: TrustGrants,
        transient: bool,
    ) -> Self {
        Self {
            config_path,
            fallback_grants,
            transient,
        }
    }

    /// Starts a core task whose workspace is `root`.
    ///
    /// `startup` is the session to resume; a new tab passes
    /// [`StartupSession::None`] and starts on an empty transcript. The error is
    /// the user-facing reason the tab could not start (an unreadable directory,
    /// an unparseable config), which the TUI shows instead of opening the tab.
    pub async fn spawn(
        &self,
        root: &Path,
        worktree: Option<&str>,
        startup: StartupSession,
    ) -> Result<CoreHandle, String> {
        let project_root =
            std::fs::canonicalize(root).map_err(|e| format!("{}: {e}", root.display()))?;
        if !project_root.is_dir() {
            return Err(format!("{} is not a directory", project_root.display()));
        }

        let grants = self.grants_for(&project_root)?;
        let config = self.config_for(&project_root, &grants)?;
        // The scene set is the tab's own: a workspace may drop scenes into its
        // `.shuvarie/scene.d`, and the core runs the turns it is given.
        let scenes =
            Config::load_scenes(&config, &project_root, &grants, self.config_path.as_deref())
                .map_err(|e| format!("scenes: {e}"))?;
        let store = if self.transient {
            shuvarie_db::Store::open_in_memory().await
        } else {
            shuvarie_db::Store::for_workspace(&project_root, config.db.global_store).await
        }
        .map_err(|e| format!("store: {e}"))?;
        let connections = Connections::load().map_err(|e| format!("connections: {e}"))?;

        // Which worktree to enter: an explicit `--worktree` wins; otherwise a
        // resumed session re-enters the worktree it recorded, falling back to
        // the main worktree (with a warning) if it can no longer be opened.
        let mut warnings: Vec<String> = Vec::new();
        let requested = match worktree {
            Some(name) => Some(name.to_string()),
            None => self.session_worktree(&store, startup).await,
        };
        let (agent_root, resolved_worktree) = match requested {
            Some(name) => match shuvarie_core::worktree::ensure(&project_root, &name) {
                Ok(checkout) => {
                    if let Some(warning) = checkout.warning {
                        warnings.push(format!("worktree `{name}`: {warning}"));
                    }
                    (checkout.agent_root, Some(name))
                }
                Err(error) if worktree.is_some() => return Err(error),
                Err(error) => {
                    warnings.push(format!(
                        "could not re-enter worktree `{name}` ({error}); using the main worktree"
                    ));
                    (project_root.clone(), None)
                }
            },
            None => (project_root.clone(), None),
        };
        // The permission rules are compiled against the agent's root, which is
        // where the core reads every relative tool path, runs `run_shell`, and
        // roots its LSP servers.
        let permissions = Permissions::build(&config.permissions, &agent_root)
            .map_err(|e| format!("permissions: {e}"))?;

        let (cmd_tx, cmd_rx) = channel::<Command>(COMMAND_BUFFER);
        let (event_tx, event_rx) = channel::<CoreEvent>(EVENT_BUFFER);
        for warning in warnings {
            let _ = event_tx
                .send(CoreEvent::ShellWarning { message: warning })
                .await;
        }
        let join = tokio::spawn(shuvarie_core::run_in(
            project_root.clone(),
            resolved_worktree.clone(),
            config,
            connections,
            store,
            startup,
            self.config_path.clone(),
            None,
            std::sync::Arc::new(permissions),
            grants,
            scenes,
            cmd_rx,
            event_tx,
        ));
        Ok(CoreHandle {
            cmd_tx,
            event_rx,
            root: agent_root,
            project_root,
            worktree: resolved_worktree,
            join,
        })
    }

    /// The worktree a resumed startup session recorded, if any. Only the
    /// session row is read (`-c`/`-s`); a fresh session starts in the main
    /// worktree.
    async fn session_worktree(
        &self,
        store: &shuvarie_db::Store,
        startup: StartupSession,
    ) -> Option<String> {
        let mut store = store.clone();
        match startup {
            StartupSession::None => None,
            StartupSession::MostRecent => store
                .most_recent_session()
                .await
                .ok()
                .flatten()
                .and_then(|session| session.worktree),
            StartupSession::Session(id) => store
                .load_session(id)
                .await
                .ok()
                .and_then(|session| session.worktree),
        }
    }

    /// The grants `root` runs under: its recorded trust decision, else the
    /// startup workspace's. Never prompts and never writes.
    fn grants_for(&self, root: &Path) -> Result<TrustGrants, String> {
        let file = TrustFile::load().map_err(|e| format!("trusts: {e}"))?;
        Ok(file
            .lookup_record(root)
            .map(|record| record.grants.clone())
            .unwrap_or_else(|| self.fallback_grants.clone()))
    }

    /// The config chain `root` runs under: the explicit `--config` file when one
    /// was given, else the chain discovered from the tab's own directory.
    fn config_for(&self, root: &Path, grants: &TrustGrants) -> Result<Config, String> {
        match &self.config_path {
            Some(path) => Config::load_explicit(path),
            None => Config::load_trusted(root, grants),
        }
        .map_err(|e| format!("config: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// How long a spawned core gets to report its startup before the test calls
    /// it stuck (the cores announce these immediately; the slack is for a loaded
    /// machine, not for real work).
    const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

    /// Seeds one custom command in `root`. The roster is loaded from
    /// `<root>/.shuvarie/commands`, so which commands a core reports is a direct
    /// probe of the root it resolved.
    fn seed_command(root: &Path, command: &str) {
        let dir = root
            .join(shuvarie_core::WORKSPACE_DIR_NAME)
            .join("commands")
            .join(command);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("command.md"), "Do the thing.\n").unwrap();
    }

    /// A spawner reading an explicit empty config, so a test never picks up the
    /// user's config chain, registries, or skills. The state directory is
    /// relocated the same way: a spawned core seeds the registry save there, and
    /// that must never be the machine's real one.
    fn spawner(dir: &Path) -> CoreSpawner {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let state = std::env::temp_dir().join(format!("shuvarie-state-{}", std::process::id()));
            std::fs::create_dir_all(&state).unwrap();
            // SAFETY: set once for this test process, before any core resolves
            // the catalog. The catalog URL points nowhere: the registry seed
            // must fail fast on a refused connection rather than reach the
            // hosted registry from a test.
            unsafe {
                std::env::set_var(shuvarie_core::STATE_HOME_ENV, &state);
                std::env::set_var("CATALOG_URL", "http://127.0.0.1:1/providers.json");
            }
        });
        let config = dir.join("config.kdl");
        std::fs::write(&config, "").unwrap();
        CoreSpawner::new(Some(config), TrustGrants::all(), false)
    }

    /// The command names the core reports at startup.
    async fn commands_of(core: &mut CoreHandle) -> Vec<String> {
        loop {
            let event = tokio::time::timeout(STARTUP_TIMEOUT, core.event_rx.recv())
                .await
                .expect("the core reports its startup")
                .expect("the core is running");
            if let CoreEvent::CustomCommandsLoaded { commands, .. } = event {
                return commands.into_iter().map(|command| command.name).collect();
            }
        }
    }

    /// Two roots, two cores, one process: each resolves the workspace it was
    /// spawned for, which is what makes a tab a separate agent.
    #[tokio::test]
    async fn each_core_resolves_the_workspace_it_was_spawned_for() {
        let alpha = tempfile::TempDir::new().unwrap();
        let beta = tempfile::TempDir::new().unwrap();
        let config_dir = tempfile::TempDir::new().unwrap();
        seed_command(alpha.path(), "alpha-only");
        seed_command(beta.path(), "beta-only");
        let spawner = spawner(config_dir.path());

        let mut a = spawner
            .spawn(alpha.path(), None, StartupSession::None)
            .await
            .unwrap();
        let mut b = spawner
            .spawn(beta.path(), None, StartupSession::None)
            .await
            .unwrap();

        assert_eq!(commands_of(&mut a).await, ["alpha-only"]);
        assert_eq!(commands_of(&mut b).await, ["beta-only"]);

        // The root is canonicalized, so it is the base the permission rules and
        // the resolved tool paths share.
        assert_eq!(a.root(), alpha.path().canonicalize().unwrap());
        assert_eq!(b.root(), beta.path().canonicalize().unwrap());

        a.shutdown().await.unwrap();
        b.shutdown().await.unwrap();
    }

    /// A tab pointed at somewhere that is not a usable directory is rejected with
    /// the reason the user needs, instead of half-opening a session.
    #[tokio::test]
    async fn a_workspace_that_is_not_a_directory_is_rejected() {
        let dir = tempfile::TempDir::new().unwrap();
        let spawner = spawner(dir.path());

        let missing = dir.path().join("no-such-project");
        let Err(error) = spawner.spawn(&missing, None, StartupSession::None).await else {
            panic!("a missing directory must not spawn a core");
        };
        assert!(error.contains("no-such-project"), "{error}");

        let file = dir.path().join("a-file");
        std::fs::write(&file, "x").unwrap();
        let Err(error) = spawner.spawn(&file, None, StartupSession::None).await else {
            panic!("a file must not spawn a core");
        };
        assert!(error.contains("is not a directory"), "{error}");
    }

    /// A workspace with no recorded trust decision runs under the startup
    /// workspace's grants: opening a tab never prompts.
    #[tokio::test]
    async fn an_unrecorded_workspace_inherits_the_startup_grants() {
        let dir = tempfile::TempDir::new().unwrap();
        let workspace = tempfile::TempDir::new().unwrap();
        let grants = TrustGrants::none();
        let config = dir.path().join("config.kdl");
        std::fs::write(&config, "").unwrap();
        let spawner = CoreSpawner::new(Some(config), grants.clone(), false);

        assert_eq!(
            spawner.grants_for(workspace.path().canonicalize().unwrap().as_path()),
            Ok(grants)
        );
    }

    /// A temp git repository with one committed file.
    fn git_repo(name: &str) -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix(&format!("shuvarie-spawn-{name}-"))
            .tempdir()
            .unwrap();
        let path = dir.path();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(path)
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q"]);
        run(&["config", "user.name", "shuvarie"]);
        run(&["config", "user.email", "shuvarie@example.invalid"]);
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("a.txt"), "one\n").unwrap();
        run(&["add", "--all"]);
        run(&["commit", "-qm", "init"]);
        dir
    }

    /// `--worktree <name>` runs the agent in the linked worktree, while the
    /// project root (config chain, trust, store, custom commands) stays the
    /// original checkout.
    #[tokio::test]
    async fn a_worktree_core_uses_the_worktree_a_root_and_the_project_as_anchor() {
        let repo = git_repo("worktree");
        let project = repo.path().canonicalize().unwrap();
        // Untracked project-local command: it lives only in the project root,
        // so reporting it proves the core's project anchor is not the worktree.
        seed_command(&project, "project-only");
        let config_dir = tempfile::TempDir::new().unwrap();
        let spawner = spawner(config_dir.path());

        let mut core = spawner
            .spawn(&project, Some("topic"), StartupSession::None)
            .await
            .unwrap();
        assert_eq!(core.project_root(), project.as_path());
        assert_eq!(core.worktree(), Some("topic"));
        let agent_root = core.root().to_path_buf();
        assert_ne!(agent_root, project, "the agent root is the worktree");
        assert!(
            agent_root.starts_with(project.join(".git/shuvarie/worktrees")),
            "unexpected agent root: {}",
            agent_root.display()
        );
        assert_eq!(
            std::fs::read_to_string(agent_root.join("a.txt")).unwrap(),
            "one\n"
        );
        assert!(
            !agent_root.join(".shuvarie").exists(),
            "the untracked project dir is not in the worktree"
        );
        assert_eq!(commands_of(&mut core).await, ["project-only"]);

        core.shutdown().await.unwrap();
        // The branch was created on the prefixed name and the checkout is clean.
        let branch = std::process::Command::new("git")
            .args(["-C", project.to_str().unwrap(), "branch", "--list"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&branch.stdout).contains("shuvarie/topic"),
            "{}",
            String::from_utf8_lossy(&branch.stdout)
        );
    }

    /// Resuming a session re-enters the worktree it recorded, without a
    /// `--worktree` flag.
    #[tokio::test]
    async fn a_resumed_session_reenters_its_recorded_worktree() {
        let repo = git_repo("resume");
        let project = repo.path().canonicalize().unwrap();
        let config_dir = tempfile::TempDir::new().unwrap();
        let spawner = spawner(config_dir.path());

        let session_id = {
            let mut store = shuvarie_db::Store::for_workspace(&project, false)
                .await
                .unwrap();
            store
                .create_session_with_worktree("resumed", None, None, None, Some("topic"))
                .await
                .unwrap()
        };
        let core = spawner
            .spawn(&project, None, StartupSession::Session(session_id))
            .await
            .unwrap();
        assert_eq!(core.worktree(), Some("topic"));
        assert_ne!(core.root(), project.as_path());
        core.shutdown().await.unwrap();
    }

    /// A recorded worktree that can no longer be opened falls back to the main
    /// worktree and reports why, instead of failing the resume.
    #[tokio::test]
    async fn an_unenterable_recorded_worktree_falls_back_to_main_with_a_warning() {
        // The project is not a git repository at all, so `ensure("topic")`
        // fails when the recorded worktree is re-entered.
        let project = tempfile::TempDir::new().unwrap();
        let project = project.path().canonicalize().unwrap();
        let config_dir = tempfile::TempDir::new().unwrap();
        let spawner = spawner(config_dir.path());
        let session_id = {
            let mut store = shuvarie_db::Store::for_workspace(&project, false)
                .await
                .unwrap();
            store
                .create_session_with_worktree("plain", None, None, None, Some("topic"))
                .await
                .unwrap()
        };
        let mut core = spawner
            .spawn(&project, None, StartupSession::Session(session_id))
            .await
            .unwrap();
        assert_eq!(core.root(), project.as_path());
        assert_eq!(core.worktree(), None);
        let mut warned = false;
        loop {
            let event = tokio::time::timeout(STARTUP_TIMEOUT, core.event_rx.recv())
                .await
                .expect("the core reports its startup")
                .expect("the core is running");
            if let CoreEvent::ShellWarning { message } = &event {
                assert!(message.contains("could not re-enter worktree"), "{message}");
                warned = true;
            }
            if matches!(event, CoreEvent::CustomCommandsLoaded { .. }) {
                break;
            }
        }
        assert!(warned, "the fallback warning reaches the UI");
        core.shutdown().await.unwrap();
    }
}
