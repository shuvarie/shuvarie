use clap::{
    Parser, Subcommand,
    builder::{
        Styles,
        styling::{AnsiColor, Style},
    },
};
use shuvarie_core::{Category, PermissionAnswer, TrustGrants};
use std::path::PathBuf;
use uuid::Uuid;

mod mcp;
mod migrate;
mod provider;
pub(crate) mod server;

pub use self::mcp::run as run_mcp;
pub use self::mcp::*;
pub use self::migrate::MigrateArgs;
pub use self::migrate::run as run_migrate;
pub use self::provider::ProviderArgs;
pub use self::provider::run as run_provider;
pub use self::server::OpenArgs;
pub use self::server::{ChannelsArgs, ServerArgs};
pub use self::server::{channels as run_channels, run as run_server};
pub(crate) use self::server::{ensure_running, resolve as resolve_channel};

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::BrightGreen.on_default().bold())
    .usage(Style::new().bold())
    .literal(AnsiColor::Cyan.on_default())
    .placeholder(AnsiColor::White.on_default());

#[derive(Parser)]
#[command(about, version, styles = STYLES)]
pub struct Cli {
    /// Resume the most recent channel in this workspace
    #[arg(short, long)]
    pub current: bool,
    /// Resume a channel, by id or by its readable name
    ///
    /// `--session` still works: it was the flag's name before channels had names of
    /// their own.
    #[arg(
        short = 's',
        long = "channel",
        visible_alias = "session",
        conflicts_with = "current",
        value_name = "ID|NAME"
    )]
    pub channel: Option<String>,
    /// Use a certain config file
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// Run in a certain directory
    #[arg(value_name = "WORK_DIR")]
    pub dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<CliSubcommand>,
}

#[derive(Subcommand)]
pub enum CliSubcommand {
    /// Import session
    Import {
        /// Path to session file
        #[arg(value_name = "FILE")]
        file: PathBuf,
    },
    /// Export session
    Export {
        /// Path to session file
        #[arg(value_name = "DEST")]
        dest: String,
    },
    /// Update to the latest release
    Update,
    /// Run a prompt without launching the TUI
    Run(RunArgs),
    /// Manage the MCP servers a config file declares
    Mcp(McpArgs),
    /// Register the LLM providers this environment holds API keys for
    Provider(ProviderArgs),
    /// Fold this install's per-workspace databases into the global store
    Migrate(MigrateArgs),
    /// Run and control the daemon that hosts channels
    Server(ServerArgs),
    /// List the durable channels, newest first
    Channels(ChannelsArgs),
    /// Open a channel in the TUI, by id or by its readable name
    Open(OpenArgs),
}

/// Arguments for the headless `run` subcommand.
#[derive(clap::Args)]
pub struct RunArgs {
    /// The prompt to run
    #[arg(value_name = "PROMPT", required = true, num_args = 1..)]
    pub prompt: Vec<String>,
    /// How permission asks are handled
    #[arg(
        long,
        value_enum,
        default_value_t = PermissionHandle::AllowAsk,
        value_name = "MODE"
    )]
    pub permission_handle: PermissionHandle,
    /// Use an in-memory DB for the session, making it transient
    #[arg(short = 't', long)]
    pub transient: bool,
    /// Workspace-trust grants for this run
    #[arg(long, value_name = "SPEC")]
    pub trust: Option<TrustSpec>,
}

/// How `run` answers a tool's `ask` permission gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum PermissionHandle {
    /// Deny the ask, cutting the turn.
    DenyAsk,
    /// Allow the single call.
    AllowAsk,
    /// Allow the call and remember its scope for the rest of the run.
    AllowAll,
}

impl PermissionHandle {
    /// The answer to send for a permission ask. `allow_dir` reports whether
    /// the ask is a path ask that can additionally be widened to its folder.
    pub fn decision(self, allow_dir: bool) -> PermissionAnswer {
        match self {
            Self::DenyAsk => PermissionAnswer::Deny,
            Self::AllowAsk => PermissionAnswer::Allow,
            Self::AllowAll if allow_dir => PermissionAnswer::AllowDirSession,
            Self::AllowAll => PermissionAnswer::AllowSession,
        }
    }
}

/// The workspace-trust grants a headless `run` starts under, from `--trust`.
/// A CLI-declared decision applies to this invocation only: nothing is
/// recorded in `trusts.kdl`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustSpec {
    /// Trust everything (`--trust all`).
    All,
    /// Trust nothing (`--trust none`).
    None,
    /// Trust exactly the named categories (`--trust contexts,skills`).
    Categories(Vec<Category>),
}

impl TrustSpec {
    pub fn grants(&self) -> TrustGrants {
        match self {
            Self::All => TrustGrants::all(),
            Self::None => TrustGrants::none(),
            Self::Categories(categories) => {
                TrustGrants::from_categories(categories.iter().copied())
            }
        }
    }
}

impl std::str::FromStr for TrustSpec {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "all" => return Ok(Self::All),
            "none" => return Ok(Self::None),
            "" => return Err("empty trust spec".to_string()),
            _ => {}
        }
        let mut categories = Vec::new();
        for part in value.split(',') {
            let part = part.trim();
            match Category::parse(part) {
                Some(category) => categories.push(category),
                None => {
                    return Err(format!(
                        "unknown trust category '{part}' (expected contexts, skills, or configs)"
                    ));
                }
            }
        }
        Ok(Self::Categories(categories))
    }
}

/// The lines of the resume hint, shared by the TUI/import (stdout) and the
/// headless `run` (stderr, so its stdout stays pipeable).
pub fn resume_hint_lines(session_id: Uuid) -> [String; 4] {
    [
        String::new(),
        "This session can be reopened with:".to_string(),
        String::new(),
        format!("  shuvarie -s {session_id}"),
    ]
}

pub fn show_resume_hint(session_id: Uuid) {
    for line in resume_hint_lines(session_id) {
        println!("{line}");
    }
}

pub async fn import_channel(
    path: &std::path::Path,
    config_path: Option<&PathBuf>,
) -> color_eyre::Result<()> {
    // The daemon reads the file and writes the store: it is the only process that opens
    // `data.db`, which is the whole point of the split. The path means the same thing on
    // both sides because both run on one machine.
    let _ = config_path;
    let mut client = server::ensure_running().await?;
    client
        .request(shuvarie_ipc::Control::ImportSession {
            path: path.to_path_buf(),
        })
        .await
        .map_err(|message| color_eyre::eyre::eyre!(message))?;
    match client
        .read()
        .await
        .map_err(|message| color_eyre::eyre::eyre!(message))?
    {
        shuvarie_ipc::Control::Created { channel } => {
            println!("Imported channel \"{}\"", channel.title);
            show_resume_hint(channel.id);
        }
        shuvarie_ipc::Control::Notice { message } => println!("{message}"),
        shuvarie_ipc::Control::Error { message } => {
            return Err(color_eyre::eyre::eyre!(message));
        }
        other => {
            return Err(color_eyre::eyre::eyre!(
                "unexpected reply to import: {}",
                other.kind()
            ));
        }
    }
    Ok(())
}

pub async fn export_channel(
    dest: &str,
    channel: Option<String>,
    config_path: Option<&PathBuf>,
) -> color_eyre::Result<()> {
    let _ = config_path;
    let mut client = server::ensure_running().await?;
    // The channel is resolved by the daemon: a handle is only meaningful against the
    // catalogue, and a client that looked it up from a store of its own would be a
    // second answer to the same question.
    let channel = match channel.as_deref() {
        Some(query) => Some(resolve_against_catalogue(&mut client, query).await?),
        None => None,
    };
    let explicit = (!dest.is_empty()).then(|| PathBuf::from(dest));
    client
        .request(shuvarie_ipc::Control::ExportChannel {
            channel,
            dest: explicit,
        })
        .await
        .map_err(|message| color_eyre::eyre::eyre!(message))?;
    match client
        .read()
        .await
        .map_err(|message| color_eyre::eyre::eyre!(message))?
    {
        shuvarie_ipc::Control::Exported { path, .. } => {
            println!("Exported to {}", path.display());
            Ok(())
        }
        shuvarie_ipc::Control::Error { message } => Err(color_eyre::eyre::eyre!(message)),
        other => Err(color_eyre::eyre::eyre!(
            "unexpected reply to export: {}",
            other.kind()
        )),
    }
}

/// Resolves a channel named on the command line against the daemon's catalogue.
///
/// The catalogue is the one place a handle means something, and it reaches every
/// workspace, so `export brisk-falcon` works from anywhere.
async fn resolve_against_catalogue(
    client: &mut shuvarie_server::Client,
    query: &str,
) -> color_eyre::Result<Uuid> {
    if let Ok(id) = query.parse::<Uuid>() {
        return Ok(id);
    }
    client
        .request(shuvarie_ipc::Control::Catalogue {
            workspace: None,
            all: true,
        })
        .await
        .map_err(|message| color_eyre::eyre::eyre!(message))?;
    let channels = match client
        .read()
        .await
        .map_err(|message| color_eyre::eyre::eyre!(message))?
    {
        shuvarie_ipc::Control::CatalogueReply { channels, .. } => channels,
        shuvarie_ipc::Control::Error { message } => {
            return Err(color_eyre::eyre::eyre!(message));
        }
        other => {
            return Err(color_eyre::eyre::eyre!(
                "unexpected reply to catalogue: {}",
                other.kind()
            ));
        }
    };
    server::resolve(&channels, query)
        .map(|channel| channel.id)
        .ok_or_else(|| {
            color_eyre::eyre::eyre!(
                "no channel `{query}`; `shuvarie channels --all` lists every channel"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn run_args(args: &[&str]) -> RunArgs {
        let cli = Cli::try_parse_from(args).unwrap();
        match cli.command {
            Some(CliSubcommand::Run(run)) => run,
            _ => panic!("expected the run subcommand"),
        }
    }

    #[test]
    fn run_joins_the_prompt_words() {
        let run = run_args(&["shuvarie", "run", "fix", "the", "failing", "test"]);
        assert_eq!(run.prompt, ["fix", "the", "failing", "test"]);
        assert_eq!(run.permission_handle, PermissionHandle::AllowAsk);
        assert!(!run.transient);
        assert!(run.trust.is_none());
    }

    #[test]
    fn run_parses_its_flags() {
        let run = run_args(&[
            "shuvarie",
            "run",
            "-t",
            "--permission-handle",
            "deny-ask",
            "--trust",
            "contexts,skills",
            "hi",
        ]);
        assert!(run.transient);
        assert_eq!(run.permission_handle, PermissionHandle::DenyAsk);
        assert_eq!(
            run.trust,
            Some(TrustSpec::Categories(vec![
                Category::Contexts,
                Category::Skills
            ]))
        );
    }

    #[test]
    fn allow_all_is_kebab_case() {
        let run = run_args(&["shuvarie", "run", "--permission-handle", "allow-all", "x"]);
        assert_eq!(run.permission_handle, PermissionHandle::AllowAll);
    }

    #[test]
    fn run_requires_a_prompt() {
        assert!(Cli::try_parse_from(["shuvarie", "run"]).is_err());
    }

    #[test]
    fn trust_spec_parses_all_none_and_categories() {
        assert_eq!("all".parse::<TrustSpec>().unwrap(), TrustSpec::All);
        assert_eq!("none".parse::<TrustSpec>().unwrap(), TrustSpec::None);
        assert_eq!(
            "contexts, configs".parse::<TrustSpec>().unwrap(),
            TrustSpec::Categories(vec![Category::Contexts, Category::Configs])
        );
        assert!("bogus".parse::<TrustSpec>().is_err());
        assert!("".parse::<TrustSpec>().is_err());
    }

    #[test]
    fn trust_spec_grants_match_the_categories() {
        assert_eq!(TrustSpec::All.grants(), TrustGrants::all());
        assert_eq!(TrustSpec::None.grants(), TrustGrants::none());
        let partial = TrustSpec::Categories(vec![Category::Contexts]).grants();
        assert!(partial.allows(Category::Contexts));
        assert!(!partial.allows(Category::Skills));
    }

    #[test]
    fn resume_hint_lines_carry_the_session_id() {
        let lines = resume_hint_lines(Uuid::nil());
        assert_eq!(lines[1], "This session can be reopened with:");
        assert_eq!(
            lines[3],
            "  shuvarie -s 00000000-0000-0000-0000-000000000000"
        );
    }
}
