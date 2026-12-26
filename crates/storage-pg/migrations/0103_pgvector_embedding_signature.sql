-- Two changes to how vectors are searched, in the one rewrite the first needs.
--
-- signature holds one bit per component of a chunk's vector, set where the
-- component is positive. A search ranks an owner's memories by how many bits
-- differ from the query's before it reads any full vector. Postgres computes
-- the column, so it always follows vec.
--
-- The HNSW graphs of the widths up to 1536 hold their vectors at half
-- precision, as those of 2048 and 3072 already do. Recall stays the same, and
-- the graph shrinks to about 0.6 of its size at 384 dimensions, half at 768 and
-- 1536, and a third at 1024, by how many vectors fit a page. vec keeps full
-- precision, and scores come from it.
--
-- Adding a stored generated column rewrites proxiima_core.embeddings and
-- rebuilds its indexes under an ACCESS EXCLUSIVE lock, so the replaced graphs
-- are dropped before it and built once after it. The builds take
-- maintenance_work_mem and max_parallel_maintenance_workers from the migrating
-- role.
DROP INDEX proxiima_core.embeddings_hnsw_d384,
           proxiima_core.embeddings_hnsw_d768,
           proxiima_core.embeddings_hnsw_d1024,
           proxiima_core.embeddings_hnsw_d1536;

ALTER TABLE proxiima_core.embeddings
    ADD COLUMN signature bit varying NOT NULL
    GENERATED ALWAYS AS (public.binary_quantize(vec)) STORED;

CREATE INDEX embeddings_hnsw_d384 ON proxiima_core.embeddings USING hnsw (((vec)::public.halfvec(384)) public.halfvec_cosine_ops) WHERE (dim = 384);

CREATE INDEX embeddings_hnsw_d768 ON proxiima_core.embeddings USING hnsw (((vec)::public.halfvec(768)) public.halfvec_cosine_ops) WHERE (dim = 768);

CREATE INDEX embeddings_hnsw_d1024 ON proxiima_core.embeddings USING hnsw (((vec)::public.halfvec(1024)) public.halfvec_cosine_ops) WHERE (dim = 1024);

CREATE INDEX embeddings_hnsw_d1536 ON proxiima_core.embeddings USING hnsw (((vec)::public.halfvec(1536)) public.halfvec_cosine_ops) WHERE (dim = 1536);
