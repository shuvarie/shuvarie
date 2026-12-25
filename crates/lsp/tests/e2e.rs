//! End-to-end tests through the real LSP child-process transport: the manager
//! spawns the `fake-lsp-server` helper binary, opens a document, and receives
//! the diagnostics it publishes.

use std::collections::BTreeMap;
use std::path::Path;

use shuvarie_lsp::{DiagnosticSeverity, FileChangeOutcome, LspManager, LspServerSpec};

/// The helper server, built and located by cargo for this test (it is a
/// `[[bin]]` of the package, so `cargo test` cannot run this test without
/// having built it).
const FAKE_SERVER: &str = env!("CARGO_BIN_EXE_fake-lsp-server");

async fn wait_for_epoch(manager: &mut LspManager, key: &str, after: u64) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        manager.pump_diagnostics().await;
        if manager.publish_epoch(key) > after {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no diagnostics published for {key}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// A manager holding just the fake server, over the given workspace root.
fn manager_with_fake(root: &Path) -> LspManager {
    let mut specs = BTreeMap::new();
    specs.insert(
        "fake".to_string(),
        LspServerSpec {
            command: vec![FAKE_SERVER.to_string()],
            extensions: vec![".fake".into()],
            auto_start: true,
            root_markers: Vec::new(),
        },
    );
    LspManager::new(root.to_path_buf(), true, specs)
}

/// An edited file is opened with the server (a server says nothing about
/// a document it has never been shown) and the publish comes back through
/// the manager's pump, moving the epoch a waiting edit polls.
#[tokio::test]
async fn on_file_change_opens_the_document_and_publishes_diagnostics() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical root");
    let mut manager = manager_with_fake(&root);
    std::fs::write(root.join("a.fake"), "BROKEN\n").expect("write file");

    // The server is auto-started by the first change, so it is not warm
    // yet: a publish may be a whole workspace indexing away.
    assert!(
        matches!(
            manager
                .on_file_change(Path::new("a.fake"), "clean\nBROKEN\n")
                .await,
            FileChangeOutcome::Warming
        ),
        "a freshly started server is still warming"
    );
    let key = manager.diagnostics_key(Path::new("a.fake"));
    assert_eq!(key, "a.fake", "keyed relative to the workspace root");
    wait_for_epoch(&mut manager, &key, 0).await;
    let diags = manager.diagnostics_for(&key);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0].severity, DiagnosticSeverity::Error);
    assert_eq!(diags[0].line, 2, "one-based line of the BROKEN line");
    assert_eq!(diags[0].message, "found BROKEN");

    // A clean rewrite republishes an empty set: the epoch moves and the
    // file drops out of the map. The server has published, so it is warm
    // and the next edit can expect its own publish promptly.
    assert_eq!(
        manager.on_file_change(Path::new("a.fake"), "clean\n").await,
        FileChangeOutcome::Notified,
        "a server that has published is warm"
    );
    wait_for_epoch(&mut manager, &key, 1).await;
    assert!(manager.diagnostics_for(&key).is_empty());
}

/// Closing a file the server was shown drops its published diagnostics and
/// queues an empty update, so a deleted file does not keep showing stale
/// diagnostics.
#[tokio::test]
async fn closing_a_file_drops_its_diagnostics() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("canonical root");
    let mut manager = manager_with_fake(&root);
    std::fs::write(root.join("a.fake"), "BROKEN\n").expect("write file");
    manager
        .on_file_change(Path::new("a.fake"), "clean\nBROKEN\n")
        .await;
    let key = manager.diagnostics_key(Path::new("a.fake"));
    wait_for_epoch(&mut manager, &key, 0).await;
    assert_eq!(manager.diagnostics_for(&key).len(), 1);
    let _ = manager.take_updates();

    manager.on_file_close(Path::new("a.fake")).await;

    assert!(manager.diagnostics_for(&key).is_empty());
    let updates = manager.take_updates();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].path, key);
    assert!(updates[0].diagnostics.is_empty());
}
