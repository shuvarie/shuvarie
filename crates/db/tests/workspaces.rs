//! Workspace scoping: one store file, many workspaces.
//!
//! Before the global store, a claim lived in a `session-dir.kdl` sidecar and
//! opening the store purged anything unclaimed. Claims are a column now, and
//! opening never destroys data — the cleanup is the explicit [`Store::vacuum`].

use std::path::Path;

use shuvarie_config::DbConfig;
use shuvarie_db::{GLOBAL_DB_FILE, LEGACY_DIR_MAP_FILE, Store, StoredScroll};

/// Channel ids in a listing, in the order the store returned them.
async fn ids(store: &mut Store) -> Vec<uuid::Uuid> {
    store
        .list_channels()
        .await
        .unwrap()
        .into_iter()
        .map(|summary| summary.id)
        .collect()
}

/// Two workspaces, one store file: each sees only its own channels, and "most
/// recent" is answered per workspace rather than globally.
#[tokio::test]
async fn channels_are_scoped_to_the_workspace_that_created_them() {
    let data = tempfile::tempdir().unwrap();
    let alpha = tempfile::tempdir().unwrap();
    let beta = tempfile::tempdir().unwrap();
    let db = DbConfig::default();

    let mut a = Store::open_scoped_in(data.path(), alpha.path(), &db)
        .await
        .unwrap();
    let a_id = a
        .create_channel("alpha work", None, None, None)
        .await
        .unwrap();
    let mut b = Store::open_scoped_in(data.path(), beta.path(), &db)
        .await
        .unwrap();
    let b_id = b
        .create_channel("beta work", None, None, None)
        .await
        .unwrap();

    assert_eq!(ids(&mut a).await, [a_id]);
    assert_eq!(ids(&mut b).await, [b_id]);

    // `-c/--current` is per workspace: beta's newer channel must not become
    // alpha's "most recent".
    assert_eq!(a.most_recent_channel().await.unwrap().unwrap().id, a_id);
    assert_eq!(b.most_recent_channel().await.unwrap().unwrap().id, b_id);

    // One file holds both, and every workspace shares it.
    assert!(data.path().join(GLOBAL_DB_FILE).exists());
}

/// A `db { path }` file is used instead of the default, and it is resolved
/// against the data dir when relative.
#[tokio::test]
async fn a_configured_path_moves_the_store_file() {
    let data = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let db = DbConfig {
        path: Some("work.db".to_string()),
        ..DbConfig::default()
    };

    let mut store = Store::open_scoped_in(data.path(), workspace.path(), &db)
        .await
        .unwrap();
    store
        .create_channel("work", None, None, None)
        .await
        .unwrap();

    assert!(data.path().join("work.db").exists());
    assert!(
        !data.path().join(GLOBAL_DB_FILE).exists(),
        "the default file must not be created once a path is configured"
    );
}

/// A pre-global-store install: the legacy claims become workspace columns, and
/// the sidecar is retired rather than deleted.
#[tokio::test]
async fn a_legacy_dir_map_is_adopted_and_retired() {
    let data = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let db = DbConfig::default();

    // A channel written before channels had workspaces: no claim, no name.
    let mut legacy = Store::open(&data.path().join(GLOBAL_DB_FILE))
        .await
        .unwrap();
    let id = legacy
        .create_channel("old work", None, None, None)
        .await
        .unwrap();
    drop(legacy);

    std::fs::write(
        data.path().join(LEGACY_DIR_MAP_FILE),
        format!(
            "maps {{\n  dir \"{}\" {{\n    session \"{id}\"\n  }}\n}}\n",
            workspace.path().display()
        ),
    )
    .unwrap();

    let mut store = Store::open_scoped_in(data.path(), workspace.path(), &db)
        .await
        .unwrap();

    assert_eq!(ids(&mut store).await, [id], "the claim is adopted");
    assert!(
        !data.path().join(LEGACY_DIR_MAP_FILE).exists(),
        "the map is retired after adoption"
    );
    assert!(
        std::fs::read_dir(data.path())
            .unwrap()
            .flatten()
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("session-dir.kdl.migrated-")),
        "the retired map is kept, not deleted"
    );
}

/// A claim naming a channel that no longer exists is skipped, so a deleted
/// channel cannot be resurrected by a stale sidecar.
#[tokio::test]
async fn a_claim_for_a_missing_channel_is_ignored() {
    let data = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let db = DbConfig::default();
    let stale = uuid::Uuid::now_v7();

    std::fs::write(
        data.path().join(LEGACY_DIR_MAP_FILE),
        format!(
            "maps {{\n  dir \"{}\" {{\n    session \"{stale}\"\n  }}\n}}\n",
            workspace.path().display()
        ),
    )
    .unwrap();

    let mut store = Store::open_scoped_in(data.path(), workspace.path(), &db)
        .await
        .unwrap();
    assert!(ids(&mut store).await.is_empty());
    assert!(!data.path().join(LEGACY_DIR_MAP_FILE).exists());
}

/// Opening never deletes anything; `vacuum` is what removes a workspace whose
/// directory has gone.
#[tokio::test]
async fn vacuum_removes_channels_of_vanished_workspaces() {
    let data = tempfile::tempdir().unwrap();
    let kept = tempfile::tempdir().unwrap();
    let gone = tempfile::tempdir().unwrap();
    let db = DbConfig::default();

    let mut a = Store::open_scoped_in(data.path(), kept.path(), &db)
        .await
        .unwrap();
    let kept_id = a.create_channel("kept", None, None, None).await.unwrap();
    let mut b = Store::open_scoped_in(data.path(), gone.path(), &db)
        .await
        .unwrap();
    let gone_id = b.create_channel("gone", None, None, None).await.unwrap();
    drop(a);
    drop(b);

    // The project goes away; its rows do not, until someone asks.
    let gone_path = gone.path().to_path_buf();
    drop(gone);
    assert!(!gone_path.exists());

    let mut store = Store::open_scoped_in(data.path(), kept.path(), &db)
        .await
        .unwrap();
    assert_eq!(ids(&mut store).await, [kept_id], "opening purges nothing");

    assert_eq!(store.vacuum().await.unwrap(), 1);
    assert_eq!(ids(&mut store).await, [kept_id]);
    assert!(store.load_channel(gone_id).await.is_err());
}

/// `migrate` needs a re-runnable import; the user-facing `import` keeps its own
/// behaviour of minting a fresh id when the original is taken.
#[tokio::test]
async fn importing_the_same_channel_twice_is_a_no_op_only_for_migrate() {
    let data = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let db = DbConfig::default();
    let mut store = Store::open_scoped_in(data.path(), workspace.path(), &db)
        .await
        .unwrap();

    let id = store
        .create_channel("source", None, None, None)
        .await
        .unwrap();
    let stored = store.load_channel(id).await.unwrap();
    let file = shuvarie_db::ChannelFile::from_stored(&stored);

    assert_eq!(
        store.import_channel_if_absent(&file).await.unwrap(),
        None,
        "an existing channel is left alone"
    );

    let again = store.import_channel(&file).await.unwrap();
    assert_ne!(again, id, "the user-facing import still lands a fresh row");
    let mut all = ids(&mut store).await;
    all.sort();
    let mut expected = vec![id, again];
    expected.sort();
    assert_eq!(all, expected);
}

/// Channels are born with a readable handle derived from their id, so the name
/// is stable across a rename, an export/import round trip and a re-migration.
#[tokio::test]
async fn every_channel_gets_a_name_derived_from_its_id() {
    let data = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut store = Store::open_scoped_in(data.path(), workspace.path(), &DbConfig::default())
        .await
        .unwrap();

    let id = store
        .create_channel("titled", None, None, None)
        .await
        .unwrap();
    assert_eq!(shuvarie_db::channel_name(id), shuvarie_db::channel_name(id));
    let name = shuvarie_db::channel_name(id);
    assert!(name.contains('-'), "{name}");
    assert!(
        !name.is_empty() && name != "titled",
        "the handle is not the title"
    );
}

/// Channels created in the same millisecond must not share a handle.
///
/// A UUIDv7 begins with a 48-bit timestamp, so an index off the *first* bytes gave
/// every channel in a given minute the same adjective: two channels created in a row
/// were both `quiet-lattice`. The name has to mix the whole id to be worth showing.
#[tokio::test]
async fn channels_created_together_get_different_names() {
    let data = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut store = Store::open_scoped_in(data.path(), workspace.path(), &DbConfig::default())
        .await
        .unwrap();

    let mut names = std::collections::HashSet::new();
    for n in 0..8 {
        let id = store
            .create_channel(&format!("channel {n}"), None, None, None)
            .await
            .unwrap();
        names.insert(shuvarie_db::channel_name(id));
    }
    // Not a uniqueness guarantee (576 combinations), but eight collisions in a row
    // would mean the mix is broken again.
    assert!(
        names.len() >= 6,
        "eight channels produced only {} distinct handles: {names:?}",
        names.len()
    );
}

/// A store handle scoped to a root that no longer exists still opens: its
/// channels land in the unclaimed workspace instead of failing the launch.
#[tokio::test]
async fn a_missing_root_resolves_to_the_unclaimed_workspace() {
    let data = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let missing = workspace.path().join("no-such-project");

    let mut store = Store::open_scoped_in(data.path(), &missing, &DbConfig::default())
        .await
        .unwrap();
    assert_eq!(store.workspace_id(), Some(shuvarie_db::UNCLAIMED_WORKSPACE));
    store
        .create_channel("orphan", None, None, None)
        .await
        .unwrap();
    assert_eq!(ids(&mut store).await.len(), 1);
}

/// The retired map's canonical form is what a workspace row stores, so a root
/// reached through a symlink is the same workspace.
#[tokio::test]
async fn a_workspace_path_is_canonicalized() {
    let data = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let db = DbConfig::default();

    let mut a = Store::open_scoped_in(data.path(), workspace.path(), &db)
        .await
        .unwrap();
    let id = a.create_channel("first", None, None, None).await.unwrap();
    drop(a);

    // `./.` and the plain path are the same directory.
    let same = workspace.path().join(".");
    let mut b = Store::open_scoped_in(data.path(), &same, &db)
        .await
        .unwrap();
    assert_eq!(ids(&mut b).await, [id]);
}

/// Using a channel moves its workspace up the "recent projects" order.
///
/// The catalogue sorts on `workspaces.last_used_at`, so without this a project keeps
/// whatever timestamp it was registered with and "recent" degenerates into "created
/// first". The comparison needs a measurable gap, so the test sleeps a few
/// milliseconds rather than trusting a clock's resolution.
#[tokio::test]
async fn using_a_channel_refreshes_its_workspace_last_used() {
    let data = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let db = DbConfig::default();

    let mut a = Store::open_scoped_in(data.path(), first.path(), &db)
        .await
        .unwrap();
    let older = a.create_channel("older", None, None, None).await.unwrap();
    drop(a);
    let mut b = Store::open_scoped_in(data.path(), second.path(), &db)
        .await
        .unwrap();
    b.create_channel("newer", None, None, None).await.unwrap();
    drop(b);

    // Both workspaces exist with their creation timestamps; `second` is the most recent.
    let mut store = Store::open_scoped_in(data.path(), first.path(), &db)
        .await
        .unwrap();
    let before = store.list_workspaces().await.unwrap();
    assert_eq!(before.len(), 2);
    assert_eq!(before[0].path, canonical(second.path()));

    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    // Using the *older* workspace's channel moves it to the front.
    store
        .append_message(older, None, shuvarie_llm::Role::User, "hi")
        .await
        .unwrap();

    let after = store.list_workspaces().await.unwrap();
    assert_eq!(
        after[0].path,
        canonical(first.path()),
        "the workspace whose channel was used is now the most recent"
    );
}

/// A channel's own activity timestamp moves with its messages, not only at creation.
#[tokio::test]
async fn appending_a_message_marks_the_channel_active() {
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store.create_channel("c", None, None, None).await.unwrap();
    let created = store.load_channel(id).await.unwrap().updated_at;

    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    store
        .append_message(id, None, shuvarie_llm::Role::User, "hello")
        .await
        .unwrap();
    let after = store.load_channel(id).await.unwrap();
    assert!(
        after.updated_at > created,
        "a turn moves the channel's timestamp"
    );
}

/// A view row takes the next strip position, and keeps it across later scrolls.
///
/// The column would otherwise always read zero, which the picker cannot distinguish from
/// "never ordered" — and Phase 4's durable strip order needs the former.
#[tokio::test]
async fn a_channel_view_takes_the_next_strip_position() {
    let mut store = Store::open_in_memory().await.unwrap();
    let one = store.create_channel("one", None, None, None).await.unwrap();
    let two = store.create_channel("two", None, None, None).await.unwrap();

    store
        .set_scroll(one, StoredScroll::default())
        .await
        .unwrap();
    store
        .set_scroll(two, StoredScroll::default())
        .await
        .unwrap();
    // Re-scrolling the first must not move it to the end of the strip.
    store
        .set_scroll(
            one,
            StoredScroll {
                sticky: false,
                anchor: Some((3, 7)),
            },
        )
        .await
        .unwrap();

    let views = store.channel_views().await.unwrap();
    assert_eq!(
        views,
        vec![(one, 0), (two, 1)],
        "positions are assigned once"
    );
    // And the scroll itself survived the re-insert.
    assert_eq!(
        store.load_channel(one).await.unwrap().scroll.anchor,
        Some((3, 7))
    );
}

#[allow(dead_code)]
fn canonical(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}
