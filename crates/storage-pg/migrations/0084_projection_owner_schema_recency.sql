-- Each lexical recency window reads one owner/schema range in newest-first
-- order. An absent pair ends at the index lookup as well.
CREATE INDEX IF NOT EXISTS projection_owner_schema_t_idx ON proxiima_core.projection (owner_id, schema_id, memory_id DESC);
