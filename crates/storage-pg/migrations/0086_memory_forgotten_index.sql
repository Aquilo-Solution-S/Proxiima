-- Retracted-grounds queries probe forgotten admissions readable by the caller
-- before scanning derived heads through the partial kind indexes on memory_head.
-- Most admissions are live, so this partial index adds no overhead to live rows
-- and includes the columns evaluated by memory's row-security policy.
CREATE INDEX memory_forgotten_owner_t_idx
    ON proxiima_core.memory (owner_id, t)
    INCLUDE (kind, schema_id)
    WHERE forgotten_at IS NOT NULL;
