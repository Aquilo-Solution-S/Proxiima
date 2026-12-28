-- The words of every Goal version, in the shape of `proxiima_core.projection`,
-- so one search statement serves memories and Goals. The Goal's trigger
-- `goal_projection_sync` writes a row beside each version and the memory key's
-- cascade removes it.
--
-- A Goal names no language, so its words are analyzed in the database's own
-- configuration, those stored before this migration included.
CREATE TABLE proxiima_core.goal_projection (
    memory_id        uuid      NOT NULL
                     CONSTRAINT goal_projection_memory_id_fkey
                     REFERENCES proxiima_core.goal (t) ON DELETE CASCADE,
    schema_id        text      NOT NULL,
    owner_id         uuid      NOT NULL,
    search_tsv       tsvector  NOT NULL,
    tag              text[]    NOT NULL DEFAULT '{}',
    lexical_language regconfig NOT NULL DEFAULT proxiima_core.lexical_config()
                     CONSTRAINT goal_projection_lexical_language_fkey
                     REFERENCES proxiima_core.lexical_languages (config),
    CONSTRAINT goal_projection_pkey PRIMARY KEY (memory_id)
);

DO $adopt$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM proxiima_core.goal) THEN
        RETURN;
    END IF;
    EXECUTE $adopt_rows$
        INSERT INTO proxiima_core.goal_projection (memory_id, schema_id, owner_id, search_tsv)
        SELECT g.t, g.schema_id, g.owner_id,
               proxiima_core.lexical_tsv(proxiima_core.lexical_config(),
                   proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(g.title, ''), NULLIF(g.text, '')]))
          FROM proxiima_core.goal g
    $adopt_rows$;
END
$adopt$;

CREATE INDEX goal_projection_owner_tsv_gin
    ON proxiima_core.goal_projection USING gin (owner_id, search_tsv);
CREATE INDEX goal_projection_owner_tsv_gin_tag
    ON proxiima_core.goal_projection USING gin (owner_id, tag);
CREATE INDEX goal_projection_owner_schema_idx
    ON proxiima_core.goal_projection (owner_id, schema_id, memory_id DESC);

ALTER TABLE proxiima_core.goal_projection ENABLE ROW LEVEL SECURITY;
ALTER TABLE ONLY proxiima_core.goal_projection FORCE ROW LEVEL SECURITY;

COMMENT ON TABLE proxiima_core.goal_projection IS 'The search row of every Goal version, as proxiima_core.projection holds one for every memory. Written by the trigger goal_projection_sync alone; removed with its version.';
