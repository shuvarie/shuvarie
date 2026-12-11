//! `shuvarie server …` and `shuvarie channels`: the daemon's command line.
//!
//! Auto-start follows the lock, not the socket: connect first, and only when that fails
//! ask the lock whether a daemon is coming up (wait) or gone (unlink the stale socket and
//! spawn). Without that distinction two clients can both unlink the socket and both
//! spawn a daemon, and the loser's socket is immediately dead.
//!
//! Spawning detaches properly — a new session on Unix, no inherited standard handles,
//! output into the log — because the daemon must outlive the terminal that started it.
//! A daemon killed when its spawning client exits would take every other client's
//! channels with it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::Subcommand;

/// How long a freshly spawned daemon gets to bind its socket.
const SPAWN_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a client waits for a daemon that is already starting.
const STARTING_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(clap::Args)]
pub struct ServerArgs {
    #[command(subcommand)]
    pub command: ServerSubcommand,
}

#[derive(Subcommand)]
pub enum ServerSubcommand {
    /// Start the daemon in the background (idempotent)
    Start(StartArgs),
    /// Stop the daemon, cancelling in-flight turns first
    Stop(StopArgs),
    /// Report whether a daemon is running and what it is doing
    Status,
    /// Stop the daemon if it is running, then start it again
    Restart(StopArgs),
    /// Run the daemon in the foreground, logging to the terminal
    #[command(hide = true)]
    Run(RunArgs),
    /// Show the daemon's log
    Logs(LogsArgs),
    /// Delete the channels of workspaces whose directory has gone
    Vacuum(VacuumArgs),
}

#[derive(clap::Args)]
pub struct LogsArgs {
    /// How many trailing lines to print
    #[arg(short = 'n', long, default_value_t = 50, value_name = "N")]
    pub lines: usize,
    /// Keep printing lines as they are written
    #[arg(short = 'f', long)]
    pub follow: bool,
    /// Print the log's path instead of its contents
    #[arg(long)]
    pub path: bool,
    /// Show the previous log — the one the last rotation moved aside — instead of the current one
    #[arg(long)]
    pub previous: bool,
}

#[derive(clap::Args)]
pub struct StartArgs {
    /// Stay in the foreground instead of detaching
    #[arg(long)]
    pub foreground: bool,
    /// Run every channel on an in-memory store (`--transient`)
    #[arg(long)]
    pub transient: bool,
}

#[derive(clap::Args)]
pub struct StopArgs {
    /// Kill an unresponsive daemon instead of asking it to stop
    #[arg(long)]
    pub force: bool,
}

#[derive(clap::Args)]
pub struct RunArgs {
    #[arg(long)]
    pub transient: bool,
}

#[derive(clap::Args)]
pub struct VacuumArgs {
    /// Report what would be deleted without deleting anything
    #[arg(long)]
    pub dry_run: bool,
}

/// A `String` error from the daemon client, in `color_eyre`'s report type.
fn eyre(message: String) -> color_eyre::Report {
    color_eyre::eyre::eyre!(message)
}

/// Runs `shuvarie server …`.
pub async fn run(args: ServerArgs, config_path: Option<&PathBuf>) -> color_eyre::Result<()> {
    match args.command {
        ServerSubcommand::Start(args) => start(args, config_path).await,
        ServerSubcommand::Stop(stop_args) => stop(stop_args).await,
        ServerSubcommand::Status => status().await,
        ServerSubcommand::Restart(stop_args) => {
            stop(stop_args).await?;
            start(
                StartArgs {
                    foreground: false,
                    transient: false,
                },
                config_path,
            )
            .await
        }
        ServerSubcommand::Run(run_args) => {
            let db = match config_path {
                Some(path) => shuvarie_core::Config::load_explicit(path)?.db,
                None => shuvarie_core::Config::load()?.db,
            };
            shuvarie_server::run_foreground(shuvarie_server::RunOptions {
                config_path: config_path.cloned(),
                transient: run_args.transient,
                db,
                dirs: None,
            })
            .await
            .map_err(|message| color_eyre::eyre::eyre!(message))
        }
        ServerSubcommand::Logs(logs) => logs_cmd(logs).await,
        ServerSubcommand::Vacuum(vacuum) => {
            // A destructive command goes through the daemon, because the daemon is the
            // one process allowed to open the store.
            let mut client = ensure_running().await?;
            let channels = client.vacuum(vacuum.dry_run).await.map_err(eyre)?;
            if vacuum.dry_run {
                println!("{channels} channel(s) would be deleted");
            } else {
                println!("{channels} channel(s) deleted");
            }
            Ok(())
        }
    }
}

async fn start(args: StartArgs, config_path: Option<&PathBuf>) -> color_eyre::Result<()> {
    if let Ok(mut client) = shuvarie_server::Client::connect().await {
        let info = client.status().await.map_err(eyre)?;
        println!(
            "server already running (pid {}, {} channel(s) hosted)",
            info.pid, info.hosted_channels
        );
        return Ok(());
    }

    if args.foreground {
        let db = match config_path {
            Some(path) => shuvarie_core::Config::load_explicit(path)?.db,
            None => shuvarie_core::Config::load()?.db,
        };
        return shuvarie_server::run_foreground(shuvarie_server::RunOptions {
            config_path: config_path.cloned(),
            transient: args.transient,
            db,
            dirs: None,
        })
        .await
        .map_err(|message| color_eyre::eyre::eyre!(message));
    }

    spawn_detached(config_path, args.transient)?;
    wait_until_serving().await?;
    let info = shuvarie_server::Client::connect()
        .await
        .map_err(eyre)?
        .status()
        .await
        .map_err(eyre)?;
    println!("server started (pid {})", info.pid);
    Ok(())
}

async fn stop(args: StopArgs) -> color_eyre::Result<()> {
    println!("{}", shuvarie_server::stop(args.force).await.map_err(eyre)?);
    Ok(())
}

async fn status() -> color_eyre::Result<()> {
    let status = shuvarie_server::status().await;
    println!("{}", status.summary());
    if let Some(info) = &status.info {
        println!("  socket   {}", info.socket.display());
        println!("  data     {}", info.data_dir.display());
        println!("  protocol {}", info.protocol);
        println!("  version  {}", info.version);
        if let Some(fds) = info.open_fds {
            println!("  fds      {fds}");
        }
        // The same comparison the TUI makes at startup, printed rather than popped up:
        // `status` is where someone looks *because* something felt stale, so the one place
        // the answer already exists should say it.
        for warning in skew(&info.version, &info.env_fingerprint).warnings() {
            println!("  ⚠ {warning}");
        }
    }
    println!("  lock     {}", status.lock.display());
    Ok(())
}

/// This client against a daemon described by `version` and `env_fingerprint`.
///
/// A free function so the comparison is testable without a socket: `status` reads the
/// daemon's own report, which is exactly the pair [`shuvarie_ipc::Skew::of`] takes.
fn skew(version: &str, env_fingerprint: &str) -> shuvarie_ipc::Skew {
    shuvarie_ipc::Skew::of(
        &shuvarie_ipc::ServerInfo {
            version: version.to_string(),
            env_fingerprint: env_fingerprint.to_string(),
            ..shuvarie_ipc::ServerInfo::default()
        },
        &shuvarie_ipc::env_fingerprint(),
    )
}

/// `shuvarie server logs`: the daemon's own output.
///
/// The daemon detaches, so its stdout and stderr go to a file and there is no terminal to
/// scroll back. Without this the log is only reachable by knowing the path, which is the sort
/// of thing that turns "why did it not start" into a bug report.
async fn logs_cmd(args: LogsArgs) -> color_eyre::Result<()> {
    let path = if args.previous {
        shuvarie_ipc::paths::rotated_log_path()
    } else {
        shuvarie_ipc::paths::log_path()
    }
    .map_err(|e| color_eyre::eyre::eyre!("resolve the log path: {e}"))?;
    if args.path {
        println!("{}", path.display());
        return Ok(());
    }
    if !path.exists() {
        // Not an error: a daemon that has never started has no log, and that is a
        // legitimate state for a fresh install.
        println!("no log yet at {}", path.display());
        return Ok(());
    }
    let contents = std::fs::read_to_string(&path)
        .map_err(|e| color_eyre::eyre::eyre!("read {}: {e}", path.display()))?;
    for line in tail(&contents, args.lines) {
        println!("{line}");
    }
    if args.follow {
        follow(&path).await?;
    }
    Ok(())
}

/// The last `count` lines of `contents`, without the trailing newline artifacts of a
/// partially written line.
fn tail(contents: &str, count: usize) -> Vec<&str> {
    let lines: Vec<&str> = contents.lines().collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].to_vec()
}

/// Prints what is appended to `path` until interrupted.
///
/// Polls rather than using an inotify watch: this is a human watching a log, so 250 ms of
/// latency is invisible, and one loop is portable to Windows without a second file-watching
/// dependency. A daemon that restarts rotates the log underneath, so a file that shrinks is
/// re-read from the beginning instead of silently going quiet.
async fn follow(path: &Path) -> color_eyre::Result<()> {
    use std::io::Read as _;

    let mut offset = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if meta.len() < offset {
            // Truncated or replaced: start over rather than sit past the end forever.
            offset = 0;
        }
        if meta.len() == offset {
            continue;
        }
        let Ok(mut file) = std::fs::File::open(path) else {
            continue;
        };
        use std::io::Seek as _;
        if file.seek(std::io::SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let mut fresh = String::new();
        if file.read_to_string(&mut fresh).is_ok() && !fresh.is_empty() {
            print!("{fresh}");
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
            offset = meta.len();
        }
    }
}

/// Spawns `shuvarie server run --foreground` as a detached process.
///
/// The child must not be tied to this terminal: a new session on Unix, no inherited
/// standard handles, and its output in the log. `CREATE_NO_WINDOW`/`DETACHED_PROCESS`
/// is the Windows equivalent and is set where that platform is built.
fn spawn_detached(config_path: Option<&PathBuf>, transient: bool) -> color_eyre::Result<()> {
    let exe = std::env::current_exe()
        .map_err(|e| color_eyre::eyre::eyre!("locate the shuvarie binary: {e}"))?;
    let log_path = shuvarie_ipc::paths::log_path()
        .map_err(|e| color_eyre::eyre::eyre!("resolve the log path: {e}"))?;
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Rotate before opening for append, which is the only moment nothing holds the file.
    // A failed rotation is reported and ignored: losing a generation of log is not a reason
    // to refuse to start the daemon.
    match shuvarie_ipc::paths::rotate_log(&log_path, shuvarie_ipc::paths::LOG_MAX_BYTES) {
        Ok(true) => println!("rotated the previous log to server.log.1"),
        Ok(false) => {}
        Err(error) => eprintln!("warning: could not rotate {}: {error}", log_path.display()),
    }
    let log = shuvarie_ipc::paths::open_log(&log_path)?;

    // The daemon re-invokes this binary in its hidden foreground form, so there is one
    // code path for serving and no second entry point to keep in sync.
    let mut command = std::process::Command::new(exe);
    command.arg("server").arg("run");
    if transient {
        command.arg("--transient");
    }
    if let Some(path) = config_path {
        command.arg("--config").arg(path);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log.try_clone()?))
        .stderr(std::process::Stdio::from(log))
        .env("SHUVARIE_DAEMON", "1");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // A new session detaches from the controlling terminal, so closing it does not
        // send SIGHUP to the daemon.
        // SAFETY: `setsid` is async-signal-safe and touches no memory.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }

    command.spawn()?;
    println!("starting server (log: {})", log_path.display());
    Ok(())
}

/// Waits for the socket to answer, distinguishing "starting" from "died".
async fn wait_until_serving() -> color_eyre::Result<()> {
    let deadline = Instant::now() + SPAWN_TIMEOUT;
    // The reason the last attempt failed, reported if the deadline passes: "connection
    // refused" and "no server is running" point at different problems.
    let mut last;
    loop {
        match shuvarie_server::Client::connect().await {
            Ok(_) => return Ok(()),
            Err(message) => last = message,
        }
        if Instant::now() > deadline {
            let tail = log_tail(20)
                .map(|text| format!("\n--- {} ---\n{text}", log_path_display()))
                .unwrap_or_default();
            return Err(color_eyre::eyre::eyre!(
                "the server did not start within {}s: {}{tail}",
                SPAWN_TIMEOUT.as_secs(),
                if last.is_empty() {
                    "no reason reported".to_string()
                } else {
                    last
                }
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn log_path_display() -> String {
    shuvarie_ipc::paths::log_path()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "the server log".to_string())
}

/// The last `lines` lines of the daemon log, for a failed start.
fn log_tail(lines: usize) -> Option<String> {
    let path = shuvarie_ipc::paths::log_path().ok()?;
    let contents = std::fs::read_to_string(path).ok()?;
    let all: Vec<&str> = contents.lines().collect();
    let tail = all.len().saturating_sub(lines);
    Some(all[tail..].join("\n"))
}

/// Connects, starting the daemon first if there is none — what every command that
/// needs a catalogue does.
pub async fn ensure_running() -> color_eyre::Result<shuvarie_server::Client> {
    if let Ok(client) = shuvarie_server::Client::connect().await {
        return Ok(client);
    }

    // A daemon that is *starting* must be waited for, not spawned over: two `shuvarie`
    // invocations at once would otherwise both unlink the socket and both spawn.
    if let Some(holder) = lock_holder() {
        let deadline = Instant::now() + STARTING_TIMEOUT;
        loop {
            if let Ok(client) = shuvarie_server::Client::connect().await {
                return Ok(client);
            }
            if Instant::now() > deadline {
                return Err(color_eyre::eyre::eyre!(
                    "a server (pid {}) holds the lock but is not answering; \
                     `shuvarie server stop --force` to clear it",
                    holder.pid
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    let socket = shuvarie_ipc::paths::socket_path()
        .map_err(|e| color_eyre::eyre::eyre!("resolve the socket path: {e}"))?;
    // Nobody holds the lock, so a socket file here is a crashed daemon's.
    if let Err(e) = shuvarie_ipc::front_door::remove_stale(&socket) {
        return Err(color_eyre::eyre::eyre!("{e}"));
    }
    spawn_detached(None, false)?;
    wait_until_serving().await?;
    shuvarie_server::Client::connect()
        .await
        .map_err(|e| color_eyre::eyre::eyre!(e))
}

fn lock_holder() -> Option<shuvarie_ipc::LockInfo> {
    let lock = shuvarie_ipc::paths::lock_path().ok()?;
    shuvarie_ipc::ServerLock::holder(&lock).ok().flatten()
}

#[derive(clap::Args)]
pub struct ChannelsArgs {
    /// Every workspace, not just this directory's
    #[arg(long)]
    pub all: bool,
}

/// `shuvarie channels`: the durable catalogue, newest first.
pub async fn channels(
    args: ChannelsArgs,
    _config_path: Option<&PathBuf>,
) -> color_eyre::Result<()> {
    let mut client = ensure_running().await?;
    let workspace = if args.all {
        None
    } else {
        Some(std::env::current_dir()?)
    };
    let (workspaces, mut channels) = client
        .catalogue(workspace.as_deref(), args.all)
        .await
        .map_err(eyre)?;

    if channels.is_empty() {
        println!("No channels here yet. Start one with `shuvarie`.");
        return Ok(());
    }
    // The listed count, not the catalogue's total: with a workspace scope the two
    // differ, and reporting the total under a scoped listing reads as a bug.
    let listed = channels.len();
    // Newest first, the same order every picker uses.
    channels.sort_by_key(|channel| std::cmp::Reverse(channel.updated_at_ms));
    for channel in channels {
        let marker = if channel.hosted { " ●" } else { "  " };
        let project = channel
            .workspace
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        println!(
            "{marker} {}  {}  [{} · {} msg · {}]",
            channel.name, channel.title, project, channel.message_count, channel.id
        );
    }
    println!(
        "\n{listed} channel(s) in {} workspace(s)",
        if args.all { workspaces.len() } else { 1 }
    );
    Ok(())
}

/// Resolves a channel by UUID or by its readable name, for a command that takes
/// `[ID|NAME]`.
///
pub fn resolve<'a>(
    channels: &'a [shuvarie_ipc::ChannelEntry],
    query: &str,
) -> Option<&'a shuvarie_ipc::ChannelEntry> {
    channels
        .iter()
        .find(|channel| channel.name == query)
        .or_else(|| {
            query
                .parse::<uuid::Uuid>()
                .ok()
                .and_then(|id| channels.iter().find(|channel| channel.id == id))
        })
}

/// Whether `path` looks like the daemon log, for a caller that wants to tail it.
#[allow(dead_code)]
pub fn is_log(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()) == Some(shuvarie_ipc::LOG_FILE)
}

/// `shuvarie open [ID|NAME]`: attach the TUI to an existing channel.
///
/// The lookup is `resolve`, above; this type exists so the subcommand reads as a
/// subcommand and `--channel` reads as a flag. Both end up in the same field.
#[derive(clap::Args)]
pub struct OpenArgs {
    /// The channel to open: its id, or its readable name. Omitted = the most recent
    /// channel in this directory
    pub channel: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, id: u128) -> shuvarie_ipc::ChannelEntry {
        shuvarie_ipc::ChannelEntry {
            id: uuid::Uuid::from_u128(id),
            name: name.to_string(),
            title: format!("title of {name}"),
            workspace: PathBuf::from("/w"),
            parent_id: None,
            kind: "root".to_string(),
            approval: "ask".to_string(),
            updated_at_ms: 0,
            message_count: 0,
            hosted: false,
        }
    }

    /// A command that takes `[ID|NAME]` must accept both, which is what makes the
    /// readable handle more than decoration.
    #[test]
    fn a_channel_resolves_by_name_or_by_id() {
        let channels = vec![entry("brisk-falcon", 1), entry("quiet-otter", 2)];
        assert_eq!(
            resolve(&channels, "quiet-otter").map(|c| c.id),
            Some(uuid::Uuid::from_u128(2))
        );
        assert_eq!(
            resolve(&channels, &uuid::Uuid::from_u128(1).to_string()).map(|c| c.name.clone()),
            Some("brisk-falcon".to_string())
        );
        assert!(resolve(&channels, "no-such-channel").is_none());
        // A name that is not in the list must not fall back to a partial match.
        assert!(resolve(&channels, "brisk").is_none());
    }

    /// The log lives in the data dir, not the runtime dir, so it survives a logout.
    #[test]
    fn the_log_is_recognised_by_name() {
        assert!(is_log(Path::new("/tmp/x/server.log")));
        assert!(!is_log(Path::new("/tmp/x/server.sock")));
    }
}
