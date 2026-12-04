-- Reuse an ordered owner/schema range on an existing projection.
DO $recency_index$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_catalog.pg_index i
        JOIN pg_catalog.pg_class idx ON idx.oid = i.indexrelid
        JOIN pg_catalog.pg_am am ON am.oid = idx.relam
        WHERE i.indrelid = 'proxiima_core.projection'::regclass AND i.indisvalid AND i.indpred IS NULL
          AND am.amname = 'btree' AND i.indnkeyatts >= 3
          -- Forward or backward scan with default NULL ordering.
          AND i.indoption[0:2] IN (ARRAY[0,0,3]::smallint[], ARRAY[3,3,0]::smallint[])
          AND ARRAY(
              SELECT a.attname::text
              FROM generate_series(0, 2) pos
              JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[pos]
              JOIN pg_catalog.pg_opclass op ON op.oid = i.indclass[pos]
              WHERE op.opcdefault AND i.indcollation[pos] = a.attcollation
              ORDER BY pos
          ) = ARRAY['owner_id', 'schema_id', 'memory_id']
    ) THEN
        CREATE INDEX ON proxiima_core.projection (owner_id, schema_id, memory_id DESC);
    END IF;
END
$recency_index$;
