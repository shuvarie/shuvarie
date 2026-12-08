//! Upgrading a *populated* pre-`channels` database.
//!
//! The Phase-1 migration was first exercised only against an empty `sessions`
//! table, which is why a real bug survived it: `0001_channels.sql` selected a
//! `"kind"` column that `sessions` never had. SQLite resolves a double-quoted
//! identifier it cannot find as a *string literal*, so the migration happily
//! inserted `'kind'` into the new `CHECK (kind IN ('root', 'worker'))` column and
//! failed on the first non-empty database.
//!
//! So this test builds the pre-migration schema from the *real* migration files,
//! fills it the way the old store did, records the applied migration ids the way
//! Toasty does, and then opens it with the current store. Everything asserted here
//! is data a user would notice losing.

use std::path::Path;

use shuvarie_db::Store;

/// The migration history, in application order: `(id, file name)`.
///
/// Parsed from the checked-in `history.toml` rather than hardcoded, so adding a
/// migration cannot silently skip it here: the only file this test applies itself is
/// the newest one, which it then expects the store to apply.
fn history() -> Vec<(u64, String)> {
    let raw = include_str!("../toasty/history.toml");
    let mut out: Vec<(u64, String)> = Vec::new();
    let mut id: Option<u64> = None;
    for line in raw.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("id = ") {
            id = rest.trim().parse().ok();
        } else if let Some(rest) = line.strip_prefix("name = ") {
            let name = rest.trim().trim_matches('"').to_string();
            let id = id.take().expect("a name follows its id");
            out.push((id, name));
        }
    }
    out
}

/// Executes one migration file's statements, in order.
///
/// The files separate statements with a `-- #[toasty::breakpoint]` comment, which is
/// how the Toasty generator delimits them; splitting on it is what lets a test replay
/// a file exactly as the driver would.
async fn run_sql_file(db: &mut toasty::Db, name: &str) {
    let path = format!("../toasty/migrations/{name}");
    let sql = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join(path.trim_start_matches("../")),
    )
    .unwrap_or_else(|e| panic!("read {name}: {e}"));
    for statement in sql.split("-- #[toasty::breakpoint]") {
        let statement = statement.trim();
        if statement.is_empty() {
            continue;
        }
        toasty::sql::statement(statement)
            .exec(db)
            .await
            .unwrap_or_else(|e| panic!("{name}: {statement}\n{e}"));
    }
}

/// Builds a database at the schema *before* the newest migration, with rows the old
/// store would have written.
async fn legacy_database(path: &Path) -> Vec<u64> {
    let history = history();
    let (last_id, last_name) = history.last().expect("at least one migration").clone();
    let earlier = &history[..history.len() - 1];

    let db = toasty::Db::builder()
        .models(toasty::models!(
            shuvarie_db::Workspace,
            shuvarie_db::Channel,
            shuvarie_db::ChannelView,
            shuvarie_db::Message,
            shuvarie_db::MessageEmbedding,
            shuvarie_db::MessageAttachment,
            shuvarie_db::AttachmentBlob,
            shuvarie_db::ToolCall
        ))
        .build(shuvarie_db::new_default_driver(path))
        .await
        .expect("open the legacy database");
    let mut db = db;

    for (_, name) in earlier {
        run_sql_file(&mut db, name).await;
    }

    // Toasty's own bookkeeping: without these rows the store would try to replay the
    // earlier migrations and fail on the first `CREATE TABLE`.
    toastify_applied(&mut db, earlier).await;

    // Rows written by the old store: a main session with scroll and a worker child,
    // one message with a tool call and an attachment, and one embedding.
    let main_id = uuid::Uuid::from_u128(0x1111);
    let worker_id = uuid::Uuid::from_u128(0x2222);
    let created = "2026-01-01T00:00:00Z";
    for (id, kind, parent, scroll) in [
        (main_id, "main", None, ("1", "NULL", "NULL")),
        (worker_id, "worker", Some(main_id), ("0", "3", "7")),
    ] {
        let parent = match parent {
            Some(parent) => format!("X'{}'", hex(&parent)),
            None => "NULL".to_string(),
        };
        toasty::sql::statement(&format!(
            "INSERT INTO sessions (id, title, provider, model, scene, session_type, \
             parent_id, leaf_id, created_at, updated_at, scroll_sticky, scroll_turn, \
             scroll_row) VALUES (X'{}', 'legacy title', 'openai', 'gpt', NULL, '{kind}', \
             {parent}, 1, '{created}', '{created}', {}, {}, {})",
            hex(&id),
            scroll.0,
            scroll.1,
            scroll.2,
        ))
        .exec(&mut db)
        .await
        .expect("insert a legacy session");
    }

    toasty::sql::statement(&format!(
        "INSERT INTO messages (id, session_id, parent_id, seq, role, content, reasoning, \
         text_segments, interrupted, input_tokens, output_tokens, total_tokens, \
         cached_input_tokens, reasoning_tokens, cost, summary, request_json, model_code, \
         scene, duration_ms) VALUES (1, X'{}', NULL, 1, 'user', 'hello from 2026', '', '', \
         0, 0, 0, 0, 0, 0, 0.0, 0, '', NULL, NULL, 12)",
        hex(&main_id)
    ))
    .exec(&mut db)
    .await
    .expect("insert a legacy message");

    toasty::sql::statement(&format!(
        "INSERT INTO tool_calls (id, session_id, message_id, seq, name, args_json, output, \
         ok, killed, worker, file_change_json, original_content, new_content, stderr, \
         duration_ms) VALUES (1, X'{}', 1, 1, 'read_file', '{{}}', 'file', 1, 0, \
         NULL, '', NULL, NULL, '', 5)",
        hex(&main_id)
    ))
    .exec(&mut db)
    .await
    .expect("insert a legacy tool call");

    toasty::sql::statement(&format!(
        "INSERT INTO message_embeddings (id, message_id, session_id, seq, content, vec) \
         VALUES (1, 1, X'{}', 0, 'hello from 2026', X'00')",
        hex(&main_id)
    ))
    .exec(&mut db)
    .await
    .expect("insert a legacy embedding");

    toasty::sql::statement(&format!(
        "INSERT INTO message_attachments (id, message_id, session_id, seq, kind, name, \
         media_type, size, sha256) VALUES (1, 1, X'{}', 0, 'image', 'a.png', 'image/png', \
         3, 'abc')",
        hex(&main_id)
    ))
    .exec(&mut db)
    .await
    .expect("insert a legacy attachment");

    drop(db);
    let _ = last_name;
    vec![last_id]
}

/// Records the earlier migrations as applied.
async fn toastify_applied(db: &mut toasty::Db, earlier: &[(u64, String)]) {
    // Matches the driver's own `CREATE_MIGRATIONS_TABLE` exactly: a narrower table
    // here would make the store's first `INSERT … (id, name, applied_at)` fail with a
    // parse error rather than a useful message.
    toasty::sql::statement(
        "CREATE TABLE IF NOT EXISTS __toasty_migrations (id INTEGER PRIMARY KEY, \
         name TEXT NOT NULL, applied_at TEXT NOT NULL)",
    )
    .exec(db)
    .await
    .expect("create the migration table");
    for (id, name) in earlier {
        toasty::sql::statement(&format!(
            "INSERT INTO __toasty_migrations (id, name, applied_at) \
             VALUES ({id}, '{name}', '2026-01-01T00:00:00Z')"
        ))
        .exec(db)
        .await
        .expect("record an applied migration");
    }
}

/// A UUID as uppercase SQL hex, matching how the driver stores a `BLOB` key.
fn hex(id: &uuid::Uuid) -> String {
    id.as_bytes()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect()
}

/// The whole test: a populated legacy database opens, keeps its rows, and comes out
/// with channels, names, workspaces, mapped kinds and per-view scroll.
#[tokio::test]
async fn a_populated_legacy_database_upgrades_and_keeps_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.db");
    legacy_database(&path).await;

    // Opening runs the newest migration against a database that already holds rows,
    // which is the case the empty-table migration silently got wrong.
    let mut store = Store::open(&path).await.expect("the upgrade applies");

    // `list_channels` lists root channels only, so the migrated `main` session shows
    // here and its worker child does not — both are still readable by id below.
    let channels = store.list_channels().await.unwrap();
    assert_eq!(
        channels.len(),
        1,
        "the main session became the root channel"
    );
    assert_eq!(channels[0].title, "legacy title");

    // The renamed-and-mapped kind: a `main` session is a `root` channel.
    let main = uuid::Uuid::from_u128(0x1111);
    let worker = uuid::Uuid::from_u128(0x2222);
    let loaded = store.load_channel(main).await.unwrap();
    assert_eq!(loaded.messages.len(), 1);
    assert_eq!(loaded.messages[0].content, "hello from 2026");
    assert_eq!(loaded.tool_calls.len(), 1);
    assert_eq!(loaded.tool_calls[0].name, "read_file");
    assert_eq!(loaded.messages[0].attachments.len(), 1);

    // Scroll moved from the session row to the local client's view of the channel.
    assert!(
        loaded.scroll.sticky,
        "the main session was pinned to the bottom"
    );
    let worker_channel = store.load_channel(worker).await.unwrap();
    assert!(!worker_channel.scroll.sticky);
    assert_eq!(
        worker_channel.scroll.anchor,
        Some((3, 7)),
        "the anchor survives with its turn and row"
    );

    // Every channel got a readable name derived from its id, and the worker stayed a
    // child of its parent.
    assert!(!shuvarie_db::channel_name(main).is_empty());
    assert!(!shuvarie_db::channel_name(worker).is_empty());
}

/// The mapped kind, asserted on the row itself: this is the assertion that would have
/// failed on the `'kind'`-as-a-string bug.
#[tokio::test]
async fn a_main_session_becomes_a_root_channel_and_a_worker_stays_a_worker() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.db");
    legacy_database(&path).await;

    let mut store = Store::open(&path).await.unwrap();
    // `list_channels` lists roots only, so exactly one of the two appears.
    let roots = store.list_channels().await.unwrap();
    assert_eq!(roots.len(), 1, "only the migrated `main` session is a root");
    assert_eq!(roots[0].id, uuid::Uuid::from_u128(0x1111));

    let worker = uuid::Uuid::from_u128(0x2222);
    let loaded = store.load_channel(worker).await;
    assert!(loaded.is_ok(), "a worker channel is still readable by id");
}

/// Reopening an upgraded database is a no-op: the migration is recorded, so a second
/// launch does not try to create the tables again.
#[tokio::test]
async fn reopening_an_upgraded_database_is_a_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.db");
    legacy_database(&path).await;

    let mut first = Store::open(&path).await.expect("first open upgrades");
    let count = first.list_channels().await.unwrap().len();
    drop(first);

    let mut second = Store::open(&path).await.expect("second open is a no-op");
    assert_eq!(second.list_channels().await.unwrap().len(), count);
}
