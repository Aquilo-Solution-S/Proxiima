-- The catch-ups owners owe: one row for each write that stored a memory
-- through a route naming no space, such as a host's route while its embedding
-- provider is off, written in that write's own transaction. The embedding
-- drain reconciles the owner and deletes the rows it read once nothing is
-- left for them, so a memory whose write commits after a host's catch-up
-- sweep finished is still queued, and a row written after that read stays.
CREATE TABLE proxiima_core.embedding_catch_ups (
    catch_up_id uuid DEFAULT uuidv7() NOT NULL,
    owner_id uuid NOT NULL,
    CONSTRAINT embedding_catch_ups_pkey PRIMARY KEY (catch_up_id)
);

CREATE INDEX embedding_catch_ups_owner_idx
    ON proxiima_core.embedding_catch_ups
    USING btree (owner_id, catch_up_id);

ALTER TABLE proxiima_core.embedding_catch_ups ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.embedding_catch_ups FORCE ROW LEVEL SECURITY;

COMMENT ON TABLE proxiima_core.embedding_catch_ups IS 'Per-write catch-ups an owner owes: written by a write that stored a memory through a route naming no space, read and deleted by the embedding drain once it reconciled the owner.';
