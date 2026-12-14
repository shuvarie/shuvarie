-- Compaction stops rewriting the message tree: the session points at a
-- checkpoint row and at the first message the checkpoint keeps verbatim, and
-- the request view is rebuilt from those two pointers. Nothing is reparented and
-- no leaf moves, so undoing a compaction is a pointer write.
--
-- `prev_*` remembers the checkpoint before the newest one, which is what undo
-- restores when a session has been compacted more than once.
ALTER TABLE "sessions" ADD COLUMN "summary_id" INTEGER;
-- #[toasty::breakpoint]
ALTER TABLE "sessions" ADD COLUMN "summary_cut_id" INTEGER;
-- #[toasty::breakpoint]
ALTER TABLE "sessions" ADD COLUMN "prev_summary_id" INTEGER;
-- #[toasty::breakpoint]
ALTER TABLE "sessions" ADD COLUMN "prev_cut_id" INTEGER;
