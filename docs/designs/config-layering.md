# Config layering

Configuration is a chain of KDL files merged into one `Config`. The schema and
the merge live in `shuvarie-config`, which depends on nothing but `dirs`, `kdl`
and `thiserror` — the TUI, the core task and the CLI all read the same `Config`.

## Where it lives

- `crates/config/src/config.rs`: the root `Config` struct and its load/save
  chain (`load`, `load_trusted`, `load_chain`, `load_scenes`, `load_themes`).
- `crates/config/src/layer.rs`: parsing one file into a `ConfigLayer` (the
  `Config` plus the top-level section names the file actually defines) and
  merging a chain of them.
- `crates/config/src/config_kdl.rs`: the KDL ⇄ `Config` mapping, one parser and
  one writer per section, with `kdl_util.rs` for shared helpers (error spans,
  property readers).
- `crates/config/src/paths.rs`: where the files are (`config_dir`,
  `data_dir`, `state_dir`, the `scene.d`/`themes.d` drop-in dirs, tilde
  expansion).
- `crates/config/src/{permissions,scenes,themes,tools,prefs,settings,keys}.rs`:
  the per-section schema.
- `crates/config/src/trusts.rs`: which workspace-local files may be read at all.
- `crates/config/src/settings.rs`: the `/settings` catalogue — one table
  (`settings_catalogue!`) declaring every editable field's section, label,
  description, kind, reader and writer.

## The chain

Low to high priority:

1. the **global** file, `<config_dir>/config.kdl`;
2. the **workspace** file(s), `<workspace>/<WORKSPACE_DIR_NAME>/*.kdl` — only
   when the workspace grants the `configs` trust category;
3. an explicit **`--config` file**, which replaces the whole chain (and moves
   the drop-in dirs next to it).

`load_chain` reads what exists, in that order, and merges each layer into the
previous result, highest-priority last (see `merge_layer`):

- A **section the file defines wins wholesale** over lower layers, so setting
  one field of `ui { … }` in a workspace file resets the section's other fields
  to their defaults. That is deliberate: a local file is the user saying "this
  is the section I want here", not a patch.
- Exceptions that merge per key so a local file can add without shadowing:
  `lsp.servers`, `registries`, `keys` (per action).
- `permissions`, `scenes`, `themes`, `decisions` and `ranking` are not merged
  in that pass at all — they are *stacked* afterwards by `stack_permissions` /
  `stack_scenes` / `stack_themes` / `stack_decisions`: rule lists keep every
  layer's entries in chain order (the highest-priority rules match first), while
  scalar settings such as a default or a top-level verb come from the highest
  layer that sets them. The built-in rules sit at the deepest end.

The runtime scene and theme sets are resolved separately from the save-faithful
merge: `scene_sources` / `theme_sources` fold the chain's files *and* their
drop-in directories level by level (global level, local level), and a name
defined twice at one level is a **conflict** — the entry is dropped and a
warning names both defining files. That way a stale `.shuvarie/scene.d/foo.kdl`
can never silently shadow the global one; the conflict is shown instead.

## Trust

A workspace file is code: it can point `shell` at another binary, allow tool
calls, or choose a converter program. So the workspace layer is read only when
the user has granted the `configs` trust category for that workspace
(`trusts.kdl`, `shuvarie-config::trusts`), or when the file was named
explicitly with `--config`. Absent the grant the global file is the whole
chain, and the workspace dir is not even read.

## Writing back

`Config::save` writes one layer as KDL, omitting every field equal to its
default (a file that exists says what it changes). A value equal to a setting's
default is sent from `/settings` as a *reset* rather than an explicit default,
so the field is removed from the layer instead of being pinned to the default.

## Invariants

- Parsing never panics on hostile input: a KDL error carries a span (byte →
  char column) and the section that failed.
- A section absent from every layer keeps the struct's `Default`.
- Workspace-local files need the `configs` trust grant (or `--config`) to be
  read.
- One section table in `settings.rs` drives the `/settings` overlay for both
  scopes; adding a field there is what makes it editable.
