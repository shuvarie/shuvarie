DROP INDEX IF EXISTS "index_messages_fts";
-- #[toasty::breakpoint]
CREATE INDEX "index_messages_fts" ON "messages" USING fts ("content") WITH (tokenizer = 'ngram', min_gram = 1, max_gram = 3);
