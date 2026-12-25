# Refactoring plan and status

Living record of the refactoring of the `shuvarie` workspace: what the audit
found, the plan, what has been done, and what remains. Keep this file current as
phases land.

**Baseline:** `577bfa0` (0.6.7). **Scope agreed:** all four phases; breaking
changes acceptable; a new `shuvarie-types` crate is fine; macro-heavy
consolidation is wanted where it removes repetition.

## Ground rules

- Every step leaves the tree green: `cargo build`, `cargo test --workspace`,
  `cargo clippy --all-targets`, `cargo fmt --check`.
- Moves are line-for-line (no behaviour change) except the tracked bug fixes in
  Phase 0. The public surface of the published `shuvarie-*` crates is preserved
  through `pub use` at the crate root.
- TUI steps (Phase 3) additionally deserve a manual smoke pass: scroll, overlays,
  resize, image protocol, search, drawer, side-question tab.

## Status

| Phase | Items | State |
|---|---|---|
| 0 — Correctness & breakage | 0.1–0.7 | done |
| 1 — Crate boundaries | 1.1–1.4 | done |
| 2 — God-file splits | 2.1–2.7 | done |
| 3 — TUI architecture | 3.1–3.7, 3.9 | done |
| 4 — Tests, docs & tooling | — | done |

## Phase 0 — Correctness & breakage (done)

- **0.1 Stale agent prompt.** `AGENT_PREAMBLE` no longer advertises the retired
  worker tools (`explore_workspace`, `run_tests`, `edit_files`). Delegation is a
  `SUBAGENT_NOTE` appended by `preamble_notes` only when the scene offers
  `subagent` (`!scene.subagents().is_some_and(|s| s.disabled)`). Dead-name test
  fixtures in `src/tui/session/blocks/tool.rs`, `src/tui/session/blocks.rs`
  (`shows_elapsed` = `run_shell | subagent`), `src/run.rs`,
  `crates/core/src/tools/todos.rs`, `crates/db/tests/store.rs` renamed; new
  guard test `subagent_preamble_note_is_appended`.
- **0.2 Model picker paste.** `SearchMessage::Paste(String)` flattens newlines and
  appends the whole text; `App::map_paste` routes pastes to the CommandMenu and
  SessionPicker search rows too (previously it looped chars and kept only the
  last). Tests in `src/tui/search.rs`, `src/tui/model_picker.rs`.
- **0.3 Error spans.** `crates/config/src/kdl_util.rs::span_to_line_column` now
  slices by char boundary (miette offsets are bytes) and reports `length` in
  chars; out-of-range spans clamp. Tests in `kdl_util.rs` and
  `crates/config/tests/config.rs` (non-ASCII column).
- **0.4 CI breakage.** `submodules: true` added to all five `release.yml`
  checkouts and `fmt.yml`.
- **0.5 LSP `didClose` wired.** `LspManager::on_file_close` drops the path's
  published diagnostics and queues an empty `DiagnosticUpdate`;
  `lsp_manager::close_files` called from `delete_file` (new `lsp` field) and
  `apply_patch` (Delete/Move sources). Test
  `closing_a_file_drops_its_diagnostics` in `crates/lsp/src/manager.rs`.
- **0.6 Config tests.** `malformed_kdl_detailed_display` asserts message + location
  (was an always-true `||`); `load_from_missing_file_returns_default` uses a
  tempdir; the five env-mutating tests verified under `global_dir_lock()`.
- **0.7 Metadata/deps.** Removed unused deps (`selune` in db, `serde` +
  `thiserror` in mcp, `thiserror` in lsp and core, `httpmock` dev-dep in llm,
  redundant core dev-deps `base64`/`image`/`shuvarie-lsp`/`tokio`); dropped dead
  `vendor/frameplay` and `vendor/selune` from workspace `exclude`; corrected the
  `riglite` comment (main is at v0.48.2 with the tool-scheduling fixes merged;
  no `[patch]` line for it) and added `branch = main` to `.gitmodules`; fixed the
  stale `reqwest` comment in `crates/decision/Cargo.toml`.

## Phase 1 — Crate boundaries (done)

- **1.1 New leaf crate `shuvarie-types`; `db -> llm` inversion broken.**
  `crates/types/` (`shuvarie-types`) holds the shared vocabulary: `Attachment`,
  `AttachmentKind`, `Blobs`, `format_size` (`attachment`), `Role` (`message`),
  `TokenUsage` + `context_footprint`/`read_tokens` (`usage`), `sha256_hex`
  (`hash`), and the text cuts `char_prefix`/`byte_prefix`/`truncate_chars`/
  `truncate_bytes`/`truncate_display` (`text`). Deps: `serde`, `sha2`,
  `unicode-width`, and `riglite` with `default-features = false` (no reqwest /
  rustls / tokio) — `TokenUsage` is rig's `completion::Usage`, re-exported
  rather than mirrored so its summing and `Cost` semantics cannot drift.
  `shuvarie-llm` re-exports the types at its crate root (`attachment.rs`,
  `message.rs` `Role`, `usage.rs` are now one-line re-export modules), so every
  existing `shuvarie_llm::…` import still resolves. `shuvarie-db` depends on
  `shuvarie-types` instead of `shuvarie-llm` (`cargo tree -p shuvarie-db` now
  shows no `shuvarie-llm`, `reqwest` or `selune`) and lost its direct `sha2`
  dependency. `sha256_hex` exists once (in `types`); `shuvarie_db::sha256_hex`
  and `core::attachments::sha256_hex` are re-exports of it.
- **1.2 `truncate` consolidated on `shuvarie_types::text`.** The seven helpers
  are gone: `core/src/truncate.rs` composes `char_prefix`/`byte_prefix`;
  `core/src/compaction.rs` uses `char_prefix`; `core/src/decisions.rs`,
  `llm/src/context_policy.rs` use `char_prefix`/`truncate_chars`;
  `decision/src/client.rs` uses `truncate_bytes`; `codemode/src/convert.rs`
  re-exports `truncate_chars as truncate`; `tui/session/blocks/subagent.rs`
  uses `truncate_display`. Behavior note: the three `truncate_*` functions fit
  the result, marker included, inside the budget (`decisions` and the decision
  client used to overrun it by one char / three bytes).
- **1.3 Tilde expansion consolidated in `config::paths`.**
  `expand_tilde_in(&str, Option<&Path>) -> PathBuf` and `expand_tilde(&str)`
  live in `crates/config/src/paths.rs` (tests in `paths/tests.rs`), re-exported
  through `shuvarie_core` (`pub use shuvarie_config::*`). The copies in
  `config/trusts.rs`, `core/permissions.rs` (`expand_home`/`expand_home_in`,
  removed), `core/catalog.rs`, `core/attachments.rs`, `tui/notify.rs`,
  `tui/app.rs::tab_path` and `tui/attach.rs::root_for` all call it. One rule
  everywhere: bare `~`, `~/…` and `~\…` expand; `~user/…` and everything else
  is kept as written (and so is everything when no home is known).
- **1.4 `crates/llm/src/prune.rs` folded into `context_policy.rs`.**
  `tool_outputs` and `PROTECTED_TOOLS` now live beside the compaction trigger
  and the output cap (the module docs describe all three policies); the prune
  tests moved into `context_policy/tests.rs`. `pub mod prune` is gone;
  `shuvarie_llm::prune_tool_outputs` and `crate::context_policy::tool_outputs`
  are the paths.

## Phase 2 — God-file splits (done)

- **2.1 `crates/config/src/lib.rs` 8,994 -> 93 lines.** Modules: `config.rs`,
  `layer.rs`, `paths.rs`, `permissions.rs`, `tools.rs`, `scenes.rs`, `themes.rs`
  (+ `themes/builtin.rs` for the palette consts), `prefs.rs`; tests split into
  per-module `*/tests.rs`; key-binding tests merged into `keys.rs`. Root is
  module list + re-exports + path constants.
- **2.2 KDL/section dedupe.** `config_kdl.rs`: `property<T: KdlProp>` generic
  replaces 4 loops; `property_bool`/`prop_bool` merged; `toggle_flag`/`switch_flag`
  share `flag_node_arg`; `reject_unknown_props` folded into `check_props`
  (`entry_error` gone); `single_positional_string` on `scalar_string`;
  `parse_headers`/`parse_headers_block`. `layer.rs`: `stack_all` (trait
  `StackLayer`), `merge_level_entries`, `set_from_levels<K: LevelKind>`;
  `paths.rs`: `load_dropin_dir<T: Dropin>`.
- **2.3 `crates/config/src/settings.rs`** 44 settings in one `settings_catalogue!`
  table generating the enum, `ALL`, and `section`/`label`/`description`/
  `restart_note`/`kind`/`get`/`set`; duplicated range block removed.
- **2.4 `crates/core/src/core_task.rs` 7,001 -> 126 lines.** Submodules: `state`,
  `prompts`, `stream_helpers`, `session_ops`, `ctx` (the old `impl CoreCtx`),
  `ops`, `run_loop`, `stream`, `persist`, `settings`, `budget`.
- **2.5 `crates/llm/src/provider.rs` 2,331 -> 498 lines.** `provider/{build,
  oauth,stream_map,tests}.rs`; `impl ProviderClient` split so build lives in
  `build.rs`.
- **2.6 `crates/db/src/store.rs` 2,068 -> 300 lines.** `store/{open,sessions,
  messages,tree,import,search,blobs,locks,tests}.rs`.
- **2.7 TUI tests/helpers extracted.** `app/tests.rs`, `session/chat/tests.rs` +
  `media_hits_tests.rs`, `session/tests.rs` + `compose_tests.rs`,
  `tui/terminal.rs` + `tui/tests.rs`.

## Phase 3 — TUI architecture (done)

- **3.7 Dead-code sweep.** Every `#[allow(dead_code)]` in `src/tui` removed.
  Deleted `ctrl_alt`/`ctrl_shift`/`ctrl_alt_shift`/`alt_shift` + tests,
  `Search::map_event` and `Activate`/`Deactivate`/`Clear` variants, `SyncState::error`,
  `theme::{section_block,panel_block,transparent_block,title_bar}`,
  `TextArea::{new,value,clear,set}`, `InputBuffer::is_empty`; removed *stale*
  allows from `theme::bg()` and `active_marker`; `sync_from::sources` -> `#[cfg(test)]`.
- **3.6 `Memo<K, V>`.** `src/tui/utils/memo.rs`. Converted `ReasoningBlock.est_cache`,
  `ToolBlock.est_cache`, `ToolBlock.body` (`CachedBody` gone), `FixedChunk.counts`.
  `MdCache.render` and `TurnCache` keep bespoke logic (multi-field invalidation).
- **3.3 Geometry leakage.** `popup.rs` owns `centered_rect` (single definition;
  the duplicates in `app.rs` and `add_provider.rs` are gone), `fullscreen_rect`,
  `dialog_rect`, `inner_list_height`, `list_height`. Each scrollable popup owns
  `POPUP_PERCENT`/`FIXED_ROWS` + `list_height(area)` used by both its `view` and
  `App::set_viewport`; the eight `*_list_height` helpers are gone. All 20
  importers point at `popup`.
- **3.1 Chat `RefCell` barrier removed.** All nine `RefCell` fields and ten
  `Cell` model fields are plain; only `search_matches: Cell<usize>` (a paint
  output counter) remains. Split into:
  - `Chat::layout(&mut self, area)` — records rect/width/viewport, invalidates on
    width change, materializes + caches via `cache_band`, reconciles scroll in a
    fixed-point loop (measuring changes heights -> total -> offset), evicts via
    free `evict_turns`;
  - `Chat::view(&self, frame, area, focused)` — read-only paint;
  - `Chat::layout_drawer` / `Chat::view_drawer` split the same way;
  - `SessionScreen::layout(&mut self, area)` + `page_layout() -> PageLayout`
    (shared with `view`), `drawer_rects`, `side_question_areas`;
    `SideQuestionPanel::layout`;
  - `App::layout(&mut self, area)`; `render_tui` calls `rat.autoresize()?`, then
    `let area: Rect = rat.size()?.into()`, then `app.layout(area)` before
    `rat.draw(|frame| app.view(frame, frame.area()))`.
  - Note: `ratatui::Terminal` has no public pre-draw `size()` that re-queries the
    backend; `rat.size()` is the way to get it before `draw`.
- **3.2 Overlay registry.** `src/tui/app/overlay.rs`: `overlay_registry!` table
  (25 entries) generates `enum Overlay` plus `App::route_overlay_key`,
  `route_overlay_paste`, `close_overlay_models`. Entry grammar:
  `Variant: model [(option|keep)] => AppMessageVariant [, key: |m| ...] [, paste: |t| ...];`
  `(option)` = `Option<T>` form; `(keep)` = left open by `close_overlay`
  (`Welcome`, `Screensaver`); `ConfirmQuit` maps its own messages. Gained a
  `MediaViewer::close()` to satisfy the table. Bug fixed: `close_overlay` now
  closes `scene_picker` and `media_view` (previously left open). Painter
  (`view_session_page`) and `set_viewport` stay in `app.rs` beside the models
  because paint order/z-order is hand-managed there. `open: bool` per model is
  still double-booked with `Overlay` (not addressed).
- **3.4 Single effect channel.** Three channels collapsed into returned `Vec`s:
  - `Chat::update -> Vec<ChatEffect>` (`Focus`, `CopySelection`, `OpenMedia`,
    `LoadMedia`), drained by `take_effects`; the four `take_pending_*` /
    `take_media_*` methods are gone;
  - `SessionScreen::update -> Vec<SessionEffect>`; `sync_compose` returns
    `Option<SessionEffect>`; `attach_picked`/`remove_attachment`/`move_attachment`
    return `Vec<SessionEffect>`; `deferred_effects` field and
    `take_deferred_effects` are gone; `apply_chat_effects` maps chat effects;
  - `App::update -> Vec<AppEffect>`; `pending_effects` + `take_pending_effects`
    are gone; `apply_to_tab` returns `Vec<AppEffect>`; `handle_session_effects`
    routes lists; `tui.rs::apply_msg` iterates the vec (notification order:
    session effects first, then the notice).
- **3.5 Shared list window + one text cursor.** `list::render_window(buf, area,
  entries, selected, offset, |entry, is_selected| ...)` adopted in `session/tree`,
  `command_menu`, `scene`, `theme_picker`, `todo`, `variant`, `history_search`,
  `session_picker`, `slash`, `attach`, `manage_attachments` (each was a
  hand-rolled `scroll_offset_for` + `.skip(offset).take(h)` + `List::new`).
  The last three hand-rolled text cursors now use `components::InputBuffer`:
  `session/search.rs` (`SearchPrompt.buffer`), `passphrase.rs` (masked, so it
  paints bullets from `value.chars().count()` + `cursor_char_index()`), and
  `settings.rs::TextEdit` (its `▏` marker is `value.insert(cursor, '▏')`, and
  `commit_edit` now `take()`s the edit instead of cloning it). `question.rs`'s
  `cursor` is an option-list index, not a text cursor — its text entry already
  used `InputBuffer`.
- **3.9 Scroll chords into `KeyMap`.** Six new `KeyAction` variants
  (`scroll-up`, `scroll-down`, `scroll-half-up`, `scroll-half-down`,
  `scroll-page-up`, `scroll-page-down`) with defaults `Ctrl+P`/`Ctrl+N`;
  `Ctrl+U`/`Alt+V`; `Ctrl+D`/`Ctrl+V`; `Ctrl+B`/`Ctrl+F` in
  `crates/config/src/keys.rs` (`ALL`, `name()`, `default_chords()`).
  `SessionScreen::scroll_key` routes them through `KeyMap` for the chat, the
  subagent drawer, and the search tooltip (prompt-history recall stays
  special-cased for `Ctrl+P`/`Ctrl+N`). `README.md`'s action list was updated
  with the six new actions.

### Findings that revised the plan

- **3.8 (`forward!` macro) removed from the plan.** Every pass-through arm in
  `App::update` maps a distinct effect enum to distinct app actions; a macro
  would only hide the effect matching.
- **3.1 needs a pre-frame layout pass**; `Chat::view` stays read-only and test
  `draw` helpers call `layout` before drawing.
- **3.2's painter and viewport dispatch stay hand-written**; z-order lives in
  `view_session_page`.

## Phase 4 — Tests, docs & tooling (done)

- **Test placement.** `crates/lsp/tests/e2e.rs` is the crate's integration test
  dir (the two child-process tests moved out of `src/manager.rs`). `mcp` keeps
  unit tests inline and the child-process e2e in `tests/stdio.rs`. `codemode`
  has three integration files — `doc.rs` (executes the dialect card's fenced
  snippets), `script.rs` (the engine: tools, limits, cancel, store),
  `rhai_semantics.rs` (see below).
- **`codemode/tests/spike.rs` → `rhai_semantics.rs`, trimmed 31 → 23 tests
  (1,344 → 1,080 lines).** What stays are the prose claims of the dialect card
  that `doc.rs` cannot execute (mutating vs value-returning methods, catch
  binding, map key literals, try-is-a-statement, sorted keys, …). What went were
  the eight engine-level tests already covered by `script.rs`/`spec.rs`
  (operation limit, console capture, exit value, parse-error positions, tool
  name mangling, static modules, serde round trip, cancel hook). The header now
  says which file covers what.
- **No e2e test can silently skip.** Both helper servers are now `[[bin]]`
  targets gated on a `test-util` feature (`crates/lsp`, `crates/mcp`), with a
  self dev-dependency enabling that feature for the package's own test builds
  and `autoexamples = false` so the file is not built twice. `cargo build` /
  `cargo install` do not ship them; `cargo test` builds them and the tests read
  `env!("CARGO_BIN_EXE_fake-lsp-server")` / `…mcp-test-server`. The old
  `target/debug/examples/…`-plus-`return` skip is gone. Verified: the mcp stdio
  test now actually spawns the server under `cargo test -p shuvarie-mcp --test
  stdio` (it used to pass in 0.00s having skipped).
- **`#[ignore]` removed.** The doc smoke harness is now
  `crates/doc/examples/real_tool_smoke.rs` (public `detect`/`to_markdown`,
  optional dir argument, non-zero exit on a failure). The GPG loopback harness
  needs `pub(crate)` internals, so it stays a unit test behind a new
  `shuvarie-core` `smoke` feature: `cargo test -p shuvarie-core --features smoke
  -- manual_gpg_loopback`. There are no `#[ignore]` tests left.
- **CI.** `lint.yml` now runs `cargo fmt --all --check`, `cargo clippy
  --workspace --all-targets --locked -- -D warnings` and `cargo test --workspace
  --locked -q`; `fmt.yml` is folded in and deleted. Linting all targets found a
  real lint in `crates/core/tests/core_task.rs` (a `MutexGuard` held across an
  `await`), fixed by scoping the guard.
- **Docs.** `.agents/skills/rig/` re-pointed at the vendored fork: the
  frontmatter, intro, crate-layout section and dependency snippet describe
  `riglite` 0.48.2 as one crate (`use riglite::…`) rather than upstream Rig
  0.46's `rig-core`/`rig-agent`/`rig-reqwest` split; `rig_core::`/`rig_agent::`
  paths became `riglite::`, registry paths became `vendor/riglite/src/`, and a
  banner records that the fork ships no proc-macro (no `#[rig_tool]`,
  `#[derive(ContextValue)]`, `#[derive(Embed)]` — tools are hand-written).
  `docs/designs/compaction.md` and `context-stability.md` dropped their stale
  `file.rs:123` references and point at moved modules (`core_task/`, `store/`).
  `CONTRIBUTING.md` no longer mentions `vendor-debug/` and explains that
  `CHANGELOG.md` is generated by `just changelog`. `docs/demo-spec.md` no longer
  says pre-0.1.0. New design docs: `permissions.md`, `config-layering.md`,
  `sessions-db.md`, `lsp.md`.
- **Flakes.** `office_convert`'s fixture script is retried on `ETXTBSY` (same
  race as the clipboard fixture — a sibling test's `fork()` holding the write
  fd); the reasoning slice test now holds `theme::lock_for_tests()` because it
  compares fg/bg colours against the process-wide palette.

## How to verify

```sh
cargo build
cargo test --workspace
cargo clippy --all-targets
cargo fmt --check
```

All four were green after Phase 2, 3 and 4: `cargo test --workspace --locked`
reports 2,726 passed, 0 failed, 0 ignored across the 13 crates (the `shuvarie`
binary alone runs 1,202). CI runs the stricter
`cargo clippy --workspace --all-targets --locked -- -D warnings`.
