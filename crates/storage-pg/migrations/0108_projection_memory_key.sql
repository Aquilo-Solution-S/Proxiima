-- A memory has one schema, so the memory alone is the key of its projection
-- row. With the schema as the key's second column the planner answers a search
-- for a common word by reading the whole key, over every owner's rows, for the
-- schemas asked for; the index on owner and schema serves that condition.
--
-- A row filed under another schema than its memory's, which no write makes
-- today, would hold the one place or stand beside the right row, so it goes. The
-- integrity check counts the memories without a search row, as before.
--
-- ALTER TABLE takes ACCESS EXCLUSIVE until the transaction commits, so searches
-- and writes wait. On 500,000 invented rows both steps took 0.5 s, and the key
-- fell from 40 to 15 MB.
DO $memory_key$
DECLARE
    wide_key name;
BEGIN
    SELECT conname INTO wide_key FROM pg_catalog.pg_constraint
     WHERE conrelid = 'proxiima_core.projection'::regclass AND contype = 'p'
       AND cardinality(conkey) > 1;
    IF wide_key IS NOT NULL THEN
        DELETE FROM proxiima_core.projection misfiled
         USING proxiima_core.memory m
         WHERE m.t = misfiled.memory_id AND m.schema_id <> misfiled.schema_id;
        EXECUTE format('ALTER TABLE proxiima_core.projection DROP CONSTRAINT %I, ADD PRIMARY KEY (memory_id)', wide_key);
    END IF;
END
$memory_key$;
