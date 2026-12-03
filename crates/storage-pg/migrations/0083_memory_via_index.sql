-- A host reads the memories one of its operations wrote by their writing way:
-- every memory whose `via` is one of a set of sessions. Without an index that
-- read scans every memory. Most memories carry no `via` (a person's own
-- hands), so the index holds only the rows that do.
CREATE INDEX memory_via_idx ON proxiima_core.memory (via) WHERE via IS NOT NULL;
