//! `shuvarie migrate`: fold an install's per-workspace databases into the one
//! global store.
//!
//! Before the store was global, each workspace kept its own
//! `<root>/.shuvarie/data.db`, and every one of them started its message ids at
//! one. Folding them together therefore has to remap ids — which is exactly what
//! importing a [`shuvarie_db::ChannelFile`] already does, so this command is a
//! loop over "read a channel out of the old store, import it into the new one".
//!
//! Three rules make it safe to run more than once:
//!
//! - **A source is never mutated.** Opening a legacy database runs the embedded
//!   migrations, which would upgrade it in place, so the file is copied to a
//!   temporary path first and the copy is read.
//! - **Imports are idempotent.** [`shuvarie_db::Store::import_channel_if_absent`]
//!   skips a channel whose id is already stored, so a second run reports rather
//!   than duplicates.
//! - **Removal is opt-in.** `--prune` renames (`data.db` →
//!   `data.db.migrated-<ts>`); nothing is ever deleted.

use std::path::{Path, PathBuf};

use shuvarie_core::{Config, TrustFile};

/// `shuvarie migrate [--dry-run] [--source <DIR|DB>]… [--prune]`.
#[derive(clap::Args)]
pub struct MigrateArgs {
    /// Report what would be imported without writing anything
    #[arg(long)]
    pub dry_run: bool,
    /// A workspace directory (or database file) to fold in; repeatable. Defaults
    /// to every root this install has recorded plus the current directory
    #[arg(long, value_name = "DIR|DB")]
    pub source: Vec<PathBuf>,
    /// Rename each fully imported legacy database aside (never deletes it)
    #[arg(long)]
    pub prune: bool,
}

/// Runs `migrate`. `config_path` is the top-level `--config` file, which decides
/// where the global store lives (`db { path }`).
pub async fn run(args: MigrateArgs, config_path: Option<&PathBuf>) -> color_eyre::Result<()> {
    // `migrate` is the one command that opens the store itself, so it is the one
    // command that has to refuse while a daemon holds the file. Two processes writing
    // one database is the arrangement this whole split exists to end.
    refuse_if_running().await?;

    let config = match config_path {
        Some(path) => Config::load_explicit(path)?,
        None => Config::load()?,
    };
    if let Some(warning) = config.db.deprecation_warning() {
        eprintln!("warning: {warning}");
    }

    let sources = discover(&args.source)?;
    if sources.is_empty() {
        println!("No legacy databases found; nothing to migrate.");
        return Ok(());
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    // One destination, opened per source so each import lands in that source's
    // workspace rather than in whichever directory `migrate` was run from.
    let mut total = Totals::default();

    for source in &sources {
        let plan = plan_source(source).await?;
        total.sources += 1;
        total.channels += plan.channels;
        total.messages += plan.messages;
        total.tool_calls += plan.tool_calls;
        total.attachments += plan.attachments;

        println!(
            "{}: {} channel(s), {} message(s), {} tool call(s), {} attachment(s), {} B",
            source.root.display(),
            plan.channels,
            plan.messages,
            plan.tool_calls,
            plan.attachments,
            plan.bytes
        );

        if args.dry_run {
            continue;
        }

        let mut destination = shuvarie_db::Store::for_workspace(&source.root, &config.db).await?;
        let (imported, skipped) = source.import_into(&mut destination).await?;
        total.imported += imported;
        total.skipped += skipped;
        println!("  imported {imported}, already present {skipped}");

        if args.prune && imported + skipped == plan.channels {
            let retired = source.retire()?;
            println!("  retired {}", retired.display());
        }
    }

    if args.dry_run {
        println!(
            "\nDry run: {} source(s), {} channel(s), {} message(s), {} tool call(s), \
             {} attachment(s) would be imported into {}.",
            total.sources,
            total.channels,
            total.messages,
            total.tool_calls,
            total.attachments,
            shuvarie_db::Store::for_workspace(&cwd, &config.db)
                .await
                .ok()
                .and_then(|_| shuvarie_core::data_dir().ok())
                .map(|dir| dir.display().to_string())
                .unwrap_or_else(|| "the global store".to_string()),
        );
        return Ok(());
    }

    println!(
        "\nMigrated {} channel(s) from {} source(s); {} already present.",
        total.imported, total.sources, total.skipped
    );
    if total.skipped > 0 {
        println!("Re-running `migrate` is harmless: present channels are skipped.");
    }
    Ok(())
}

/// Refuses to migrate under a live daemon.
///
/// Checks the lock as well as the control plane: a daemon that is starting has bound
/// nothing yet, and migrating underneath it would corrupt the file it is about to open.
async fn refuse_if_running() -> color_eyre::Result<()> {
    let running = shuvarie_server::Client::connect().await.is_ok();
    if !running {
        let lock = shuvarie_ipc::paths::lock_path()
            .ok()
            .and_then(|path| shuvarie_ipc::ServerLock::holder(&path).ok().flatten());
        if let Some(holder) = lock {
            return Err(color_eyre::eyre::eyre!(
                "a server (pid {}) has the store open; run `shuvarie server stop` before \
                 migrating",
                holder.pid
            ));
        }
        return Ok(());
    }
    Err(color_eyre::eyre::eyre!(
        "a server has the store open; run `shuvarie server stop` before migrating. \
         `shuvarie migrate` wants exclusive access to `data.db`, which is exactly what \
         the daemon also wants."
    ))
}

#[derive(Default)]
struct Totals {
    sources: usize,
    channels: usize,
    messages: usize,
    tool_calls: usize,
    attachments: usize,
    imported: usize,
    skipped: usize,
}

/// What one legacy database holds, counted without writing anything.
#[derive(Default)]
struct Plan {
    channels: usize,
    messages: usize,
    tool_calls: usize,
    attachments: usize,
    bytes: u64,
}

/// A legacy database to fold in, and the workspace root it belongs to.
struct Source {
    root: PathBuf,
    db: PathBuf,
}

impl Source {
    /// Reads every channel out of the legacy database and imports it.
    ///
    /// The legacy file is opened through a temporary copy: opening it in place
    /// would apply the embedded migrations to the user's original.
    async fn import_into(
        &self,
        destination: &mut shuvarie_db::Store,
    ) -> color_eyre::Result<(usize, usize)> {
        let mut legacy = self.open_copy().await?;
        let mut imported = 0;
        let mut skipped = 0;
        for summary in legacy.list_channels().await? {
            let stored = legacy.load_channel(summary.id).await?;
            let mut file = shuvarie_db::ChannelFile::from_stored(&stored);
            legacy.hydrate_attachment_blobs(&mut file).await?;
            match destination.import_channel_if_absent(&file).await? {
                Some(_) => imported += 1,
                None => skipped += 1,
            }
        }
        Ok((imported, skipped))
    }

    /// The legacy database, opened from a copy under the system temp dir.
    ///
    /// The write-ahead log and its multiprocess coordination map travel with the
    /// file: a connection that closed without checkpointing leaves rows in
    /// `-wal`, so copying `data.db` alone would read an older state than the user
    /// last saw.
    async fn open_copy(&self) -> color_eyre::Result<shuvarie_db::Store> {
        let scratch = tempfile::tempdir()?;
        let copy = scratch.path().join("legacy.db");
        copy_with_companions(&self.db, &copy)?;
        // The store keeps the file open; the temp dir is removed when the process
        // exits, so the copy outlives this call without a guard.
        std::mem::forget(scratch);
        Ok(shuvarie_db::Store::open(&copy).await?)
    }

    /// Renames the legacy database out of the way, so a later run cannot fold it
    /// in again. Nothing is deleted, and its companions move with it.
    fn retire(&self) -> color_eyre::Result<PathBuf> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or(0);
        let retired = self.db.with_extension(format!("db.migrated-{stamp}"));
        for suffix in DB_COMPANIONS {
            let from = companion(&self.db, suffix);
            if from.exists() {
                std::fs::rename(&from, companion(&retired, suffix))
                    .map_err(|e| color_eyre::eyre::eyre!("rename {}: {e}", from.display()))?;
            }
        }
        Ok(retired)
    }
}

/// The suffixes a database file is accompanied by: the write-ahead log and
/// Turso's multiprocess-WAL coordination map.
const DB_COMPANIONS: [&str; 3] = ["", "-wal", "-tshm"];

fn companion(path: &Path, suffix: &str) -> PathBuf {
    if suffix.is_empty() {
        return path.to_path_buf();
    }
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Copies `from` and whichever of its companions exist to `to`.
fn copy_with_companions(from: &Path, to: &Path) -> color_eyre::Result<()> {
    for suffix in DB_COMPANIONS {
        let source = companion(from, suffix);
        if !source.exists() {
            continue;
        }
        let target = companion(to, suffix);
        std::fs::copy(&source, &target)
            .map_err(|e| color_eyre::eyre::eyre!("copy {}: {e}", source.display()))?;
    }
    Ok(())
}

/// Counts a legacy database's contents without importing anything.
async fn plan_source(source: &Source) -> color_eyre::Result<Plan> {
    let mut legacy = source.open_copy().await?;
    let mut plan = Plan {
        bytes: std::fs::metadata(&source.db)
            .map(|meta| meta.len())
            .unwrap_or(0),
        ..Plan::default()
    };
    for summary in legacy.list_channels().await? {
        let stored = legacy.load_channel(summary.id).await?;
        plan.channels += 1;
        plan.messages += stored.messages.len();
        plan.tool_calls += stored.tool_calls.len();
        plan.attachments += stored
            .messages
            .iter()
            .map(|message| message.attachments.len())
            .sum::<usize>();
    }
    Ok(plan)
}

/// The legacy databases to fold in: the explicit `--source`s, else every root
/// this install has recorded plus the current directory.
fn discover(explicit: &[PathBuf]) -> color_eyre::Result<Vec<Source>> {
    let mut sources = Vec::new();
    if !explicit.is_empty() {
        for path in explicit {
            if let Some(source) = source_for(path) {
                sources.push(source);
            } else {
                eprintln!("warning: no legacy database at {}", path.display());
            }
        }
        return Ok(sources);
    }

    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(file) = TrustFile::load() {
        for record in &file.workspaces {
            roots.push(PathBuf::from(&record.path));
        }
    }
    // A claim recorded before the global store is a root the user has worked in.
    if let Ok(data_dir) = shuvarie_core::data_dir()
        && let Ok(claims) = shuvarie_db::legacy::read(&data_dir)
    {
        for claim in claims {
            roots.push(PathBuf::from(claim.dir));
        }
    }
    roots.push(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    roots.sort();
    roots.dedup();
    for root in roots {
        if let Some(source) = source_for(&root) {
            sources.push(source);
        }
    }
    Ok(sources)
}

/// The legacy database a `--source` names, if it exists: a database file is used
/// as-is, a directory contributes `<dir>/.shuvarie/data.db`.
fn source_for(path: &Path) -> Option<Source> {
    if path.is_file() {
        let root = path
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| path.to_path_buf());
        return Some(Source {
            root,
            db: path.to_path_buf(),
        });
    }
    let db = shuvarie_db::Store::legacy_path_at(path);
    db.is_file().then(|| Source {
        root: path.to_path_buf(),
        db,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A legacy install: `<root>/.shuvarie/data.db` holding `channels` channels.
    async fn legacy_install(channels: usize) -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let db = shuvarie_db::Store::legacy_path_at(root.path());
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let mut store = shuvarie_db::Store::open(&db).await.unwrap();
        for n in 0..channels {
            let id = store
                .create_channel(&format!("legacy {n}"), None, None, None)
                .await
                .unwrap();
            let message = store
                .append_message(id, None, shuvarie_core::Role::User, "hello")
                .await
                .unwrap();
            store.set_active_leaf(id, Some(message.id)).await.unwrap();
        }
        (root, db)
    }

    #[tokio::test]
    async fn discovery_finds_the_workspace_database() {
        let (root, _db) = legacy_install(1).await;
        let source = source_for(root.path()).expect("a legacy database");
        assert_eq!(source.root, root.path());
        assert!(source.db.ends_with("data.db"));

        // A directory with no legacy database is not a source.
        let empty = tempfile::tempdir().unwrap();
        assert!(source_for(empty.path()).is_none());
    }

    #[tokio::test]
    async fn planning_counts_without_writing() {
        let (root, _db) = legacy_install(2).await;
        let source = source_for(root.path()).unwrap();
        let plan = plan_source(&source).await.unwrap();
        assert_eq!(plan.channels, 2);
        assert_eq!(plan.messages, 2);
        assert!(plan.bytes > 0);
    }

    /// The whole point: the channels land in the destination workspace, with
    /// ids remapped, and a second run duplicates nothing.
    #[tokio::test]
    async fn importing_is_idempotent() {
        let (root, _db) = legacy_install(2).await;
        let source = source_for(root.path()).unwrap();
        let data = tempfile::tempdir().unwrap();
        let mut destination = shuvarie_db::Store::open_scoped_in(
            data.path(),
            root.path(),
            &shuvarie_core::DbConfig::default(),
        )
        .await
        .unwrap();

        assert_eq!(source.import_into(&mut destination).await.unwrap(), (2, 0));
        assert_eq!(destination.list_channels().await.unwrap().len(), 2);

        // A second pass reports "already present" instead of duplicating.
        assert_eq!(source.import_into(&mut destination).await.unwrap(), (0, 2));
        assert_eq!(destination.list_channels().await.unwrap().len(), 2);

        // The messages came with it, so the conversation is readable.
        let first = destination.list_channels().await.unwrap()[0].id;
        let loaded = destination.load_channel(first).await.unwrap();
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.messages[0].content, "hello");
    }

    /// Reading a source never touches it, and retiring renames rather than
    /// deletes.
    #[tokio::test]
    async fn a_source_is_read_from_a_copy_and_retired_by_rename() {
        let (root, db) = legacy_install(1).await;
        let before = std::fs::read(&db).unwrap();
        let source = source_for(root.path()).unwrap();

        let _ = plan_source(&source).await.unwrap();
        let mut store = source.open_copy().await.unwrap();
        let id = store.list_channels().await.unwrap()[0].id;
        let _ = store.load_channel(id).await.unwrap();
        assert_eq!(
            std::fs::read(&db).unwrap(),
            before,
            "the legacy file must not be upgraded in place"
        );

        let retired = source.retire().unwrap();
        assert!(retired.exists());
        assert!(!db.exists());
    }
}
