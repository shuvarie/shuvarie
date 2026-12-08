CREATE TABLE "workspaces" (
    "id" BLOB NOT NULL,
    "path" TEXT NOT NULL,
    "name" TEXT NOT NULL,
    "created_at" TEXT NOT NULL,
    "last_used_at" TEXT NOT NULL,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_workspaces_by_path" ON "workspaces" ("path");
-- #[toasty::breakpoint]
-- The one table that changes shape: `sessions` becomes `channels` with a
-- readable name, a workspace column, a kind enum and an approval policy. Rows are
-- copied, so the data survives; names are left empty for the store's backfill
-- (they are derived from each id, which SQL cannot do) and `workspace_id` 0…0 is
-- the unclaimed workspace, replaced by the legacy `session-dir.kdl` adoption.
CREATE TABLE "channels" (
    "id" BLOB NOT NULL,
    "name" TEXT NOT NULL,
    "title" TEXT NOT NULL,
    "workspace_id" BLOB NOT NULL,
    "parent_id" BLOB,
    "kind" TEXT NOT NULL CHECK ("kind" IN ('root', 'worker')),
    "approval" TEXT NOT NULL CHECK ("approval" IN ('ask', 'allow', 'deny')),
    "provider" TEXT,
    "model" TEXT,
    "scene" TEXT,
    "leaf_id" INTEGER,
    "created_at" TEXT NOT NULL,
    "updated_at" TEXT NOT NULL,
    "last_active_at" TEXT NOT NULL,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_channels_by_name" ON "channels" ("name");
-- #[toasty::breakpoint]
CREATE INDEX "index_channels_by_workspace_id" ON "channels" ("workspace_id");
-- #[toasty::breakpoint]
CREATE INDEX "index_channels_by_parent_id" ON "channels" ("parent_id");
-- #[toasty::breakpoint]
INSERT INTO "channels" (
    "id", "name", "title", "workspace_id", "parent_id", "kind", "approval",
    "provider", "model", "scene", "leaf_id", "created_at", "updated_at",
    "last_active_at"
)
SELECT
    "id", '', "title", X'00000000000000000000000000000000', "parent_id",
    -- `sessions.session_type` was ('main', 'worker'); `channels.kind` is
    -- ('root', 'worker'). The rename needs the value mapped, not just the column.
    CASE "session_type" WHEN 'main' THEN 'root' ELSE 'worker' END,
    'ask', "provider", "model", "scene", "leaf_id", "created_at", "updated_at",
    "updated_at"
FROM "sessions";
-- #[toasty::breakpoint]
-- A view row per channel for the local client: the scroll that used to be
-- per-session now belongs to whoever is looking. Position preserves the old
-- most-recent-first listing.
CREATE TABLE "channel_views" (
    "channel_id" BLOB NOT NULL,
    "client_id" TEXT NOT NULL,
    "position" INTEGER NOT NULL,
    "scroll_sticky" BOOLEAN NOT NULL,
    "scroll_turn" INTEGER,
    "scroll_row" INTEGER,
    PRIMARY KEY ("channel_id", "client_id")
);
-- #[toasty::breakpoint]
INSERT INTO "channel_views" (
    "channel_id", "client_id", "position", "scroll_sticky", "scroll_turn", "scroll_row"
)
SELECT
    "id", 'local', 0, "scroll_sticky", "scroll_turn", "scroll_row"
FROM "sessions";
-- #[toasty::breakpoint]
DROP TABLE "sessions";
-- #[toasty::breakpoint]
-- Locks are ephemeral (a 30 s heartbeat), so the old table is simply dropped
-- rather than carried over; the current one is created on open.
DROP TABLE IF EXISTS "session_locks";
-- #[toasty::breakpoint]
ALTER TABLE "messages" RENAME COLUMN "session_id" TO "channel_id";
-- #[toasty::breakpoint]
DROP INDEX "index_messages_by_session_id";
-- #[toasty::breakpoint]
CREATE INDEX "index_messages_by_channel_id" ON "messages" ("channel_id");
-- #[toasty::breakpoint]
ALTER TABLE "tool_calls" RENAME COLUMN "session_id" TO "channel_id";
-- #[toasty::breakpoint]
DROP INDEX "index_tool_calls_by_session_id";
-- #[toasty::breakpoint]
CREATE INDEX "index_tool_calls_by_channel_id" ON "tool_calls" ("channel_id");
-- #[toasty::breakpoint]
ALTER TABLE "message_embeddings" RENAME COLUMN "session_id" TO "channel_id";
-- #[toasty::breakpoint]
DROP INDEX "index_message_embeddings_by_session_id";
-- #[toasty::breakpoint]
CREATE INDEX "index_message_embeddings_by_channel_id" ON "message_embeddings" ("channel_id");
-- #[toasty::breakpoint]
ALTER TABLE "message_attachments" RENAME COLUMN "session_id" TO "channel_id";
-- #[toasty::breakpoint]
DROP INDEX "index_message_attachments_by_session_id";
-- #[toasty::breakpoint]
CREATE INDEX "index_message_attachments_by_channel_id" ON "message_attachments" ("channel_id");
