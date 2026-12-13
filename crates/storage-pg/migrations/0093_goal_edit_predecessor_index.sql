-- The foreign key from a Goal edit's declaration to its predecessor is checked
-- whenever a Goal row is deleted (a schema evolution's removal, an owner's
-- erase) by a query on exactly these three columns, with no mention of
-- `edit_request`. PostgreSQL uses a partial index only for a query that
-- implies its predicate, so the `WHERE edit_request` index of 0091 could not
-- serve the check and every such delete scanned the declaration table. A
-- predicate on `prior_goal_t` is implied by the check's equality on it.
--
-- The migration runs in one transaction, where CREATE INDEX CONCURRENTLY is
-- unavailable, so the build is a plain one like 0083's and 0086's. It comes
-- first: it blocks writes to the table for the build, and the DROP's exclusive
-- lock, which a transaction keeps until it commits, then covers no build.
CREATE INDEX goal_replay_declaration_prior_idx
    ON proxiima_core.goal_replay_declaration (prior_goal_t, prior_handle, owner_id)
 WHERE prior_goal_t IS NOT NULL;
DROP INDEX proxiima_core.goal_replay_declaration_prior_t_idx;
