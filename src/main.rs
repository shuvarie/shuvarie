use clap::Parser;

mod cli;
mod run;
mod spawn;
mod trust;
mod tui;
mod update;

use crate::cli::show_resume_hint;
use crate::spawn::CoreSpawner;

#[cfg(any(target_env = "musl", feature = "mimalloc"))]
#[global_allocator]
static GLOBAL: mimalloc_safe::MiMalloc = mimalloc_safe::MiMalloc;

#[tokio::main]
async fn main() -> color_eyre::Result<()> {
    let mut args = cli::Cli::parse();

    if let Some(dir) = args.dir.as_deref() {
        std::env::set_current_dir(dir).map_err(|e| {
            color_eyre::eyre::eyre!("failed to set working directory to {}: {e}", dir.display())
        })?;
    }

    // The file-handling subcommands act on their own; `run` takes its args out
    // and falls through to the shared setup below, since it needs the resolved
    // config, trust, and a store exactly like the TUI does.
    // `open` reaches the whole catalogue; `--channel` stays scoped to this directory.
    // Declared before the subcommand match because that match is what sets it.
    let mut open_anywhere = false;
    let run_args = match args.command.take() {
        Some(cli::CliSubcommand::Run(run)) => Some(run),
        Some(cli::CliSubcommand::Import { file }) => {
            return cli::import_channel(&file, args.config.as_ref()).await;
        }
        Some(cli::CliSubcommand::Export { dest }) => {
            return cli::export_channel(&dest, args.channel.clone(), args.config.as_ref()).await;
        }
        Some(cli::CliSubcommand::Update) => return update::run().await,
        Some(cli::CliSubcommand::Mcp(mcp)) => {
            return cli::run_mcp(mcp, args.config.as_ref());
        }
        Some(cli::CliSubcommand::Provider(provider)) => {
            return cli::run_provider(provider, args.config.as_ref());
        }
        Some(cli::CliSubcommand::Migrate(migrate)) => {
            return cli::run_migrate(migrate, args.config.as_ref()).await;
        }
        Some(cli::CliSubcommand::Server(server)) => {
            return cli::run_server(server, args.config.as_ref()).await;
        }
        Some(cli::CliSubcommand::Channels(channels)) => {
            return cli::run_channels(channels, args.config.as_ref()).await;
        }
        Some(cli::CliSubcommand::Open(open)) => {
            // The same request as `--channel`, spelled as a subcommand: both name the
            // channel to attach. The difference is the scope — see `open_anywhere`.
            args.channel = open.channel;
            open_anywhere = true;
            None
        }
        None => None,
    };

    // An in-memory DB has no sessions to resume, so combining the two is a
    // usage error rather than a silent no-op.
    if let Some(run) = &run_args
        && run.transient
        && (args.channel.is_some() || args.current)
    {
        return Err(color_eyre::eyre::eyre!(
            "--transient uses an in-memory DB, which has no session to resume; \
             drop --transient or the -s/-c/--current flag"
        ));
    }

    // Headless runs never prompt for trust: their grants come from `--trust`,
    // else from this workspace's recorded decision (or none).
    let resolved = match &run_args {
        Some(run) => {
            let grants = match &run.trust {
                Some(spec) => spec.grants(),
                None => trust::default_run_grants()?,
            };
            Some(trust::resolve_with_grants(args.config.as_ref(), grants)?)
        }
        None => trust::resolve(args.config.as_ref()).await?,
    };
    let Some(trust::Resolved {
        config,
        grants,
        theme_set,
    }) = resolved
    else {
        return Ok(());
    };

    // An upgrade note, printed before the terminal is taken over so it survives
    // on the scrollback.
    if let Some(warning) = config.db.deprecation_warning() {
        eprintln!("warning: {warning}");
    }

    // The process-wide inputs are settled, so the core is spawned through the
    // same path a later tab takes: the store choice (`db { global-store }`), the
    // permission rules, and the config chain are resolved against a workspace
    // root, never against the process. Resolving trust first means a store is
    // still never created for a run that quits at the prompt.
    let transient = run_args.as_ref().is_some_and(|run| run.transient);
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let spawner = CoreSpawner::new(args.config.clone(), grants.clone(), transient);
    // `--channel` takes an id or a readable handle, so the resolution happens in the
    // spawner: it is the only place that can ask the daemon's catalogue.
    //
    // `open` and `--channel` differ in one way that matters: `--channel` names a
    // channel of *this* workspace (it reads as a flag on "run here"), while `open`
    // reaches the whole catalogue, because opening a project's channel from somewhere
    // else is the reason the subcommand exists.
    let core = match (open_anywhere, args.channel.as_deref()) {
        (true, Some(named)) => spawner.open_named(named).await,
        (_, Some(named)) => spawner.spawn_named(&workspace_root, named).await,
        (false, None) => {
            let startup = if args.current {
                shuvarie_core::StartupChannel::MostRecent
            } else {
                shuvarie_core::StartupChannel::None
            };
            spawner.spawn(&workspace_root, startup).await
        }
        // `open` with no argument is "the most recent here", the same as running
        // `shuvarie` in this directory.
        (true, None) => {
            spawner
                .spawn(&workspace_root, shuvarie_core::StartupChannel::MostRecent)
                .await
        }
    }
    .map_err(|e| color_eyre::eyre::eyre!(e))?;

    if let Some(run) = run_args {
        return run::run_cli(run, core).await;
    }

    let res = tui::run_tui(config, theme_set, spawner, core).await;
    let res = res?;

    if let Some(res_enum) = res {
        match res_enum {
            tui::TuiResponse::SessionSaved { session_id } => {
                show_resume_hint(session_id);
            }
        }
    }

    Ok(())
}
