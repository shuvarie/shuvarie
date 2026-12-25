# LSP

Shuvarie runs language servers as child processes and uses them for two things:
live diagnostics in the sidebar, and letting the edit tools know whether the
file they just wrote is clean. The crate is deliberately thin — `async-lsp` owns
the protocol, `shuvarie-lsp` owns the lifecycle.

## Where it lives

- `crates/lsp/src/manager.rs`: `LspManager` — one per core task, shared behind
  `Arc<tokio::sync::Mutex<_>>` (`SharedManager`) with the file tools. It holds
  the enabled flag, the server specs, the started servers, the published
  diagnostics and their publish epochs, and the pending update queue.
- `crates/lsp/src/registry.rs`: the built-in server table (`rust`, `go`, `c`,
  `python`, …) — command, extensions, root markers, auto-start — and the merge
  with the user's `lsp { server <lang> … }` overrides.
- `crates/lsp/src/server.rs`: one running server: the child process, the
  `async-lsp` main loop, `didOpen`/`didChange`/`didClose`, and the
  `publishDiagnostics` handler that stamps each batch with the server's name.
- `crates/lsp/src/types.rs`: `DiagnosticInfo`, `DiagnosticCounts`,
  `DiagnosticUpdate`, `ServerStatus`.
- `crates/core/src/lsp_manager.rs`: the core task's side — forwarding updates
  to the TUI as events, and the helpers the tools call.

## Lifecycle

A server is started lazily by the first file that needs it, when the spec has
`auto_start` and the binary is on `PATH` (`registry::probe`). A missing binary
is not an error: the server is simply not started, and `on_file_change`
answers `FileChangeOutcome::Unserved`, which tells an edit tool there is
nothing to wait for. `start`, `stop` and `restart` are exposed to the agent as
the `lsp` tool and to the user through `/lsp`.

`start` waits for the `initialize` handshake under `INITIALIZE_TIMEOUT`: a
server that never answers must not hold the manager lock — and with it every
tool that needs the manager — for the rest of the session.

## Diagnostics

Servers publish `textDocument/publishDiagnostics` notifications; `server.rs`
turns each into a `DiagnosticEvent` on an mpsc channel the manager drains with
`pump_diagnostics`. Publishing is per (server, workspace-relative path): a
server's counts never bleed into another's row in the sidebar, and a republish
of an empty set clears that file's entry.

Two consumers pump the manager: the core task (which forwards `take_updates`
to the TUI) and an edit tool waiting for its own file. So a drained update
stays available to the other consumer — `take_updates` hands out everything
since the last take, not just what the last pump drained.

Each publish bumps a per-path **epoch** (`publish_epoch`). A tool that changes a
file notes the epoch before notifying the server and waits for it to move; that
is how it distinguishes a fresh publish from a stale one.

## Warming

A server that has never published is still indexing, which can take many
seconds. Waiting for its first publish would burn an edit tool's timeout, so a
server enters `warm_servers` on its first publish and `on_file_change` returns
`FileChangeOutcome::Warming` until then — `Notified` once warm, `Unserved` when
no server covers the file. The tools treat `Warming` as "do not wait".

## Documents

Only an opened document gets diagnostics, so `on_file_change` sends
`didOpen` the first time it sees a path and `didChange` afterwards; the manager
remembers which documents each server was shown. `on_file_close` (called when a
file is deleted or renamed away by a tool) closes the document and drops the
diagnostics published for it, queueing an empty update so the UI clears the
path too — otherwise a deleted file keeps showing its last errors.

## Invariants

- Every update is attributed to the server that published it.
- An update drained by one consumer is still available to the other.
- A publish is awaited by epoch, never by sleeping.
- A missing server binary degrades to `Unserved`, never to an error or a wait.
- Nothing in this crate writes to stdout/stderr (it runs inside the TUI):
  failures go on the manager's event channel (`#![deny(clippy::print_stdout,
  clippy::print_stderr)]`).
