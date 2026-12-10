# AGENTS.md

## Workspace crates

- `./` (binary `shuvarie`): TUI.
- `./crates/core/` (`shuvarie-core`): Core module
- `./crates/config/` (`shuvarie-config`): config module (for KDL parser etc)
- `./crates/llm/` (`shuvarie-llm`): LLM module (Rig bridge)
- `./crates/decision/` (`shuvarie-decision`): Decision module (System One-compatible decision models)
- `./crates/db/` (`shuvarie-db`): DB module (migrations and Toasty ORM)
- `./crates/doc/` (`shuvarie-doc`): Document → GitHub-Flavored Markdown conversion (office docs, pdf, spreadsheets, epub, csv)
- `./crates/highlight/` (`shuvarie-highlight`): Highlight module
- `./crates/lsp/` (`shuvarie-lsp`): LSP module
- `./crates/mcp/` (`shuvarie-mcp`): MCP module
- `./crates/codemode/` (`shuvarie-codemode`): Codemode module
- `./crates/ipc/` (`shuvarie-ipc`): the transport — front door, lock, control plane, typed channel wire
- `./crates/server/` (`shuvarie-server`): the channel daemon — catalogue, host registry, event pump, lifecycle

## The daemon

Agents live in a long-lived daemon, not in the TUI. `shuvarie` is a client: it owns the
terminal and the view state, attach/detach the channels it shows, and never opens the
database. `shuvarie-server` owns the one global `data.db`, the agent loops, and the LSP/MCP
children. See `docs/designs/server-client.md`.

Two consequences worth knowing before touching either side:

- **One writer.** `data.db` is opened by the daemon, and by `shuvarie migrate` (which refuses
  while a daemon is running). Nothing else opens it.
- **The wire is strict.** `Command` and `Event` cross on postcard, which is not
  self-describing: adding a field or a variant changes the layout and requires bumping
  `PROTOCOL_MAX` in `crates/ipc/src/control.rs`. Anything that can appear inside either
  belongs in the payload round-trip test in `crates/ipc/src/wire.rs`, and
  `#[serde(skip_serializing_if)]` must not appear in that tree — it is safe in JSON and
  silently corrupting in postcard.

## Architecture

### The Elm Architecture (TEA)

The TUI follows `map_event → message → update → return`.

The root `App` composes submodels (session screen, chat pane, overlays), each with its own message enum, `map_event`, `update`, and `view`; the parent dispatches events and forwards grouped messages.

- `map_event` — pure (`&self` only), no side effects; terminal events dispatch overlay-aware first, then route-aware.
- `update` — mutates the model and may return an effect; **all side effects happen here** (send core commands via `ctx.send(...)`; `UpdateCtx` carries `Connections` + the `Command` sender).
- `view` — draws state, `&self`, no side effects; may compose multiple widgets (a model need not implement `ratatui::Widget`).

When handling mutation logic, prioritize calling the logic from `update`. Resort to `RefCell` only if there is no other way to implement the `update` logic unless doing mutation directly in `view` logic.

## Rendering & UI

### Rendering stack

`ratatui` 0.30.x with the `termina` backend (not Crossterm).

## Documentation for LLMs

### Architecture

For more design or architecture information, check out `./docs/designs/`.

## Build & test

```sh
cargo build
cargo test
cargo clippy --all-targets
cargo fmt --check
```

## Conventions

- Add an end newline when creating a new file
- When creating test cases, make sure they're reliably reproducible and able to represent typical use cases or edge cases. Update or delete stale test cases after updating the logic if necessary.
