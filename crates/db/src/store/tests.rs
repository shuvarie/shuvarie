use super::*;

async fn store_with_attached_image() -> (Store, uuid::Uuid) {
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store
        .create_session("attachments", None, None, None)
        .await
        .unwrap();
    let message = store
        .append_message(id, None, Role::User, "see attachment")
        .await
        .unwrap();
    let content = b"image bytes".to_vec();
    store
        .attach_message_content(
            message.id,
            id,
            &[(
                shuvarie_types::Attachment {
                    kind: shuvarie_types::AttachmentKind::Image,
                    name: "a.png".into(),
                    media_type: "image/png".into(),
                    size: content.len() as u64,
                    sha256: sha256_hex(&content),
                },
                Some(content),
            )],
        )
        .await
        .unwrap();
    (store, id)
}

async fn blob_count(store: &mut Store) -> u64 {
    let rows = toasty::sql::query("SELECT COUNT(*) FROM attachment_blobs")
        .column_types([Type::I64])
        .exec(&mut store.db)
        .await
        .unwrap();
    match rows.into_iter().next() {
        Some(toasty::stmt::Value::Record(fields)) => match &fields[0] {
            toasty::stmt::Value::I64(v) => *v as u64,
            toasty::stmt::Value::U64(v) => *v,
            _ => 0,
        },
        _ => 0,
    }
}

#[tokio::test]
async fn attaching_identical_content_stores_one_blob() {
    let (mut store, id) = store_with_attached_image().await;
    let message = store
        .append_message(id, None, Role::User, "again")
        .await
        .unwrap();
    let content = b"image bytes".to_vec();
    store
        .attach_message_content(
            message.id,
            id,
            &[(
                shuvarie_types::Attachment {
                    kind: shuvarie_types::AttachmentKind::Image,
                    name: "b.png".into(),
                    media_type: "image/png".into(),
                    size: content.len() as u64,
                    sha256: sha256_hex(&content),
                },
                Some(content),
            )],
        )
        .await
        .unwrap();
    assert_eq!(blob_count(&mut store).await, 1);
}

#[tokio::test]
async fn a_session_records_and_updates_its_worktree() {
    let mut store = Store::open_in_memory().await.unwrap();
    let id = store
        .create_session_with_worktree("wt", None, None, None, Some("topic"))
        .await
        .unwrap();
    assert_eq!(
        store.load_session(id).await.unwrap().worktree.as_deref(),
        Some("topic")
    );
    store.set_worktree(id, Some("other")).await.unwrap();
    assert_eq!(
        store.load_session(id).await.unwrap().worktree.as_deref(),
        Some("other")
    );
    store.set_worktree(id, None).await.unwrap();
    assert_eq!(store.load_session(id).await.unwrap().worktree, None);
}

#[tokio::test]
async fn purge_session_rows_cleans_and_gcs_blobs() {
    let (mut store, id) = store_with_attached_image().await;
    store.purge_session_rows(id).await.unwrap();
    assert_eq!(blob_count(&mut store).await, 0);
    let messages = store.messages_for_session(id).await.unwrap();
    assert!(messages.is_empty());
}

/// A workspace's local store lands under *that* root, not the process cwd:
/// this is what lets a TUI tab point a core task at another directory.
#[tokio::test]
async fn for_workspace_opens_the_local_store_under_the_given_root() {
    let root = tempfile::TempDir::new().unwrap();
    let expected = root.path().join(WORKSPACE_DIR_NAME).join(GLOBAL_DB_FILE);
    assert_eq!(Store::default_path_at(root.path()), expected);

    let mut store = Store::for_workspace(root.path(), false).await.unwrap();
    assert!(
        expected.exists(),
        "the local database is created at {expected:?}"
    );
    // The store is usable and belongs to this root, not to the cwd.
    let id = store.create_session("tab", None, None, None).await.unwrap();
    assert!(store.messages_for_session(id).await.unwrap().is_empty());

    // A second root gets its own database file, so two tabs never share
    // history by accident.
    let other = tempfile::TempDir::new().unwrap();
    let other_path = Store::default_path_at(other.path());
    assert_ne!(other_path, expected);
    let _ = Store::for_workspace(other.path(), false).await.unwrap();
    assert!(other_path.exists());
}
