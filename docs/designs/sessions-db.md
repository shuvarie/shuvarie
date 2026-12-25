# Sessions and the store

Sessions live in SQLite (Turso, in-process, through Toasty). The store is the
single source of truth for the conversation tree, tool records, embeddings and
attachment blobs; the TUI only ever holds a view of it, rebuilt on load and
fork.

## Where it lives

- `crates/db/src/model.rs`: the Toasty models. `Session`, `Message` (a tree
  node: `parent_id`, `seq`, `role`, content, reasoning and text segments,
  interrupted flag, usage columns, `request_json`, attribution, duration),
  `ToolCall`, `MessageEmbedding`, `MessageAttachment`, `AttachmentBlob`.
- `crates/db/src/store.rs` + `crates/db/src/store/*.rs`: the `Store` API, split
  by concern — `open` (paths, drivers, WAL recovery), `sessions`, `messages`,
  `tree` (active leaf, branches), `import`, `search` (FTS + semantic),
  `blobs`, `locks`.
- `crates/db/src/session_file.rs`: the `SessionFile` interchange format
  (versioned JSON snapshot for `--export-session` / `--import-session`).
- `crates/db/toasty/`: migrations, snapshots and `history.toml`. The schema is
  the model file; `toasty -p shuvarie-db migrate generate` produces the SQL,
  and `toasty::embed_migrations!()` compiles the set into the binary so the
  store migrates itself on open.
- `crates/db/src/dir_map.rs`: the per-data-dir map from workspace directory to
  its sessions, used when the global store is on.

## Where the database is

`db { global-store }` picks between two layouts:

- **off (default):** one database per workspace, `<workspace>/.shuvarie/data.db`
  (a `.gitignore` with `*` is written next to it so it never enters the
  repository).
- **on:** one database for the whole machine,
  `<data_dir>/data.db`, with `SessionDirMap` recording which workspace each
  session belongs to so tabs in different workspaces do not see each other's
  sessions. Opening the global store purges sessions no workspace claims, so a
  workspace opens it once and clones the handle.

`Store: Clone` shares the connection; open one per workspace, do not reopen.

## The conversation is a tree

A message has a `parent_id`; the session has an `active_leaf`. Linear chat is
the degenerate case. Forking copies nothing: a new session (or a moved leaf)
makes the tree branch, and every read walks from the leaf back up. Deleting a
branch is an unlink of the leaf, not a destructive edit of the messages —
which is what makes `/tree` navigation and fork-without-loss possible. The
same tree carries the compaction checkpoints (`summary` rows plus the session's
compaction pointers) and subagent transcripts.

Each assistant row stores its reasoning segments and text segments as JSON
columns rather than one rendered string, so a later view can re-render from the
structure (reasoning collapsed, tool blocks expanded) instead of reparsing
markdown. `request_json` is the turn's last main-stream request usage, kept
apart from the summed turn columns so the context-pressure display and the
cache metrics are exact.

## Blobs and search

Attachment bytes are content-addressed: one `AttachmentBlob` row per sha256, and
one `MessageAttachment` row per (message, attachment) carrying only metadata plus
the blob hash. Re-sending the same image three times stores it once;
`Store::attach_message_content` verifies the hash before writing, and a
missing blob degrades to a metadata-only attachment rather than an error (the
renderer then shows a content-unavailable note).

`MessageEmbedding` backs the semantic half of session search; the FTS index is
maintained by Turso. The FTS index is not in the Toasty model schema (Toasty
cannot express `USING fts`), so it lives in its own migration and survives
migration regeneration only if that migration is kept: it uses the `ngram`
tokenizer (`min_gram = 1`, `max_gram = 3`) so history search matches prefixes
and substrings while the user types, not just whole words. `Store::search_messages`
queries the index in the shape its pattern expects (no join in the ranked
query) and then resolves the ranked ids to message rows and session titles;
the caller merges the FTS hits with the semantic ones.

## Locks

Several processes may share a database (a TUI, a CLI run, a second tab's core).
`session_locks` holds a `(session_id, client_id, beat)` row: a session is
claimed with a lease (`SESSION_LOCK_TTL_MS`), refreshed by a heartbeat
(`SESSION_LOCK_HEARTBEAT_MS`), and another process may take it over once the
beat is stale. The UI shows a session locked by another process as in use and
refuses to fork or reset it there.

## Invariants

- Every schema change is a migration in `crates/db/toasty/` committed with its
  snapshot and `history.toml`; the app applies the embedded set on open.
- The store is the source of truth: a turn's partial output is persisted as an
  interrupted message before any retry, so a resume never loses what was
  already said.
- Blob content is keyed by its sha256 and verified on write.
- A fork or a branch delete never rewrites message rows.
