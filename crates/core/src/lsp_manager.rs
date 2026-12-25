use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use shuvarie_lsp::DiagnosticInfo;

pub type SharedManager = Arc<Mutex<shuvarie_lsp::LspManager>>;

/// How long a file-editing tool waits for its LSP server to publish
/// diagnostics for the new content before the result goes back to the model.
/// The wait is bounded so a server that is still indexing — or one that does
/// not answer at all — delays an edit but never wedges the turn.
pub(crate) const DIAGNOSTICS_TIMEOUT: Duration = Duration::from_secs(5);
const DIAGNOSTICS_POLL: Duration = Duration::from_millis(50);
/// Diagnostics reported per file in a tool result; the model can call
/// `lsp analyze` for the rest of a badly broken file.
const MAX_REPORTED_DIAGNOSTICS: usize = 20;

/// One diagnostic in the canonical `path:line:col: severity: message` shape
/// shared by `lsp analyze` and the edit tools' diagnostics sections.
pub fn diagnostic_line(path: &str, diagnostic: &DiagnosticInfo) -> String {
    format!(
        "{path}:{}:{}: {}: {}",
        diagnostic.line,
        diagnostic.col,
        diagnostic.severity.as_str(),
        diagnostic.message
    )
}

/// A file a tool wrote: its path (absolute or workspace-relative) and its new
/// content.
pub struct ChangedFile<'a> {
    pub path: &'a Path,
    pub content: &'a str,
}

/// Tell the LSP servers serving `changed` that those files were written, then
/// wait (bounded) for each warm server to publish diagnostics for the new
/// content, so the model sees them in the tool result rather than only the
/// TUI.
///
/// A server that is still starting (or loading/indexing the workspace) is
/// not waited on: a cold server can take many seconds to publish its first
/// set, and blocking the edit tool on that would hold up the whole turn. Its
/// files are reported as pending, and the core task's pump still forwards the
/// publish to the TUI when it arrives.
///
/// Returns the section to append to the tool output, or `None` when no server
/// serves any of the files (LSP disabled, no matching spec, or no binary on
/// PATH) — there is nothing to report or wait for then.
///
/// `on_wait` runs once, when a warm server's publish will actually be waited
/// for (never for files that are merely warming or unserved), so the caller
/// can tell the UI what the call is blocked on.
///
/// The manager lock is released between polls so other tools and the core
/// task's diagnostic pump can run while this call waits.
pub(crate) async fn diagnostics_after_changes(
    lsp: &SharedManager,
    changed: &[ChangedFile<'_>],
    on_wait: impl FnOnce(),
) -> Option<String> {
    if changed.is_empty() {
        return None;
    }
    // One file's entry in the report, in the order the files were changed.
    enum Pending {
        // A warm server was notified and the publish count it has to move
        // past was recorded.
        Warm { key: String, epoch: u64 },
        // A server was notified but is still starting/loading: its first
        // publish can take far longer than an edit should wait for.
        Warming { key: String },
    }
    // Notify every file first, noting the publish count each one has to move
    // past. Anything queued before the change is drained first, so the epoch
    // recorded is that of the pre-change diagnostics.
    let mut pending: Vec<Pending> = Vec::new();
    {
        let mut manager = lsp.lock().await;
        manager.pump_diagnostics().await;
        for file in changed {
            let key = manager.diagnostics_key(file.path);
            let epoch = manager.publish_epoch(&key);
            match manager.on_file_change(file.path, file.content).await {
                shuvarie_lsp::FileChangeOutcome::Notified => {
                    pending.push(Pending::Warm { key, epoch });
                }
                shuvarie_lsp::FileChangeOutcome::Warming => {
                    pending.push(Pending::Warming { key });
                }
                shuvarie_lsp::FileChangeOutcome::Unserved => {}
            }
        }
    }
    if pending.is_empty() {
        return None;
    }

    // A warm server's publish is awaited below; a cold one (or an unserved
    // file) is not, so it never reports a wait.
    if pending
        .iter()
        .any(|entry| matches!(entry, Pending::Warm { .. }))
    {
        on_wait();
    }

    let deadline = tokio::time::Instant::now() + DIAGNOSTICS_TIMEOUT;
    loop {
        let still_waiting: Vec<String> = {
            let mut manager = lsp.lock().await;
            manager.pump_diagnostics().await;
            pending
                .iter()
                .filter_map(|entry| match entry {
                    Pending::Warm { key, epoch } if manager.publish_epoch(key) <= *epoch => {
                        Some(key.clone())
                    }
                    _ => None,
                })
                .collect()
        };
        if still_waiting.is_empty() || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(DIAGNOSTICS_POLL).await;
    }

    let manager = lsp.lock().await;
    let mut report = String::from("\nLSP diagnostics:\n");
    for entry in &pending {
        match entry {
            Pending::Warm { key, epoch } => {
                let published = manager.publish_epoch(key) > *epoch;
                let diagnostics = manager.diagnostics_for(key);
                push_file_report(&mut report, key, &diagnostics, published);
            }
            Pending::Warming { key } => {
                report.push_str(&format!(
                    "  {key}: pending (LSP server still starting; call `lsp analyze` to wait for diagnostics)\n"
                ));
            }
        }
    }
    Some(report)
}

/// Tell the LSP servers serving `paths` that those files no longer exist:
/// close their documents and drop whatever diagnostics were published for
/// them, so a deleted or moved-away file does not keep showing stale
/// diagnostics.
pub(crate) async fn close_files(lsp: &SharedManager, paths: &[&Path]) {
    if paths.is_empty() {
        return;
    }
    let mut manager = lsp.lock().await;
    for path in paths {
        manager.on_file_close(path).await;
    }
}

/// One file's part of the diagnostics section: its diagnostics when the
/// server republished for the change, `none` when it published an empty set
/// (the file is clean), or a note that nothing arrived before the wait ran
/// out — a clean file and a silent server must not read the same.
fn push_file_report(out: &mut String, key: &str, diagnostics: &[DiagnosticInfo], published: bool) {
    if !published {
        out.push_str(&format!(
            "  {key}: no diagnostics published within {}s\n",
            DIAGNOSTICS_TIMEOUT.as_secs()
        ));
        return;
    }
    if diagnostics.is_empty() {
        out.push_str(&format!("  {key}: none\n"));
        return;
    }
    for diagnostic in diagnostics.iter().take(MAX_REPORTED_DIAGNOSTICS) {
        out.push_str("  ");
        out.push_str(&diagnostic_line(key, diagnostic));
        out.push('\n');
    }
    let hidden = diagnostics.len().saturating_sub(MAX_REPORTED_DIAGNOSTICS);
    if hidden > 0 {
        out.push_str(&format!("  {key}: … {hidden} more\n"));
    }
}

/// Builds the runtime config from its config-file mirror
/// ([`shuvarie_config::LspConfigRepr`]).
pub fn lsp_config_from_repr(repr: &shuvarie_config::LspConfigRepr) -> shuvarie_lsp::LspConfig {
    shuvarie_lsp::LspConfig {
        enabled: !repr.disabled,
        servers: repr
            .servers
            .iter()
            .map(|(name, spec)| (name.clone(), lsp_server_spec_from_repr(spec)))
            .collect(),
    }
}

/// Builds the config-file mirror ([`shuvarie_config::LspConfigRepr`]) of the
/// runtime config.
pub fn lsp_config_to_repr(config: &shuvarie_lsp::LspConfig) -> shuvarie_config::LspConfigRepr {
    shuvarie_config::LspConfigRepr {
        disabled: !config.enabled,
        servers: config
            .servers
            .iter()
            .map(|(name, spec)| (name.clone(), lsp_server_spec_to_repr(spec)))
            .collect(),
    }
}

fn lsp_server_spec_from_repr(
    spec: &shuvarie_config::LspServerSpecRepr,
) -> shuvarie_lsp::LspServerSpec {
    shuvarie_lsp::LspServerSpec {
        command: spec.command.clone(),
        extensions: spec.extensions.clone(),
        auto_start: !spec.no_auto_start,
        root_markers: spec.root_markers.clone(),
    }
}

fn lsp_server_spec_to_repr(
    spec: &shuvarie_lsp::LspServerSpec,
) -> shuvarie_config::LspServerSpecRepr {
    shuvarie_config::LspServerSpecRepr {
        command: spec.command.clone(),
        extensions: spec.extensions.clone(),
        no_auto_start: !spec.auto_start,
        root_markers: spec.root_markers.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shuvarie_lsp::{DiagnosticInfo, DiagnosticSeverity, LspManager, LspServerSpec};

    fn diagnostic(severity: DiagnosticSeverity, line: u32, message: &str) -> DiagnosticInfo {
        DiagnosticInfo {
            line,
            col: 1,
            end_line: line,
            end_col: 2,
            severity,
            source: None,
            code: None,
            message: message.to_string(),
        }
    }

    #[test]
    fn lsp_mirror_converts() {
        let repr = shuvarie_config::LspConfigRepr {
            disabled: true,
            servers: [(
                "go".to_string(),
                shuvarie_config::LspServerSpecRepr {
                    command: vec!["gopls".to_string()],
                    extensions: vec![".go".to_string()],
                    no_auto_start: true,
                    root_markers: vec!["go.mod".to_string()],
                },
            )]
            .into_iter()
            .collect(),
        };
        let lsp = lsp_config_from_repr(&repr);
        assert!(!lsp.enabled);
        assert_eq!(lsp.resolve().get("go").expect("go").command[0], "gopls");
        let back = lsp_config_to_repr(&lsp);
        assert_eq!(repr, back);
    }

    #[test]
    fn lsp_conversion_is_invertible_on_defaults() {
        let lsp = lsp_config_from_repr(&shuvarie_config::LspConfigRepr::default());
        assert!(lsp.enabled);
        assert!(lsp.servers.is_empty());
        assert_eq!(
            lsp_config_to_repr(&lsp),
            shuvarie_config::LspConfigRepr::default()
        );
    }

    #[test]
    fn diagnostic_lines_use_the_analyze_shape() {
        let error = diagnostic(DiagnosticSeverity::Error, 12, "cannot find value `x`");
        assert_eq!(
            diagnostic_line("src/main.rs", &error),
            "src/main.rs:12:1: error: cannot find value `x`"
        );
    }

    #[test]
    fn the_report_lists_diagnostics_and_distinguishes_clean_from_silent() {
        let mut report = String::new();
        push_file_report(
            &mut report,
            "a.rs",
            &[
                diagnostic(DiagnosticSeverity::Error, 3, "oops"),
                diagnostic(DiagnosticSeverity::Warning, 9, "hm"),
            ],
            true,
        );
        push_file_report(&mut report, "b.rs", &[], true);
        push_file_report(&mut report, "c.rs", &[], false);
        assert_eq!(
            report,
            "  a.rs:3:1: error: oops\n  a.rs:9:1: warning: hm\n  b.rs: none\n  \
             c.rs: no diagnostics published within 5s\n"
        );
    }

    #[test]
    fn the_report_caps_a_flood_of_diagnostics() {
        let diagnostics: Vec<DiagnosticInfo> = (1..=25)
            .map(|line| diagnostic(DiagnosticSeverity::Warning, line, "w"))
            .collect();
        let mut report = String::new();
        push_file_report(&mut report, "a.rs", &diagnostics, true);
        assert_eq!(report.matches("a.rs:").count(), 21, "{report}");
        assert!(report.ends_with("  a.rs: … 5 more\n"), "{report}");
    }

    #[tokio::test]
    async fn no_server_means_no_diagnostics_section() {
        let lsp: SharedManager = Arc::new(Mutex::new(LspManager::new(
            std::path::PathBuf::from("/ws"),
            false,
            Default::default(),
        )));
        let changed = [ChangedFile {
            path: Path::new("a.rs"),
            content: "fn main() {}",
        }];
        assert!(
            diagnostics_after_changes(&lsp, &changed, || {})
                .await
                .is_none()
        );
        assert!(diagnostics_after_changes(&lsp, &[], || {}).await.is_none());
    }

    /// End to end: the edit's changed file is announced; a server that is
    /// still starting is not waited on, a warm server's publish is waited for,
    /// and the section the model reads carries the diagnostic.
    #[tokio::test]
    async fn diagnostics_after_changes_waits_for_the_published_set() {
        let Some(bin) = crate::test_util::fake_lsp_server() else {
            eprintln!("skipping: fake-lsp-server example binary not found");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        let mut specs = std::collections::BTreeMap::new();
        specs.insert(
            "fake".to_string(),
            LspServerSpec {
                command: vec![bin],
                extensions: vec![".fake".into()],
                auto_start: true,
                root_markers: Vec::new(),
            },
        );
        let lsp: SharedManager = Arc::new(Mutex::new(LspManager::new(root.clone(), true, specs)));
        let path = root.join("a.fake");
        std::fs::write(&path, "BROKEN\n").expect("write file");

        // The first change auto-starts the server: it is still loading the
        // workspace, so the edit reports the diagnostics as pending instead of
        // waiting out its timeout on a server that cannot answer yet.
        let changed = [ChangedFile {
            path: path.as_path(),
            content: "ok\nBROKEN\n",
        }];
        let mut waited = false;
        let report = diagnostics_after_changes(&lsp, &changed, || waited = true)
            .await
            .expect("a serving server yields a section");
        assert!(!waited, "a server that is still starting is not waited on");
        assert!(
            report.contains(
                "a.fake: pending (LSP server still starting; call `lsp analyze` to wait for diagnostics)"
            ),
            "{report}"
        );

        // The server publishes once it is ready; that publish also makes it
        // warm for the next edit.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let mut manager = lsp.lock().await;
            manager.pump_diagnostics().await;
            if manager.publish_epoch("a.fake") > 0 {
                // The pump queued the publish for the TUI too, without
                // consuming it.
                let updates = manager.take_updates();
                assert_eq!(updates.len(), 1, "{updates:?}");
                assert_eq!(updates[0].path, "a.fake");
                assert_eq!(updates[0].diagnostics.len(), 1);
                break;
            }
            drop(manager);
            assert!(
                std::time::Instant::now() < deadline,
                "no diagnostics published for a.fake"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // A warm server's publish is waited for, and the section the model
        // reads carries the diagnostic for the new content.
        let changed = [ChangedFile {
            path: path.as_path(),
            content: "ok\nok\nBROKEN\n",
        }];
        let mut waited = false;
        let report = diagnostics_after_changes(&lsp, &changed, || waited = true)
            .await
            .expect("a serving server yields a section");
        assert!(waited, "a warm server's publish is waited on");
        assert_eq!(
            report,
            "\nLSP diagnostics:\n  a.fake:3:1: error: found BROKEN\n"
        );
        // The wait drained the publish for its own accounting, but did not
        // consume it: the core task's pump still forwards it, which is what
        // keeps the TUI's sidebar counts and per-block diagnostics current.
        let updates = lsp.lock().await.take_updates();
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0].path, "a.fake");
        assert_eq!(updates[0].diagnostics.len(), 1);
        assert_eq!(updates[0].diagnostics[0].line, 3);

        // A clean rewrite reports the file as clean rather than silent.
        let changed = [ChangedFile {
            path: path.as_path(),
            content: "ok\n",
        }];
        let report = diagnostics_after_changes(&lsp, &changed, || {})
            .await
            .expect("a serving server yields a section");
        assert_eq!(report, "\nLSP diagnostics:\n  a.fake: none\n");
        // The clearing publish is queued the same way, so the TUI drops the
        // stale error rather than showing it until the next edit.
        let updates = lsp.lock().await.take_updates();
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert!(updates[0].diagnostics.is_empty());
    }
}
