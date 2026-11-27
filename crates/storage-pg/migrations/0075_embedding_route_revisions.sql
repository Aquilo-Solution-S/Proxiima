-- Durable per-owner embedding route revision floors and purge epochs.
-- min_revision is the lowest route revision a write may queue under, or a
-- vector-search continuation may resume under: a model move's write fence and
-- purge raise it, and so does a write admitted at a higher revision; nothing
-- lowers it, so it holds across restarts and every replica sharing the store.
-- It is NULL until a revision sets it. purge_epoch counts the purge batches
-- that deleted the owner's vectors or heads, so a vector-search cursor minted
-- before a purge never resumes, even once the owner is embedded in the purged
-- space anew. retired_model_ids and retired_dims pair up, element by element,
-- the spaces outside a purge's route that still held the owner's jobs or
-- heads after its last batch, less those a later fence or admitted write
-- routed again: a claim the purge kept settles there, and a schema evolution
-- queues no successor in them.
CREATE TABLE proxiima_core.embedding_route_revisions (
    owner_id uuid NOT NULL,
    min_revision bigint,
    purge_epoch bigint DEFAULT 0 NOT NULL,
    retired_model_ids text[] DEFAULT '{}'::text[] NOT NULL,
    retired_dims smallint[] DEFAULT '{}'::smallint[] NOT NULL,
    CONSTRAINT embedding_route_revisions_pkey PRIMARY KEY (owner_id),
    CONSTRAINT embedding_route_revisions_min_revision_chk CHECK (min_revision IS NULL OR min_revision >= 0),
    CONSTRAINT embedding_route_revisions_purge_epoch_chk CHECK (purge_epoch >= 0),
    CONSTRAINT embedding_route_revisions_retired_spaces_chk CHECK (cardinality(retired_model_ids) = cardinality(retired_dims))
);

ALTER TABLE proxiima_core.embedding_route_revisions ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.embedding_route_revisions FORCE ROW LEVEL SECURITY;

COMMENT ON TABLE proxiima_core.embedding_route_revisions IS 'Per-owner monotonic minimum embedding route revision and purge epoch: the revision is raised by the write fence, the revision-guarded purge and any write admitted above it, and read by every write and vector read; the epoch counts purges that deleted vectors or heads and is read by every vector-search continuation; the retired spaces are written by a purge, a fence and a write admitted at the minimum that routes one again, and read by schema evolution. Like proxiima_core.owners it outlives whole-owner erase, so neither ever drops.';
