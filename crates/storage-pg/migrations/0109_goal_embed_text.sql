-- A Goal is found by meaning as a memory is, so every version of it states the
-- text its vector is made from, as a memory's payload table does in its own
-- `embed_text`: the title, and under it the text where the Goal has one.
--
-- VIRTUAL, so it is computed when the embedding drain reads it and nothing is
-- stored twice. The index lets the reconcile walk one Owner's Goals in key
-- order, as `memory_owner_t_handle_idx` lets it walk that Owner's memories.
--
-- Additive: no row is rewritten. ALTER TABLE takes ACCESS EXCLUSIVE on `goal`
-- until the migration commits, so reads and writes of Goals wait for the index
-- build. On 200,000 invented Goals both steps took 0.1 s, and the index holds
-- 13 MB.
ALTER TABLE proxiima_core.goal
    ADD COLUMN embed_text text
        GENERATED ALWAYS AS (title || COALESCE(E'\n' || text, '')) VIRTUAL;

CREATE INDEX goal_owner_t_handle_idx
    ON proxiima_core.goal USING btree (owner_id, t, handle);
