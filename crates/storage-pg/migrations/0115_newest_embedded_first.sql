-- `Proxiima.Embeddings.settleClaim`. A claim takes the newest memory first, so
-- one just written does not wait for what an import or a new model queued. Its own
-- jobs stay in the order they were queued: the space that searches read goes
-- before the next one. Deferred jobs come after all others, the longest deferred
-- first. Building the index reads the queue once, the failed jobs it keeps
-- included, while its writers wait.
DROP INDEX proxiima_core.embedding_jobs_pending_claim_idx;

CREATE INDEX embedding_jobs_pending_claim_idx
    ON proxiima_core.embedding_jobs
    USING btree (retry_position NULLS FIRST, entity_id DESC, job_id)
    WHERE (status = 'pending'::proxiima_core.embedding_job_status);
