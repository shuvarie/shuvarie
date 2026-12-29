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
- `./crates/codemode/` (`shuvarie-codemode`): Code Mode module
- `./crates/types/` (`shuvarie-types`): Shared value types (attachments, `Role`, `TokenUsage`, sha256, text cuts, tilde expansion) — a leaf crate every other module may depend on

`./vendor/` holds crates pulled in as path dependencies.

For Riglite, when it's necessary to change its behavior, you can create a submodule in `vendor/` for it and change the code there. The human user will eventually merge the code into upstream.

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

### Database migrations

The schema lives in `./crates/db/src/model.rs`; migrations, snapshots, and
`history.toml` live in `./crates/db/toasty/` and are configured by
`./crates/db/Toasty.toml`. Migrations are managed with the standalone Toasty
CLI (there is no per-project migration binary):

```sh
cargo install toasty-cli --features turso   # once; `turso` enables `migrate apply` on the store's DB
toasty -p shuvarie-db migrate generate --name describe_change
toasty -p shuvarie-db migrate snapshot      # print the schema the models currently lower to
```

`shuvarie-db` is lib-only, so the CLI extracts the schema by compiling it as a
`cdylib` and reading the dump; commit the SQL file, the snapshot, and
`history.toml` together. The application applies the embedded set itself
(`toasty::embed_migrations!()` in `crates/db/src/store.rs`), so `migrate apply`
is only needed to inspect or repair a database by hand.

## Conventions

- Add an end newline when creating a new file
- When creating test cases, make sure they're reliably reproducible and able to represent typical use cases or edge cases. Update or delete stale test cases after updating the logic if necessary.
- Use `.clone()` as the final resort to comply with ownerships. Normally use references or just move the value if feasible.
