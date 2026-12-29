-- The listing of what was forgotten reads one space at a time, last forgotten
-- first. The new index of memory also answers the probe that the one of
-- 0086 was made for, so it takes its place. Most rows are live, so these indexes
-- stay small and a write of a live row does not touch them. Building them reads
-- each table once while its writers wait.
CREATE INDEX memory_forgotten_recent_idx
    ON proxiima_core.memory (owner_id, forgotten_at DESC, t DESC)
    INCLUDE (kind, schema_id)
    WHERE forgotten_at IS NOT NULL;
DROP INDEX proxiima_core.memory_forgotten_owner_t_idx;
CREATE INDEX goal_head_forgotten_recent_idx
    ON proxiima_core.goal_head (owner_id, forgotten_at DESC, handle DESC)
    WHERE forgotten_at IS NOT NULL;
