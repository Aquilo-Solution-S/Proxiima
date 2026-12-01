-- A `core/upload-v1` Fact gets a sidecar of its own, so its file name is
-- searchable: the projection reads the name from `filename`, in the upload's
-- own transaction.
--
-- The uploads a store already holds are adopted below. Each gets its sidecar
-- row and the stamp that names it, so every read of it keeps working, and a
-- search row, so it is found by name like a new one.

CREATE TABLE proxiima_core.upload_v1 (
    t uuid NOT NULL,
    filename text NOT NULL,
    mime text NOT NULL,
    byte_len bigint NOT NULL,
    content_hash text NOT NULL,
    CONSTRAINT upload_v1_pkey PRIMARY KEY (t),
    CONSTRAINT upload_v1_t_fkey FOREIGN KEY (t) REFERENCES proxiima_core.memory(t)
);

CREATE INDEX upload_v1_substring_trgm ON proxiima_core.upload_v1 USING gin (lower(proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(filename, ''::text)])) public.gin_trgm_ops);

-- The surface row is written with row security off for the table's owner: a
-- fresh store has its policies only after the definitions pass that follows
-- the migrations, and forced security would refuse the row until then.
ALTER TABLE proxiima_core.spiice_surface NO FORCE ROW LEVEL SECURITY;
INSERT INTO proxiima_core.spiice_surface (table_name, spiice_id) VALUES
    ('proxiima_core.upload_v1', 'core');
ALTER TABLE ONLY proxiima_core.spiice_surface FORCE ROW LEVEL SECURITY;

-- Adoption, before row security goes on the new table: its policies come with
-- the definitions pass after the migrations, and forced security would refuse
-- the rows until then.
--
-- A fresh store holds no upload, and has no trigger or definition yet for the
-- statements below to name, so they run only when there is one.
--
-- The stamp comes first: the sidecar's insert trigger refuses a row its memory
-- does not declare. `sidecar_tables` is append-only for everyone else, so this
-- one statement runs with that guard off.
--
-- The sidecar values are the ones the upload Fact recorded: the name and type
-- of the first completed upload of its blob, and the blob's hash. A forgotten
-- upload has lost its upload row with its blob, and gets an empty name and the
-- generic type: its name is gone and stays gone.
--
-- The search rows are written as an upload writes its own (`simple`, so the
-- name matches as typed).
DO $adopt$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM proxiima_core.memory WHERE schema_id = 'core/upload-v1') THEN
        RETURN;
    END IF;
    EXECUTE 'ALTER TABLE proxiima_core.memory DISABLE TRIGGER memory_append_only';
    UPDATE proxiima_core.memory
       SET sidecar_tables = array_append(sidecar_tables, 'proxiima_core.upload_v1')
     WHERE schema_id = 'core/upload-v1'
       AND NOT ('proxiima_core.upload_v1' = ANY (sidecar_tables));
    EXECUTE 'ALTER TABLE proxiima_core.memory ENABLE TRIGGER memory_append_only';

    INSERT INTO proxiima_core.upload_v1 (t, filename, mime, byte_len, content_hash)
    SELECT m.t,
           COALESCE(u.filename, ''),
           COALESCE(u.mime, 'application/octet-stream'),
           COALESCE(u.expected_byte_len, 0),
           COALESCE(encode(b.content_hash, 'hex'), '')
      FROM proxiima_core.memory m
      LEFT JOIN proxiima_core.blob b ON b.blob_id = m.blob_id
      LEFT JOIN LATERAL (
            SELECT first_upload.filename, first_upload.mime, first_upload.expected_byte_len
              FROM proxiima_core.blob_uploads first_upload
             WHERE first_upload.blob_id = m.blob_id
               AND first_upload.owner_id = m.owner_id
               AND first_upload.status = 'completed'
             ORDER BY first_upload.completed_at NULLS LAST, first_upload.upload_id
             LIMIT 1
           ) u ON true
     WHERE m.schema_id = 'core/upload-v1';

    EXECUTE $adopt_rows$
        INSERT INTO proxiima_core.projection
               (memory_id, schema_id, owner_id, search_tsv, tag, lexical_language)
        SELECT c.t, 'core/upload-v1', m.owner_id,
               proxiima_core.lexical_tsv('simple'::regconfig,
                   proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(c.filename, '')])),
               '{}'::text[], 'simple'::regconfig
          FROM proxiima_core.upload_v1 c
          JOIN proxiima_core.memory m ON m.t = c.t
         WHERE c.filename <> '' AND m.forgotten_at IS NULL
    $adopt_rows$;
END
$adopt$;

ALTER TABLE proxiima_core.upload_v1 ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.upload_v1 FORCE ROW LEVEL SECURITY;
