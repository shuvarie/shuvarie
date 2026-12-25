# Worktree isolation

Git worktrees give each agent its own checkout of the same repository: its own
working tree, index, and `HEAD`, sharing the object store and refs. Shuvarie uses
them in two places:

1. **`--worktree <name>`** puts a whole agent (a TUI tab or a headless `run`) in
   a linked worktree instead of the main checkout.
2. **A subagent's `worktree: "fork"`** isolates one spawn from its caller and the
   other parallel spawns, then applies its changes back.

The main agent stays in the main worktree unless `--worktree` says otherwise; a
subagent shares its caller's workspace unless it asks for `fork`.

## Pieces

- `crates/core/src/worktree.rs`: repository discovery (`gix`), managed worktree
  creation/removal, snapshot commits, commit/diff/apply/diffstat helpers.
- `crates/core/src/permissions.rs`: `Permissions::rebase_to` recompiles the same
  rules against a worktree root; `Access::with_workspace_root` gives a forked
  subagent that scoped handle (same gate, grants, deny-cut, decisions).
- `crates/core/src/agents.rs`: the subagent factory prepares a fork (worktree,
  rebased access, worktree-scoped LSP manager, preamble note) and finalizes it
  (commit, apply to the caller, clean up or keep on conflict).
- `crates/llm/src/agent.rs`: `WorktreeMode` (`share` / `fork`), `SpawnRequest`,
  `PreparedSpawn` (tools + preamble suffix + finalizer), and the `worktree`
  parameter on the `subagent` tool.
- `src/cli.rs` / `src/spawn.rs` / `src/main.rs`: the global `--worktree <name>`
  flag and the project-root / agent-root split.
- `crates/db/src/model.rs`: `sessions.worktree` records where a session ran so a
  resume re-enters it.

## Where worktrees live

Managed checkouts sit under `<common-dir>/shuvarie/worktrees/<dir>`. Living
inside `.git` keeps them out of every search, ignore-aware walk, and
`git status` of the main checkout, and they disappear with the repository. The
directory component is the name sanitized for the filesystem; branch names keep
the full name.

- New CLI worktree: branch `shuvarie/<name>`, checked out **clean at `HEAD`**.
- Forked subagent: branch `shuvarie/subagent-<short-id>`, checked out at a
  **snapshot commit** of the caller's current state.

Discovery uses `gix::discover` (the same library the sidebar and unstaged guard
use). Mutation shells out to `git`: gix deliberately does not write
worktree-to-index additions, and `git worktree` / `git apply` already handle
filters, executable bits, symlinks, and hooks.

## Project root vs. agent root

A linked-worktree agent has two roots:

| Concern | Root |
| --- | --- |
| Trust lookup, config chain, `.shuvarie/` data, skills, custom commands, store, context files, user attachment paths | **project root** (the directory the user opened) |
| Permission rules base, tool relative paths, `run_shell` cwd, LSP workspace root, sidebar path/branch, unstaged-files guard and staging, `!` bash mode | **agent root** (the worktree checkout, mapped through the project's subdirectory prefix) |

`shuvarie_core::run` keeps its single-root behaviour; `run_in(project_root,
worktree, …)` is the two-root entry point the spawner calls. `CoreCtx` carries
both roots plus the worktree name. The permission rules are compiled against the
agent root, and `Permissions` keeps the config they were built from so
`rebase_to` can recompile the same relative rules against a fork's root.

If the project is rooted in a subdirectory of the repository, the worktree
checks out the whole repository and `agent_root = worktree_root + prefix`, so
relative paths look the same in both roots.

## Creating and resolving `--worktree <name>`

`worktree::ensure(project_root, name)` resolves, in order:

1. a worktree already managed at `<common-dir>/shuvarie/worktrees/<name>`;
2. a worktree whose branch is `<name>` or `shuvarie/<name>`;
3. a worktree whose checkout directory basename is `<name>`;
4. the main worktree itself (`main`, or its branch/directory name);
5. otherwise create: branch `shuvarie/<name>` at `HEAD`, clean checkout. An
   existing `shuvarie/<name>` branch that is not checked out is attached
   instead. An unborn repository (no commits) is a clear error.

Two different worktrees claiming the same name is an ambiguity error. A
non-repository or bare repository is an error for an explicit `--worktree`.

`--worktree` is a global clap flag, so it works before or after `run` and with
`WORK_DIR`. The flag does not delete the worktree on exit — it is the user's
checkout.

## Forking a subagent

`subagent` accepts `worktree: "share" | "fork"` (default `"share"`).

1. The factory snapshots the caller's **current** state — HEAD plus tracked
   changes, deletions, and untracked non-ignored files — using a temporary index
   (`git add -A`, `write-tree`, `commit-tree`), leaving the caller's index and
   working tree untouched. A clean tree reuses `HEAD` as the snapshot; an unborn
   repository gets a root snapshot commit. Ignored files are not copied.
2. It creates a linked worktree at the snapshot commit on
   `shuvarie/subagent-<id>`, then initializes submodules when `.gitmodules`
   exists (failure is a warning, not fatal).
3. The spawn gets a rebased `Access`, a fresh read cache, the shared file locks
   (keyed by absolute path, so different worktrees do not contend), and a
   worktree-scoped LSP manager rooted at the fork. Its preamble says where it
   works and that its changes will be applied back.
4. When the worker returns (success or failure), the finalizer commits every
   change in the fork and shuts the fork's LSP servers down:
   - **clean finish and changes**: diff `snapshot..HEAD`, apply it to the caller's
     working tree (`git apply --binary`, falling back to `--3way`), then remove
     the worktree and branch. The tool result ends with a note and diffstat.
   - **no changes**: remove the worktree and branch.
   - **worker failed**: keep the worktree and branch (changes committed) and say
     where; partial work is not applied.
   - **conflict or unapplicable patch**: keep the worktree and branch, report
     the path, branch, base and commit, and the diffstat. Nothing is silently
     lost and nothing overwrites the caller's own edits.
5. Because the fork starts at the snapshot commit, the patch contains only the
   subagent's changes — never the caller's earlier uncommitted work. The
   snapshot object lives in the shared object store, so the caller can apply or
   inspect the fork's commits directly.

## Sessions and resume

`sessions.worktree` stores the name a session ran under (`NULL` = main). A
resumed session (`-s <id>`, `-c`) re-enters its recorded worktree when no
`--worktree` flag is given; an explicit flag wins. If the recorded worktree
cannot be opened, the spawner emits a `ShellWarning` and falls back to the main
worktree. Each turn updates the session row to the worktree the core actually
runs in.

Headless `run` prints the worktree name and path on stderr at the end when it
did not run in the main checkout.

## TUI

A tab carries `root` (agent root), `project_root`, and `worktree`. Sidebar path
and branch, the branch watch, and the unstaged-files guard all use `root`, so
they point at the worktree; `/newtab` with no path and attachment resolution use
`project_root`. `TabOpened` carries all three so the tab is built without
re-resolving anything.

`/worktree [status | apply | <name>]` is the slash command:

- **`/worktree`** (or `/worktree status`): reports the active tab's worktree
  (name, agent root, branch, project root) in the status row.
- **`/worktree <name>`**: opens a new tab whose agent runs in that worktree
  (create-or-reuse, through the same spawner path as `--worktree`). The tab
  inherits the active tab's project root, not its worktree.
- **`/worktree apply`**: commits the worktree's pending changes and applies
  everything its branch has since it diverged from the main checkout's `HEAD`
  to the project root's working tree (`worktree::apply_to_main`). The diffstat
  is reported in the status row; conflicts surface as an error and leave the
  worktree committed for inspection. Refused in the main worktree.

## Testing

- `worktree::tests` (core): clean creation and reuse, branch naming, subdirectory
  mapping, non-repository rejection, main-worktree resolution, dirty snapshot
  fidelity (modified/deleted/untracked, ignored excluded), clean-tree snapshot
  reuse, unborn repositories, nested forks from a linked worktree, integration
  apply and conflict, removal.
- `agents::tests`: fork integration applies and removes; conflict keeps the
  worktree and branch; failed spawn keeps changes without applying; a fork whose
  subagent committed still applies; preamble names path and branch.
- `permissions::tests`: rebasing moves relative rules and relative path
  resolution to the worktree root.
- `spawn::tests`: a `--worktree` core uses the worktree as agent root while the
  project root stays the anchor for custom commands; a resumed session re-enters
  its recorded worktree; an unenterable recorded worktree falls back with a
  warning.
- `cli::tests`: `--worktree` is global and works before/after `run`.
- `store::tests`: session worktree recorded and updated.

## Known limitations

- **Session grant paths are absolute.** An "allow for this session" grant on a
  path under the project root does not cover the worktree copy; that ask is
  raised again inside the worktree.
- **Ignored files are not copied** into a worktree (git-worktree semantics), so
  a fork or CLI worktree does not get `.env`, `node_modules`, build caches, etc.
  Submodules are initialized; ignored files are not.
- **Cancelling a fork mid-run** drops the tool future before its finalizer runs,
  leaving the fork worktree and branch in place for manual inspection.
- **Switching sessions inside a running TUI** (the session picker) does not
  switch the core's worktree; the core's agent root is fixed at spawn. Resume
  through the CLI (`-s`/`-c`) or start a new tab for another worktree.
- **Cleanup of leftover worktrees** is manual (`git worktree remove` / `git
  branch -D`); there is no garbage-collection command yet.
