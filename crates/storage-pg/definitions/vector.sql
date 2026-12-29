-- Vector candidate functions of a store that keeps its vectors in pgvector.
-- Applied by the definitions pass only for that store kind, after functions.sql
-- (generated: vector_index.rs). A store with a host vector index never applies
-- this file and needs no `vector` extension.

DO $install_candidate$
DECLARE original_role name := current_user;
BEGIN
GRANT USAGE, CREATE ON SCHEMA proxiima_core TO proxiima_search;
GRANT SELECT ON proxiima_core.embeddings, proxiima_core.embedding_heads, proxiima_core.memory TO proxiima_search;
PERFORM proxiima_core.install_reader_policy('proxiima_core.embeddings', 'proxiima_search_candidates', 'proxiima_search');
PERFORM proxiima_core.install_reader_policy('proxiima_core.embedding_heads', 'proxiima_search_candidates', 'proxiima_search');
SET LOCAL ROLE proxiima_search;
EXECUTE $generated_function$DROP FUNCTION IF EXISTS proxiima_core.vector_candidates_d384(uuid[], text, public.vector, bigint), proxiima_core.vector_candidates_d384(uuid[], text, public.vector, bigint, boolean), proxiima_core.vector_candidates_d384(uuid[], text, public.vector, bigint, boolean, text[], text);
                 CREATE OR REPLACE FUNCTION proxiima_core.vector_candidates_d384(uuid[], text, public.vector, bigint, boolean,
                   text[] DEFAULT NULL, text DEFAULT NULL,
                   uuid DEFAULT NULL, uuid DEFAULT NULL,
                   timestamptz DEFAULT NULL, timestamptz DEFAULT NULL,
                   text[] DEFAULT NULL, boolean DEFAULT false)
                 RETURNS TABLE(memory_id uuid, similarity_score real)
                 LANGUAGE plpgsql STABLE SECURITY DEFINER
                 SET search_path = pg_catalog, pg_temp
                 SET plan_cache_mode = force_custom_plan
                 AS $body$
DECLARE
    target bigint := LEAST(GREATEST($4, 0), 1000);
    chunk_window bigint := GREATEST(target, 1);
    candidate_ids uuid[] := '{}'::uuid[];
    scanned_ids uuid[];
    fetched bigint;
    exact_budget bigint;
    owned bigint;
    walks boolean;
    gathers_first boolean;
    tagged uuid[];
    tagged_sql text;
    sorts text := current_setting('enable_sort');
    signature_window bigint := GREATEST(target * 4, 800);
    fours bit varying;
    twos bit varying;
    ones bit varying;
    ranked_ids uuid[];
    distances float8[];
    ranked bigint;
    scored bigint := 0;
    reach bigint;
    held_ids uuid[] := '{}'::uuid[];
    held_versions integer[];
    held_scores real[];
    far bigint;
    best_ids uuid[];
    best_scores real[];
BEGIN
    IF $7 = 'goal' THEN
        PERFORM proxiima_core.assert_goal_search_scope($1);
    ELSE
        PERFORM proxiima_core.assert_search_scope($1);
    END IF;
    IF public.vector_dims($3) IS DISTINCT FROM 384 THEN
        RAISE EXCEPTION 'query vector does not match index width'
            USING ERRCODE = 'PX002';
    END IF;
    IF target = 0 THEN
        RETURN;
    END IF;
    SELECT LEAST(floor(sqrt(108 * target * GREATEST(c.reltuples, target))), 32000)::bigint
      INTO exact_budget
      FROM pg_catalog.pg_class c
     WHERE c.oid = 'proxiima_core.embeddings_hnsw_d384'::regclass;
    IF $7 IS DISTINCT FROM 'goal' THEN
    SELECT count(*) INTO owned
      FROM (SELECT 1 FROM proxiima_core.embeddings emb
             WHERE emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND emb.dim = 384
             LIMIT exact_budget + 1) owned_chunks;
    END IF;
    IF $12 IS NOT NULL THEN
        SELECT string_agg(format(
                   'SELECT t.memory_id
                      FROM (SELECT p.memory_id, p.schema_id FROM %s p
                             WHERE p.owner_id = ANY($1)
                               AND CASE WHEN $4 THEN p.tag @> $3 ELSE p.tag && $3 END
                            OFFSET 0) t
                     WHERE ($2 IS NULL OR t.schema_id = ANY($2))
                       AND ($5 IS NULL OR t.memory_id >= $5)
                       AND ($6 IS NULL OR t.memory_id < $6)', projection.attrelid::regclass),
                   ' UNION ALL ')
          INTO tagged_sql
          FROM pg_catalog.pg_attribute projection
          JOIN pg_catalog.pg_policy candidates ON candidates.polrelid = projection.attrelid
         WHERE projection.attname = 'tag'
           AND projection.attrelid <> 'proxiima_core.goal_projection'::regclass
           AND candidates.polname = 'proxiima_search_candidates';
        EXECUTE 'SELECT ARRAY(SELECT memory_id FROM (' || tagged_sql || ') t LIMIT $7)'
           INTO tagged USING $1, $6, $12, $13, $8, $9, exact_budget + 1;
        IF cardinality(tagged) > exact_budget THEN
            tagged := NULL;
        END IF;
    END IF;
    walks := $7 IS DISTINCT FROM 'goal' AND owned > exact_budget;
    gathers_first := tagged IS NOT NULL OR num_nonnulls($6, $7, $8, $9, $10, $11) > 0;
    LOOP
        IF walks AND NOT gathers_first THEN
        LOOP
            WITH scanned AS MATERIALIZED (
            SELECT emb.entity_id
              FROM proxiima_core.embeddings emb
             WHERE emb.dim = 384
               AND emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND EXISTS (
                   SELECT 1 FROM proxiima_core.embedding_heads head
                    WHERE head.entity_id = emb.entity_id
                      AND head.model_id = emb.model_id
                      AND head.dim = emb.dim
                      AND head.embedding_version = emb.embedding_version
               )
               AND EXISTS (
                   SELECT 1 FROM proxiima_core.live_memory m
                    WHERE m.t = emb.entity_id
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
               )
             ORDER BY emb.vec::public.halfvec(384) OPERATOR(public.<=>) $3::public.halfvec(384)
             LIMIT chunk_window
            )
            SELECT COALESCE(array_agg(DISTINCT s.entity_id), '{}'::uuid[]), count(*)
              INTO scanned_ids, fetched FROM scanned s;
            SELECT ARRAY(SELECT DISTINCT id FROM unnest(candidate_ids || scanned_ids) id)
              INTO candidate_ids;
            EXIT WHEN fetched < chunk_window
                   OR cardinality(candidate_ids) >= target
                   OR chunk_window >= 1000;
            chunk_window := LEAST(chunk_window * 2, 1000);
        END LOOP;
            PERFORM set_config('enable_sort', sorts, true);
            EXIT WHEN cardinality(candidate_ids) >= target;
            walks := false;
        END IF;
        IF $7 = 'goal' THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m
                 WHERE (tagged IS NULL OR m.t = ANY(tagged))
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1))));
        ELSIF tagged IS NOT NULL THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE m.t = ANY(tagged)
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle)));
        ELSIF $5::boolean AND num_nonnulls($10, $11) = 0 THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.memory_head m
                 WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END);
            IF NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL THEN
                candidate_ids := ARRAY(
                    SELECT unnest(candidate_ids)
                     UNION
                    (SELECT m.t FROM proxiima_core.goal_visible_memory_heads() v
                      JOIN proxiima_core.live_memory m ON m.t = v.memory_t
                     WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END));
            END IF;
        ELSE
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END);
        END IF;
        EXIT WHEN NOT walks OR cardinality(candidate_ids) <= exact_budget;
        gathers_first := false;
        PERFORM set_config('enable_sort', 'off', true);
        candidate_ids := '{}'::uuid[];
    END LOOP;
    IF cardinality(candidate_ids) > 4 * signature_window THEN
            SELECT string_agg((level >> 2 & 1)::text, '' ORDER BY place)::bit varying,
                   string_agg((level >> 1 & 1)::text, '' ORDER BY place)::bit varying,
                   string_agg((level & 1)::text, '' ORDER BY place)::bit varying
              INTO fours, twos, ones
              FROM (SELECT place, LEAST(7, GREATEST(0, floor(4 + COALESCE(
                               2 * component * sqrt(public.vector_dims($3))
                                 / NULLIF(public.vector_norm($3), 0), 0))))::integer AS level
                      FROM unnest($3::real[]) WITH ORDINALITY query(component, place)) levels;
            SELECT array_agg(near.entity_id ORDER BY near.distance),
                   array_agg(near.distance ORDER BY near.distance), count(*)
              INTO ranked_ids, distances, ranked
              FROM (SELECT emb.entity_id,
                         4 * (emb.signature OPERATOR(public.<~>) fours)
                           + 2 * (emb.signature OPERATOR(public.<~>) twos)
                           + (emb.signature OPERATOR(public.<~>) ones) AS distance
                    FROM unnest(candidate_ids) eligible(t)
                    JOIN proxiima_core.embeddings emb ON emb.entity_id = eligible.t
                   WHERE emb.owner_id = ANY($1)
                     AND emb.model_id = $2
                     AND emb.dim = 384
                  OFFSET 0) near;
            WHILE scored < ranked LOOP
                reach := width_bucket(distances[LEAST(signature_window, ranked)], distances);
                candidate_ids := ARRAY(SELECT DISTINCT id FROM unnest(ranked_ids[scored + 1:reach]) id
                                        WHERE id <> ALL(held_ids));
                scored := reach;
                signature_window := 2 * reach;
                SELECT held_ids || array_agg(w.entity_id),
                       held_versions || array_agg(w.embedding_version),
                       held_scores || array_agg(w.score)
                  INTO held_ids, held_versions, held_scores
                  FROM (SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND emb.dim = 384
                   AND emb.entity_id = ANY(candidate_ids)
                 GROUP BY emb.entity_id, emb.embedding_version) w;
                SELECT array_agg(best.entity_id ORDER BY best.score DESC, best.entity_id DESC),
                       array_agg(best.score ORDER BY best.score DESC, best.entity_id DESC)
                  INTO best_ids, best_scores
                  FROM (
        SELECT s.entity_id, s.score
          FROM (SELECT * FROM unnest(held_ids, held_versions, held_scores)
                         held(entity_id, embedding_version, score)
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN proxiima_core.live_memory m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 384
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                UNION ALL
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 384
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1)))
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT target) best;
                SELECT count(*) INTO far FROM unnest(best_ids) id
                 WHERE id <> ALL(ranked_ids[
                           1:width_bucket(distances[scored / 2 + 1] - 0.5, distances)]);
                EXIT WHEN cardinality(best_ids) = target AND far * 100 <= target * 4;
            END LOOP;
            RETURN QUERY SELECT * FROM unnest(best_ids, best_scores);
        RETURN;
    END IF;
    RETURN QUERY
        SELECT s.entity_id, s.score
          FROM (SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND emb.dim = 384
                   AND emb.entity_id = ANY(candidate_ids)
                 GROUP BY emb.entity_id, emb.embedding_version
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN proxiima_core.live_memory m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 384
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                UNION ALL
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 384
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1)))
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT target;
END;
$body$;$generated_function$;
REVOKE ALL ON FUNCTION proxiima_core.vector_candidates_d384(uuid[], text, public.vector, bigint, boolean, text[], text, uuid, uuid, timestamp with time zone, timestamp with time zone, text[], boolean) FROM PUBLIC;
EXECUTE format('SET LOCAL ROLE %I', original_role);
REVOKE CREATE ON SCHEMA proxiima_core FROM proxiima_search;
END
$install_candidate$;

DO $install_candidate$
DECLARE original_role name := current_user;
BEGIN
GRANT USAGE, CREATE ON SCHEMA proxiima_core TO proxiima_search;
GRANT SELECT ON proxiima_core.embeddings, proxiima_core.embedding_heads, proxiima_core.memory TO proxiima_search;
PERFORM proxiima_core.install_reader_policy('proxiima_core.embeddings', 'proxiima_search_candidates', 'proxiima_search');
PERFORM proxiima_core.install_reader_policy('proxiima_core.embedding_heads', 'proxiima_search_candidates', 'proxiima_search');
SET LOCAL ROLE proxiima_search;
EXECUTE $generated_function$DROP FUNCTION IF EXISTS proxiima_core.vector_candidates_d768(uuid[], text, public.vector, bigint), proxiima_core.vector_candidates_d768(uuid[], text, public.vector, bigint, boolean), proxiima_core.vector_candidates_d768(uuid[], text, public.vector, bigint, boolean, text[], text);
                 CREATE OR REPLACE FUNCTION proxiima_core.vector_candidates_d768(uuid[], text, public.vector, bigint, boolean,
                   text[] DEFAULT NULL, text DEFAULT NULL,
                   uuid DEFAULT NULL, uuid DEFAULT NULL,
                   timestamptz DEFAULT NULL, timestamptz DEFAULT NULL,
                   text[] DEFAULT NULL, boolean DEFAULT false)
                 RETURNS TABLE(memory_id uuid, similarity_score real)
                 LANGUAGE plpgsql STABLE SECURITY DEFINER
                 SET search_path = pg_catalog, pg_temp
                 SET plan_cache_mode = force_custom_plan
                 AS $body$
DECLARE
    target bigint := LEAST(GREATEST($4, 0), 1000);
    chunk_window bigint := GREATEST(target, 1);
    candidate_ids uuid[] := '{}'::uuid[];
    scanned_ids uuid[];
    fetched bigint;
    exact_budget bigint;
    owned bigint;
    walks boolean;
    gathers_first boolean;
    tagged uuid[];
    tagged_sql text;
    sorts text := current_setting('enable_sort');
    signature_window bigint := GREATEST(target * 4, 800);
    fours bit varying;
    twos bit varying;
    ones bit varying;
    ranked_ids uuid[];
    distances float8[];
    ranked bigint;
    scored bigint := 0;
    reach bigint;
    held_ids uuid[] := '{}'::uuid[];
    held_versions integer[];
    held_scores real[];
    far bigint;
    best_ids uuid[];
    best_scores real[];
BEGIN
    IF $7 = 'goal' THEN
        PERFORM proxiima_core.assert_goal_search_scope($1);
    ELSE
        PERFORM proxiima_core.assert_search_scope($1);
    END IF;
    IF public.vector_dims($3) IS DISTINCT FROM 768 THEN
        RAISE EXCEPTION 'query vector does not match index width'
            USING ERRCODE = 'PX002';
    END IF;
    IF target = 0 THEN
        RETURN;
    END IF;
    SELECT LEAST(floor(sqrt(108 * target * GREATEST(c.reltuples, target))), 32000)::bigint
      INTO exact_budget
      FROM pg_catalog.pg_class c
     WHERE c.oid = 'proxiima_core.embeddings_hnsw_d768'::regclass;
    IF $7 IS DISTINCT FROM 'goal' THEN
    SELECT count(*) INTO owned
      FROM (SELECT 1 FROM proxiima_core.embeddings emb
             WHERE emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND emb.dim = 768
             LIMIT exact_budget + 1) owned_chunks;
    END IF;
    IF $12 IS NOT NULL THEN
        SELECT string_agg(format(
                   'SELECT t.memory_id
                      FROM (SELECT p.memory_id, p.schema_id FROM %s p
                             WHERE p.owner_id = ANY($1)
                               AND CASE WHEN $4 THEN p.tag @> $3 ELSE p.tag && $3 END
                            OFFSET 0) t
                     WHERE ($2 IS NULL OR t.schema_id = ANY($2))
                       AND ($5 IS NULL OR t.memory_id >= $5)
                       AND ($6 IS NULL OR t.memory_id < $6)', projection.attrelid::regclass),
                   ' UNION ALL ')
          INTO tagged_sql
          FROM pg_catalog.pg_attribute projection
          JOIN pg_catalog.pg_policy candidates ON candidates.polrelid = projection.attrelid
         WHERE projection.attname = 'tag'
           AND projection.attrelid <> 'proxiima_core.goal_projection'::regclass
           AND candidates.polname = 'proxiima_search_candidates';
        EXECUTE 'SELECT ARRAY(SELECT memory_id FROM (' || tagged_sql || ') t LIMIT $7)'
           INTO tagged USING $1, $6, $12, $13, $8, $9, exact_budget + 1;
        IF cardinality(tagged) > exact_budget THEN
            tagged := NULL;
        END IF;
    END IF;
    walks := $7 IS DISTINCT FROM 'goal' AND owned > exact_budget;
    gathers_first := tagged IS NOT NULL OR num_nonnulls($6, $7, $8, $9, $10, $11) > 0;
    LOOP
        IF walks AND NOT gathers_first THEN
        LOOP
            WITH scanned AS MATERIALIZED (
            SELECT emb.entity_id
              FROM proxiima_core.embeddings emb
             WHERE emb.dim = 768
               AND emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND EXISTS (
                   SELECT 1 FROM proxiima_core.embedding_heads head
                    WHERE head.entity_id = emb.entity_id
                      AND head.model_id = emb.model_id
                      AND head.dim = emb.dim
                      AND head.embedding_version = emb.embedding_version
               )
               AND EXISTS (
                   SELECT 1 FROM proxiima_core.live_memory m
                    WHERE m.t = emb.entity_id
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
               )
             ORDER BY emb.vec::public.halfvec(768) OPERATOR(public.<=>) $3::public.halfvec(768)
             LIMIT chunk_window
            )
            SELECT COALESCE(array_agg(DISTINCT s.entity_id), '{}'::uuid[]), count(*)
              INTO scanned_ids, fetched FROM scanned s;
            SELECT ARRAY(SELECT DISTINCT id FROM unnest(candidate_ids || scanned_ids) id)
              INTO candidate_ids;
            EXIT WHEN fetched < chunk_window
                   OR cardinality(candidate_ids) >= target
                   OR chunk_window >= 1000;
            chunk_window := LEAST(chunk_window * 2, 1000);
        END LOOP;
            PERFORM set_config('enable_sort', sorts, true);
            EXIT WHEN cardinality(candidate_ids) >= target;
            walks := false;
        END IF;
        IF $7 = 'goal' THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m
                 WHERE (tagged IS NULL OR m.t = ANY(tagged))
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1))));
        ELSIF tagged IS NOT NULL THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE m.t = ANY(tagged)
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle)));
        ELSIF $5::boolean AND num_nonnulls($10, $11) = 0 THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.memory_head m
                 WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END);
            IF NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL THEN
                candidate_ids := ARRAY(
                    SELECT unnest(candidate_ids)
                     UNION
                    (SELECT m.t FROM proxiima_core.goal_visible_memory_heads() v
                      JOIN proxiima_core.live_memory m ON m.t = v.memory_t
                     WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END));
            END IF;
        ELSE
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END);
        END IF;
        EXIT WHEN NOT walks OR cardinality(candidate_ids) <= exact_budget;
        gathers_first := false;
        PERFORM set_config('enable_sort', 'off', true);
        candidate_ids := '{}'::uuid[];
    END LOOP;
    IF cardinality(candidate_ids) > 4 * signature_window THEN
            SELECT string_agg((level >> 2 & 1)::text, '' ORDER BY place)::bit varying,
                   string_agg((level >> 1 & 1)::text, '' ORDER BY place)::bit varying,
                   string_agg((level & 1)::text, '' ORDER BY place)::bit varying
              INTO fours, twos, ones
              FROM (SELECT place, LEAST(7, GREATEST(0, floor(4 + COALESCE(
                               2 * component * sqrt(public.vector_dims($3))
                                 / NULLIF(public.vector_norm($3), 0), 0))))::integer AS level
                      FROM unnest($3::real[]) WITH ORDINALITY query(component, place)) levels;
            SELECT array_agg(near.entity_id ORDER BY near.distance),
                   array_agg(near.distance ORDER BY near.distance), count(*)
              INTO ranked_ids, distances, ranked
              FROM (SELECT emb.entity_id,
                         4 * (emb.signature OPERATOR(public.<~>) fours)
                           + 2 * (emb.signature OPERATOR(public.<~>) twos)
                           + (emb.signature OPERATOR(public.<~>) ones) AS distance
                    FROM unnest(candidate_ids) eligible(t)
                    JOIN proxiima_core.embeddings emb ON emb.entity_id = eligible.t
                   WHERE emb.owner_id = ANY($1)
                     AND emb.model_id = $2
                     AND emb.dim = 768
                  OFFSET 0) near;
            WHILE scored < ranked LOOP
                reach := width_bucket(distances[LEAST(signature_window, ranked)], distances);
                candidate_ids := ARRAY(SELECT DISTINCT id FROM unnest(ranked_ids[scored + 1:reach]) id
                                        WHERE id <> ALL(held_ids));
                scored := reach;
                signature_window := 2 * reach;
                SELECT held_ids || array_agg(w.entity_id),
                       held_versions || array_agg(w.embedding_version),
                       held_scores || array_agg(w.score)
                  INTO held_ids, held_versions, held_scores
                  FROM (SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND emb.dim = 768
                   AND emb.entity_id = ANY(candidate_ids)
                 GROUP BY emb.entity_id, emb.embedding_version) w;
                SELECT array_agg(best.entity_id ORDER BY best.score DESC, best.entity_id DESC),
                       array_agg(best.score ORDER BY best.score DESC, best.entity_id DESC)
                  INTO best_ids, best_scores
                  FROM (
        SELECT s.entity_id, s.score
          FROM (SELECT * FROM unnest(held_ids, held_versions, held_scores)
                         held(entity_id, embedding_version, score)
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN proxiima_core.live_memory m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 768
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                UNION ALL
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 768
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1)))
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT target) best;
                SELECT count(*) INTO far FROM unnest(best_ids) id
                 WHERE id <> ALL(ranked_ids[
                           1:width_bucket(distances[scored / 2 + 1] - 0.5, distances)]);
                EXIT WHEN cardinality(best_ids) = target AND far * 100 <= target * 4;
            END LOOP;
            RETURN QUERY SELECT * FROM unnest(best_ids, best_scores);
        RETURN;
    END IF;
    RETURN QUERY
        SELECT s.entity_id, s.score
          FROM (SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND emb.dim = 768
                   AND emb.entity_id = ANY(candidate_ids)
                 GROUP BY emb.entity_id, emb.embedding_version
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN proxiima_core.live_memory m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 768
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                UNION ALL
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 768
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1)))
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT target;
END;
$body$;$generated_function$;
REVOKE ALL ON FUNCTION proxiima_core.vector_candidates_d768(uuid[], text, public.vector, bigint, boolean, text[], text, uuid, uuid, timestamp with time zone, timestamp with time zone, text[], boolean) FROM PUBLIC;
EXECUTE format('SET LOCAL ROLE %I', original_role);
REVOKE CREATE ON SCHEMA proxiima_core FROM proxiima_search;
END
$install_candidate$;

DO $install_candidate$
DECLARE original_role name := current_user;
BEGIN
GRANT USAGE, CREATE ON SCHEMA proxiima_core TO proxiima_search;
GRANT SELECT ON proxiima_core.embeddings, proxiima_core.embedding_heads, proxiima_core.memory TO proxiima_search;
PERFORM proxiima_core.install_reader_policy('proxiima_core.embeddings', 'proxiima_search_candidates', 'proxiima_search');
PERFORM proxiima_core.install_reader_policy('proxiima_core.embedding_heads', 'proxiima_search_candidates', 'proxiima_search');
SET LOCAL ROLE proxiima_search;
EXECUTE $generated_function$DROP FUNCTION IF EXISTS proxiima_core.vector_candidates_d1024(uuid[], text, public.vector, bigint), proxiima_core.vector_candidates_d1024(uuid[], text, public.vector, bigint, boolean), proxiima_core.vector_candidates_d1024(uuid[], text, public.vector, bigint, boolean, text[], text);
                 CREATE OR REPLACE FUNCTION proxiima_core.vector_candidates_d1024(uuid[], text, public.vector, bigint, boolean,
                   text[] DEFAULT NULL, text DEFAULT NULL,
                   uuid DEFAULT NULL, uuid DEFAULT NULL,
                   timestamptz DEFAULT NULL, timestamptz DEFAULT NULL,
                   text[] DEFAULT NULL, boolean DEFAULT false)
                 RETURNS TABLE(memory_id uuid, similarity_score real)
                 LANGUAGE plpgsql STABLE SECURITY DEFINER
                 SET search_path = pg_catalog, pg_temp
                 SET plan_cache_mode = force_custom_plan
                 AS $body$
DECLARE
    target bigint := LEAST(GREATEST($4, 0), 1000);
    chunk_window bigint := GREATEST(target, 1);
    candidate_ids uuid[] := '{}'::uuid[];
    scanned_ids uuid[];
    fetched bigint;
    exact_budget bigint;
    owned bigint;
    walks boolean;
    gathers_first boolean;
    tagged uuid[];
    tagged_sql text;
    sorts text := current_setting('enable_sort');
    signature_window bigint := GREATEST(target * 4, 800);
    fours bit varying;
    twos bit varying;
    ones bit varying;
    ranked_ids uuid[];
    distances float8[];
    ranked bigint;
    scored bigint := 0;
    reach bigint;
    held_ids uuid[] := '{}'::uuid[];
    held_versions integer[];
    held_scores real[];
    far bigint;
    best_ids uuid[];
    best_scores real[];
BEGIN
    IF $7 = 'goal' THEN
        PERFORM proxiima_core.assert_goal_search_scope($1);
    ELSE
        PERFORM proxiima_core.assert_search_scope($1);
    END IF;
    IF public.vector_dims($3) IS DISTINCT FROM 1024 THEN
        RAISE EXCEPTION 'query vector does not match index width'
            USING ERRCODE = 'PX002';
    END IF;
    IF target = 0 THEN
        RETURN;
    END IF;
    SELECT LEAST(floor(sqrt(108 * target * GREATEST(c.reltuples, target))), 32000)::bigint
      INTO exact_budget
      FROM pg_catalog.pg_class c
     WHERE c.oid = 'proxiima_core.embeddings_hnsw_d1024'::regclass;
    IF $7 IS DISTINCT FROM 'goal' THEN
    SELECT count(*) INTO owned
      FROM (SELECT 1 FROM proxiima_core.embeddings emb
             WHERE emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND emb.dim = 1024
             LIMIT exact_budget + 1) owned_chunks;
    END IF;
    IF $12 IS NOT NULL THEN
        SELECT string_agg(format(
                   'SELECT t.memory_id
                      FROM (SELECT p.memory_id, p.schema_id FROM %s p
                             WHERE p.owner_id = ANY($1)
                               AND CASE WHEN $4 THEN p.tag @> $3 ELSE p.tag && $3 END
                            OFFSET 0) t
                     WHERE ($2 IS NULL OR t.schema_id = ANY($2))
                       AND ($5 IS NULL OR t.memory_id >= $5)
                       AND ($6 IS NULL OR t.memory_id < $6)', projection.attrelid::regclass),
                   ' UNION ALL ')
          INTO tagged_sql
          FROM pg_catalog.pg_attribute projection
          JOIN pg_catalog.pg_policy candidates ON candidates.polrelid = projection.attrelid
         WHERE projection.attname = 'tag'
           AND projection.attrelid <> 'proxiima_core.goal_projection'::regclass
           AND candidates.polname = 'proxiima_search_candidates';
        EXECUTE 'SELECT ARRAY(SELECT memory_id FROM (' || tagged_sql || ') t LIMIT $7)'
           INTO tagged USING $1, $6, $12, $13, $8, $9, exact_budget + 1;
        IF cardinality(tagged) > exact_budget THEN
            tagged := NULL;
        END IF;
    END IF;
    walks := $7 IS DISTINCT FROM 'goal' AND owned > exact_budget;
    gathers_first := tagged IS NOT NULL OR num_nonnulls($6, $7, $8, $9, $10, $11) > 0;
    LOOP
        IF walks AND NOT gathers_first THEN
        LOOP
            WITH scanned AS MATERIALIZED (
            SELECT emb.entity_id
              FROM proxiima_core.embeddings emb
             WHERE emb.dim = 1024
               AND emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND EXISTS (
                   SELECT 1 FROM proxiima_core.embedding_heads head
                    WHERE head.entity_id = emb.entity_id
                      AND head.model_id = emb.model_id
                      AND head.dim = emb.dim
                      AND head.embedding_version = emb.embedding_version
               )
               AND EXISTS (
                   SELECT 1 FROM proxiima_core.live_memory m
                    WHERE m.t = emb.entity_id
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
               )
             ORDER BY emb.vec::public.halfvec(1024) OPERATOR(public.<=>) $3::public.halfvec(1024)
             LIMIT chunk_window
            )
            SELECT COALESCE(array_agg(DISTINCT s.entity_id), '{}'::uuid[]), count(*)
              INTO scanned_ids, fetched FROM scanned s;
            SELECT ARRAY(SELECT DISTINCT id FROM unnest(candidate_ids || scanned_ids) id)
              INTO candidate_ids;
            EXIT WHEN fetched < chunk_window
                   OR cardinality(candidate_ids) >= target
                   OR chunk_window >= 1000;
            chunk_window := LEAST(chunk_window * 2, 1000);
        END LOOP;
            PERFORM set_config('enable_sort', sorts, true);
            EXIT WHEN cardinality(candidate_ids) >= target;
            walks := false;
        END IF;
        IF $7 = 'goal' THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m
                 WHERE (tagged IS NULL OR m.t = ANY(tagged))
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1))));
        ELSIF tagged IS NOT NULL THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE m.t = ANY(tagged)
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle)));
        ELSIF $5::boolean AND num_nonnulls($10, $11) = 0 THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.memory_head m
                 WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END);
            IF NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL THEN
                candidate_ids := ARRAY(
                    SELECT unnest(candidate_ids)
                     UNION
                    (SELECT m.t FROM proxiima_core.goal_visible_memory_heads() v
                      JOIN proxiima_core.live_memory m ON m.t = v.memory_t
                     WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END));
            END IF;
        ELSE
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END);
        END IF;
        EXIT WHEN NOT walks OR cardinality(candidate_ids) <= exact_budget;
        gathers_first := false;
        PERFORM set_config('enable_sort', 'off', true);
        candidate_ids := '{}'::uuid[];
    END LOOP;
    IF cardinality(candidate_ids) > 4 * signature_window THEN
            SELECT string_agg((level >> 2 & 1)::text, '' ORDER BY place)::bit varying,
                   string_agg((level >> 1 & 1)::text, '' ORDER BY place)::bit varying,
                   string_agg((level & 1)::text, '' ORDER BY place)::bit varying
              INTO fours, twos, ones
              FROM (SELECT place, LEAST(7, GREATEST(0, floor(4 + COALESCE(
                               2 * component * sqrt(public.vector_dims($3))
                                 / NULLIF(public.vector_norm($3), 0), 0))))::integer AS level
                      FROM unnest($3::real[]) WITH ORDINALITY query(component, place)) levels;
            SELECT array_agg(near.entity_id ORDER BY near.distance),
                   array_agg(near.distance ORDER BY near.distance), count(*)
              INTO ranked_ids, distances, ranked
              FROM (SELECT emb.entity_id,
                         4 * (emb.signature OPERATOR(public.<~>) fours)
                           + 2 * (emb.signature OPERATOR(public.<~>) twos)
                           + (emb.signature OPERATOR(public.<~>) ones) AS distance
                    FROM unnest(candidate_ids) eligible(t)
                    JOIN proxiima_core.embeddings emb ON emb.entity_id = eligible.t
                   WHERE emb.owner_id = ANY($1)
                     AND emb.model_id = $2
                     AND emb.dim = 1024
                  OFFSET 0) near;
            WHILE scored < ranked LOOP
                reach := width_bucket(distances[LEAST(signature_window, ranked)], distances);
                candidate_ids := ARRAY(SELECT DISTINCT id FROM unnest(ranked_ids[scored + 1:reach]) id
                                        WHERE id <> ALL(held_ids));
                scored := reach;
                signature_window := 2 * reach;
                SELECT held_ids || array_agg(w.entity_id),
                       held_versions || array_agg(w.embedding_version),
                       held_scores || array_agg(w.score)
                  INTO held_ids, held_versions, held_scores
                  FROM (SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND emb.dim = 1024
                   AND emb.entity_id = ANY(candidate_ids)
                 GROUP BY emb.entity_id, emb.embedding_version) w;
                SELECT array_agg(best.entity_id ORDER BY best.score DESC, best.entity_id DESC),
                       array_agg(best.score ORDER BY best.score DESC, best.entity_id DESC)
                  INTO best_ids, best_scores
                  FROM (
        SELECT s.entity_id, s.score
          FROM (SELECT * FROM unnest(held_ids, held_versions, held_scores)
                         held(entity_id, embedding_version, score)
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN proxiima_core.live_memory m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 1024
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                UNION ALL
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 1024
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1)))
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT target) best;
                SELECT count(*) INTO far FROM unnest(best_ids) id
                 WHERE id <> ALL(ranked_ids[
                           1:width_bucket(distances[scored / 2 + 1] - 0.5, distances)]);
                EXIT WHEN cardinality(best_ids) = target AND far * 100 <= target * 4;
            END LOOP;
            RETURN QUERY SELECT * FROM unnest(best_ids, best_scores);
        RETURN;
    END IF;
    RETURN QUERY
        SELECT s.entity_id, s.score
          FROM (SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND emb.dim = 1024
                   AND emb.entity_id = ANY(candidate_ids)
                 GROUP BY emb.entity_id, emb.embedding_version
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN proxiima_core.live_memory m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 1024
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                UNION ALL
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 1024
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1)))
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT target;
END;
$body$;$generated_function$;
REVOKE ALL ON FUNCTION proxiima_core.vector_candidates_d1024(uuid[], text, public.vector, bigint, boolean, text[], text, uuid, uuid, timestamp with time zone, timestamp with time zone, text[], boolean) FROM PUBLIC;
EXECUTE format('SET LOCAL ROLE %I', original_role);
REVOKE CREATE ON SCHEMA proxiima_core FROM proxiima_search;
END
$install_candidate$;

DO $install_candidate$
DECLARE original_role name := current_user;
BEGIN
GRANT USAGE, CREATE ON SCHEMA proxiima_core TO proxiima_search;
GRANT SELECT ON proxiima_core.embeddings, proxiima_core.embedding_heads, proxiima_core.memory TO proxiima_search;
PERFORM proxiima_core.install_reader_policy('proxiima_core.embeddings', 'proxiima_search_candidates', 'proxiima_search');
PERFORM proxiima_core.install_reader_policy('proxiima_core.embedding_heads', 'proxiima_search_candidates', 'proxiima_search');
SET LOCAL ROLE proxiima_search;
EXECUTE $generated_function$DROP FUNCTION IF EXISTS proxiima_core.vector_candidates_d1536(uuid[], text, public.vector, bigint), proxiima_core.vector_candidates_d1536(uuid[], text, public.vector, bigint, boolean), proxiima_core.vector_candidates_d1536(uuid[], text, public.vector, bigint, boolean, text[], text);
                 CREATE OR REPLACE FUNCTION proxiima_core.vector_candidates_d1536(uuid[], text, public.vector, bigint, boolean,
                   text[] DEFAULT NULL, text DEFAULT NULL,
                   uuid DEFAULT NULL, uuid DEFAULT NULL,
                   timestamptz DEFAULT NULL, timestamptz DEFAULT NULL,
                   text[] DEFAULT NULL, boolean DEFAULT false)
                 RETURNS TABLE(memory_id uuid, similarity_score real)
                 LANGUAGE plpgsql STABLE SECURITY DEFINER
                 SET search_path = pg_catalog, pg_temp
                 SET plan_cache_mode = force_custom_plan
                 AS $body$
DECLARE
    target bigint := LEAST(GREATEST($4, 0), 1000);
    chunk_window bigint := GREATEST(target, 1);
    candidate_ids uuid[] := '{}'::uuid[];
    scanned_ids uuid[];
    fetched bigint;
    exact_budget bigint;
    owned bigint;
    walks boolean;
    gathers_first boolean;
    tagged uuid[];
    tagged_sql text;
    sorts text := current_setting('enable_sort');
    signature_window bigint := GREATEST(target * 4, 800);
    fours bit varying;
    twos bit varying;
    ones bit varying;
    ranked_ids uuid[];
    distances float8[];
    ranked bigint;
    scored bigint := 0;
    reach bigint;
    held_ids uuid[] := '{}'::uuid[];
    held_versions integer[];
    held_scores real[];
    far bigint;
    best_ids uuid[];
    best_scores real[];
BEGIN
    IF $7 = 'goal' THEN
        PERFORM proxiima_core.assert_goal_search_scope($1);
    ELSE
        PERFORM proxiima_core.assert_search_scope($1);
    END IF;
    IF public.vector_dims($3) IS DISTINCT FROM 1536 THEN
        RAISE EXCEPTION 'query vector does not match index width'
            USING ERRCODE = 'PX002';
    END IF;
    IF target = 0 THEN
        RETURN;
    END IF;
    SELECT LEAST(floor(sqrt(108 * target * GREATEST(c.reltuples, target))), 32000)::bigint
      INTO exact_budget
      FROM pg_catalog.pg_class c
     WHERE c.oid = 'proxiima_core.embeddings_hnsw_d1536'::regclass;
    IF $7 IS DISTINCT FROM 'goal' THEN
    SELECT count(*) INTO owned
      FROM (SELECT 1 FROM proxiima_core.embeddings emb
             WHERE emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND emb.dim = 1536
             LIMIT exact_budget + 1) owned_chunks;
    END IF;
    IF $12 IS NOT NULL THEN
        SELECT string_agg(format(
                   'SELECT t.memory_id
                      FROM (SELECT p.memory_id, p.schema_id FROM %s p
                             WHERE p.owner_id = ANY($1)
                               AND CASE WHEN $4 THEN p.tag @> $3 ELSE p.tag && $3 END
                            OFFSET 0) t
                     WHERE ($2 IS NULL OR t.schema_id = ANY($2))
                       AND ($5 IS NULL OR t.memory_id >= $5)
                       AND ($6 IS NULL OR t.memory_id < $6)', projection.attrelid::regclass),
                   ' UNION ALL ')
          INTO tagged_sql
          FROM pg_catalog.pg_attribute projection
          JOIN pg_catalog.pg_policy candidates ON candidates.polrelid = projection.attrelid
         WHERE projection.attname = 'tag'
           AND projection.attrelid <> 'proxiima_core.goal_projection'::regclass
           AND candidates.polname = 'proxiima_search_candidates';
        EXECUTE 'SELECT ARRAY(SELECT memory_id FROM (' || tagged_sql || ') t LIMIT $7)'
           INTO tagged USING $1, $6, $12, $13, $8, $9, exact_budget + 1;
        IF cardinality(tagged) > exact_budget THEN
            tagged := NULL;
        END IF;
    END IF;
    walks := $7 IS DISTINCT FROM 'goal' AND owned > exact_budget;
    gathers_first := tagged IS NOT NULL OR num_nonnulls($6, $7, $8, $9, $10, $11) > 0;
    LOOP
        IF walks AND NOT gathers_first THEN
        LOOP
            WITH scanned AS MATERIALIZED (
            SELECT emb.entity_id
              FROM proxiima_core.embeddings emb
             WHERE emb.dim = 1536
               AND emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND EXISTS (
                   SELECT 1 FROM proxiima_core.embedding_heads head
                    WHERE head.entity_id = emb.entity_id
                      AND head.model_id = emb.model_id
                      AND head.dim = emb.dim
                      AND head.embedding_version = emb.embedding_version
               )
               AND EXISTS (
                   SELECT 1 FROM proxiima_core.live_memory m
                    WHERE m.t = emb.entity_id
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
               )
             ORDER BY emb.vec::public.halfvec(1536) OPERATOR(public.<=>) $3::public.halfvec(1536)
             LIMIT chunk_window
            )
            SELECT COALESCE(array_agg(DISTINCT s.entity_id), '{}'::uuid[]), count(*)
              INTO scanned_ids, fetched FROM scanned s;
            SELECT ARRAY(SELECT DISTINCT id FROM unnest(candidate_ids || scanned_ids) id)
              INTO candidate_ids;
            EXIT WHEN fetched < chunk_window
                   OR cardinality(candidate_ids) >= target
                   OR chunk_window >= 1000;
            chunk_window := LEAST(chunk_window * 2, 1000);
        END LOOP;
            PERFORM set_config('enable_sort', sorts, true);
            EXIT WHEN cardinality(candidate_ids) >= target;
            walks := false;
        END IF;
        IF $7 = 'goal' THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m
                 WHERE (tagged IS NULL OR m.t = ANY(tagged))
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1))));
        ELSIF tagged IS NOT NULL THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE m.t = ANY(tagged)
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle)));
        ELSIF $5::boolean AND num_nonnulls($10, $11) = 0 THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.memory_head m
                 WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END);
            IF NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL THEN
                candidate_ids := ARRAY(
                    SELECT unnest(candidate_ids)
                     UNION
                    (SELECT m.t FROM proxiima_core.goal_visible_memory_heads() v
                      JOIN proxiima_core.live_memory m ON m.t = v.memory_t
                     WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END));
            END IF;
        ELSE
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END);
        END IF;
        EXIT WHEN NOT walks OR cardinality(candidate_ids) <= exact_budget;
        gathers_first := false;
        PERFORM set_config('enable_sort', 'off', true);
        candidate_ids := '{}'::uuid[];
    END LOOP;
    IF cardinality(candidate_ids) > 4 * signature_window THEN
            SELECT string_agg((level >> 2 & 1)::text, '' ORDER BY place)::bit varying,
                   string_agg((level >> 1 & 1)::text, '' ORDER BY place)::bit varying,
                   string_agg((level & 1)::text, '' ORDER BY place)::bit varying
              INTO fours, twos, ones
              FROM (SELECT place, LEAST(7, GREATEST(0, floor(4 + COALESCE(
                               2 * component * sqrt(public.vector_dims($3))
                                 / NULLIF(public.vector_norm($3), 0), 0))))::integer AS level
                      FROM unnest($3::real[]) WITH ORDINALITY query(component, place)) levels;
            SELECT array_agg(near.entity_id ORDER BY near.distance),
                   array_agg(near.distance ORDER BY near.distance), count(*)
              INTO ranked_ids, distances, ranked
              FROM (SELECT emb.entity_id,
                         4 * (emb.signature OPERATOR(public.<~>) fours)
                           + 2 * (emb.signature OPERATOR(public.<~>) twos)
                           + (emb.signature OPERATOR(public.<~>) ones) AS distance
                    FROM unnest(candidate_ids) eligible(t)
                    JOIN proxiima_core.embeddings emb ON emb.entity_id = eligible.t
                   WHERE emb.owner_id = ANY($1)
                     AND emb.model_id = $2
                     AND emb.dim = 1536
                  OFFSET 0) near;
            WHILE scored < ranked LOOP
                reach := width_bucket(distances[LEAST(signature_window, ranked)], distances);
                candidate_ids := ARRAY(SELECT DISTINCT id FROM unnest(ranked_ids[scored + 1:reach]) id
                                        WHERE id <> ALL(held_ids));
                scored := reach;
                signature_window := 2 * reach;
                SELECT held_ids || array_agg(w.entity_id),
                       held_versions || array_agg(w.embedding_version),
                       held_scores || array_agg(w.score)
                  INTO held_ids, held_versions, held_scores
                  FROM (SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND emb.dim = 1536
                   AND emb.entity_id = ANY(candidate_ids)
                 GROUP BY emb.entity_id, emb.embedding_version) w;
                SELECT array_agg(best.entity_id ORDER BY best.score DESC, best.entity_id DESC),
                       array_agg(best.score ORDER BY best.score DESC, best.entity_id DESC)
                  INTO best_ids, best_scores
                  FROM (
        SELECT s.entity_id, s.score
          FROM (SELECT * FROM unnest(held_ids, held_versions, held_scores)
                         held(entity_id, embedding_version, score)
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN proxiima_core.live_memory m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 1536
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                UNION ALL
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 1536
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1)))
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT target) best;
                SELECT count(*) INTO far FROM unnest(best_ids) id
                 WHERE id <> ALL(ranked_ids[
                           1:width_bucket(distances[scored / 2 + 1] - 0.5, distances)]);
                EXIT WHEN cardinality(best_ids) = target AND far * 100 <= target * 4;
            END LOOP;
            RETURN QUERY SELECT * FROM unnest(best_ids, best_scores);
        RETURN;
    END IF;
    RETURN QUERY
        SELECT s.entity_id, s.score
          FROM (SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND emb.dim = 1536
                   AND emb.entity_id = ANY(candidate_ids)
                 GROUP BY emb.entity_id, emb.embedding_version
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN proxiima_core.live_memory m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 1536
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                UNION ALL
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 1536
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1)))
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT target;
END;
$body$;$generated_function$;
REVOKE ALL ON FUNCTION proxiima_core.vector_candidates_d1536(uuid[], text, public.vector, bigint, boolean, text[], text, uuid, uuid, timestamp with time zone, timestamp with time zone, text[], boolean) FROM PUBLIC;
EXECUTE format('SET LOCAL ROLE %I', original_role);
REVOKE CREATE ON SCHEMA proxiima_core FROM proxiima_search;
END
$install_candidate$;

DO $install_candidate$
DECLARE original_role name := current_user;
BEGIN
GRANT USAGE, CREATE ON SCHEMA proxiima_core TO proxiima_search;
GRANT SELECT ON proxiima_core.embeddings, proxiima_core.embedding_heads, proxiima_core.memory TO proxiima_search;
PERFORM proxiima_core.install_reader_policy('proxiima_core.embeddings', 'proxiima_search_candidates', 'proxiima_search');
PERFORM proxiima_core.install_reader_policy('proxiima_core.embedding_heads', 'proxiima_search_candidates', 'proxiima_search');
SET LOCAL ROLE proxiima_search;
EXECUTE $generated_function$DROP FUNCTION IF EXISTS proxiima_core.vector_candidates_d2048(uuid[], text, public.vector, bigint), proxiima_core.vector_candidates_d2048(uuid[], text, public.vector, bigint, boolean), proxiima_core.vector_candidates_d2048(uuid[], text, public.vector, bigint, boolean, text[], text);
                 CREATE OR REPLACE FUNCTION proxiima_core.vector_candidates_d2048(uuid[], text, public.vector, bigint, boolean,
                   text[] DEFAULT NULL, text DEFAULT NULL,
                   uuid DEFAULT NULL, uuid DEFAULT NULL,
                   timestamptz DEFAULT NULL, timestamptz DEFAULT NULL,
                   text[] DEFAULT NULL, boolean DEFAULT false)
                 RETURNS TABLE(memory_id uuid, similarity_score real)
                 LANGUAGE plpgsql STABLE SECURITY DEFINER
                 SET search_path = pg_catalog, pg_temp
                 SET plan_cache_mode = force_custom_plan
                 AS $body$
DECLARE
    target bigint := LEAST(GREATEST($4, 0), 1000);
    chunk_window bigint := GREATEST(target, 1);
    candidate_ids uuid[] := '{}'::uuid[];
    scanned_ids uuid[];
    fetched bigint;
    exact_budget bigint;
    owned bigint;
    walks boolean;
    gathers_first boolean;
    tagged uuid[];
    tagged_sql text;
    sorts text := current_setting('enable_sort');
    signature_window bigint := GREATEST(target * 4, 800);
    fours bit varying;
    twos bit varying;
    ones bit varying;
    ranked_ids uuid[];
    distances float8[];
    ranked bigint;
    scored bigint := 0;
    reach bigint;
    held_ids uuid[] := '{}'::uuid[];
    held_versions integer[];
    held_scores real[];
    far bigint;
    best_ids uuid[];
    best_scores real[];
BEGIN
    IF $7 = 'goal' THEN
        PERFORM proxiima_core.assert_goal_search_scope($1);
    ELSE
        PERFORM proxiima_core.assert_search_scope($1);
    END IF;
    IF public.vector_dims($3) IS DISTINCT FROM 2048 THEN
        RAISE EXCEPTION 'query vector does not match index width'
            USING ERRCODE = 'PX002';
    END IF;
    IF target = 0 THEN
        RETURN;
    END IF;
    SELECT LEAST(floor(sqrt(108 * target * GREATEST(c.reltuples, target))), 32000)::bigint
      INTO exact_budget
      FROM pg_catalog.pg_class c
     WHERE c.oid = 'proxiima_core.embeddings_hnsw_d2048'::regclass;
    IF $7 IS DISTINCT FROM 'goal' THEN
    SELECT count(*) INTO owned
      FROM (SELECT 1 FROM proxiima_core.embeddings emb
             WHERE emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND emb.dim = 2048
             LIMIT exact_budget + 1) owned_chunks;
    END IF;
    IF $12 IS NOT NULL THEN
        SELECT string_agg(format(
                   'SELECT t.memory_id
                      FROM (SELECT p.memory_id, p.schema_id FROM %s p
                             WHERE p.owner_id = ANY($1)
                               AND CASE WHEN $4 THEN p.tag @> $3 ELSE p.tag && $3 END
                            OFFSET 0) t
                     WHERE ($2 IS NULL OR t.schema_id = ANY($2))
                       AND ($5 IS NULL OR t.memory_id >= $5)
                       AND ($6 IS NULL OR t.memory_id < $6)', projection.attrelid::regclass),
                   ' UNION ALL ')
          INTO tagged_sql
          FROM pg_catalog.pg_attribute projection
          JOIN pg_catalog.pg_policy candidates ON candidates.polrelid = projection.attrelid
         WHERE projection.attname = 'tag'
           AND projection.attrelid <> 'proxiima_core.goal_projection'::regclass
           AND candidates.polname = 'proxiima_search_candidates';
        EXECUTE 'SELECT ARRAY(SELECT memory_id FROM (' || tagged_sql || ') t LIMIT $7)'
           INTO tagged USING $1, $6, $12, $13, $8, $9, exact_budget + 1;
        IF cardinality(tagged) > exact_budget THEN
            tagged := NULL;
        END IF;
    END IF;
    walks := $7 IS DISTINCT FROM 'goal' AND owned > exact_budget;
    gathers_first := tagged IS NOT NULL OR num_nonnulls($6, $7, $8, $9, $10, $11) > 0;
    LOOP
        IF walks AND NOT gathers_first THEN
        LOOP
            WITH scanned AS MATERIALIZED (
            SELECT emb.entity_id
              FROM proxiima_core.embeddings emb
             WHERE emb.dim = 2048
               AND emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND EXISTS (
                   SELECT 1 FROM proxiima_core.embedding_heads head
                    WHERE head.entity_id = emb.entity_id
                      AND head.model_id = emb.model_id
                      AND head.dim = emb.dim
                      AND head.embedding_version = emb.embedding_version
               )
               AND EXISTS (
                   SELECT 1 FROM proxiima_core.live_memory m
                    WHERE m.t = emb.entity_id
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
               )
             ORDER BY emb.vec::public.halfvec(2048) OPERATOR(public.<=>) $3::public.halfvec(2048)
             LIMIT chunk_window
            )
            SELECT COALESCE(array_agg(DISTINCT s.entity_id), '{}'::uuid[]), count(*)
              INTO scanned_ids, fetched FROM scanned s;
            SELECT ARRAY(SELECT DISTINCT id FROM unnest(candidate_ids || scanned_ids) id)
              INTO candidate_ids;
            EXIT WHEN fetched < chunk_window
                   OR cardinality(candidate_ids) >= target
                   OR chunk_window >= 1000;
            chunk_window := LEAST(chunk_window * 2, 1000);
        END LOOP;
            PERFORM set_config('enable_sort', sorts, true);
            EXIT WHEN cardinality(candidate_ids) >= target;
            walks := false;
        END IF;
        IF $7 = 'goal' THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m
                 WHERE (tagged IS NULL OR m.t = ANY(tagged))
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1))));
        ELSIF tagged IS NOT NULL THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE m.t = ANY(tagged)
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle)));
        ELSIF $5::boolean AND num_nonnulls($10, $11) = 0 THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.memory_head m
                 WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END);
            IF NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL THEN
                candidate_ids := ARRAY(
                    SELECT unnest(candidate_ids)
                     UNION
                    (SELECT m.t FROM proxiima_core.goal_visible_memory_heads() v
                      JOIN proxiima_core.live_memory m ON m.t = v.memory_t
                     WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END));
            END IF;
        ELSE
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END);
        END IF;
        EXIT WHEN NOT walks OR cardinality(candidate_ids) <= exact_budget;
        gathers_first := false;
        PERFORM set_config('enable_sort', 'off', true);
        candidate_ids := '{}'::uuid[];
    END LOOP;
    IF cardinality(candidate_ids) > 4 * signature_window THEN
            SELECT string_agg((level >> 2 & 1)::text, '' ORDER BY place)::bit varying,
                   string_agg((level >> 1 & 1)::text, '' ORDER BY place)::bit varying,
                   string_agg((level & 1)::text, '' ORDER BY place)::bit varying
              INTO fours, twos, ones
              FROM (SELECT place, LEAST(7, GREATEST(0, floor(4 + COALESCE(
                               2 * component * sqrt(public.vector_dims($3))
                                 / NULLIF(public.vector_norm($3), 0), 0))))::integer AS level
                      FROM unnest($3::real[]) WITH ORDINALITY query(component, place)) levels;
            SELECT array_agg(near.entity_id ORDER BY near.distance),
                   array_agg(near.distance ORDER BY near.distance), count(*)
              INTO ranked_ids, distances, ranked
              FROM (SELECT emb.entity_id,
                         4 * (emb.signature OPERATOR(public.<~>) fours)
                           + 2 * (emb.signature OPERATOR(public.<~>) twos)
                           + (emb.signature OPERATOR(public.<~>) ones) AS distance
                    FROM unnest(candidate_ids) eligible(t)
                    JOIN proxiima_core.embeddings emb ON emb.entity_id = eligible.t
                   WHERE emb.owner_id = ANY($1)
                     AND emb.model_id = $2
                     AND emb.dim = 2048
                  OFFSET 0) near;
            WHILE scored < ranked LOOP
                reach := width_bucket(distances[LEAST(signature_window, ranked)], distances);
                candidate_ids := ARRAY(SELECT DISTINCT id FROM unnest(ranked_ids[scored + 1:reach]) id
                                        WHERE id <> ALL(held_ids));
                scored := reach;
                signature_window := 2 * reach;
                SELECT held_ids || array_agg(w.entity_id),
                       held_versions || array_agg(w.embedding_version),
                       held_scores || array_agg(w.score)
                  INTO held_ids, held_versions, held_scores
                  FROM (SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND emb.dim = 2048
                   AND emb.entity_id = ANY(candidate_ids)
                 GROUP BY emb.entity_id, emb.embedding_version) w;
                SELECT array_agg(best.entity_id ORDER BY best.score DESC, best.entity_id DESC),
                       array_agg(best.score ORDER BY best.score DESC, best.entity_id DESC)
                  INTO best_ids, best_scores
                  FROM (
        SELECT s.entity_id, s.score
          FROM (SELECT * FROM unnest(held_ids, held_versions, held_scores)
                         held(entity_id, embedding_version, score)
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN proxiima_core.live_memory m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 2048
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                UNION ALL
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 2048
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1)))
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT target) best;
                SELECT count(*) INTO far FROM unnest(best_ids) id
                 WHERE id <> ALL(ranked_ids[
                           1:width_bucket(distances[scored / 2 + 1] - 0.5, distances)]);
                EXIT WHEN cardinality(best_ids) = target AND far * 100 <= target * 4;
            END LOOP;
            RETURN QUERY SELECT * FROM unnest(best_ids, best_scores);
        RETURN;
    END IF;
    RETURN QUERY
        SELECT s.entity_id, s.score
          FROM (SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND emb.dim = 2048
                   AND emb.entity_id = ANY(candidate_ids)
                 GROUP BY emb.entity_id, emb.embedding_version
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN proxiima_core.live_memory m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 2048
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                UNION ALL
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 2048
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1)))
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT target;
END;
$body$;$generated_function$;
REVOKE ALL ON FUNCTION proxiima_core.vector_candidates_d2048(uuid[], text, public.vector, bigint, boolean, text[], text, uuid, uuid, timestamp with time zone, timestamp with time zone, text[], boolean) FROM PUBLIC;
EXECUTE format('SET LOCAL ROLE %I', original_role);
REVOKE CREATE ON SCHEMA proxiima_core FROM proxiima_search;
END
$install_candidate$;

DO $install_candidate$
DECLARE original_role name := current_user;
BEGIN
GRANT USAGE, CREATE ON SCHEMA proxiima_core TO proxiima_search;
GRANT SELECT ON proxiima_core.embeddings, proxiima_core.embedding_heads, proxiima_core.memory TO proxiima_search;
PERFORM proxiima_core.install_reader_policy('proxiima_core.embeddings', 'proxiima_search_candidates', 'proxiima_search');
PERFORM proxiima_core.install_reader_policy('proxiima_core.embedding_heads', 'proxiima_search_candidates', 'proxiima_search');
SET LOCAL ROLE proxiima_search;
EXECUTE $generated_function$DROP FUNCTION IF EXISTS proxiima_core.vector_candidates_d3072(uuid[], text, public.vector, bigint), proxiima_core.vector_candidates_d3072(uuid[], text, public.vector, bigint, boolean), proxiima_core.vector_candidates_d3072(uuid[], text, public.vector, bigint, boolean, text[], text);
                 CREATE OR REPLACE FUNCTION proxiima_core.vector_candidates_d3072(uuid[], text, public.vector, bigint, boolean,
                   text[] DEFAULT NULL, text DEFAULT NULL,
                   uuid DEFAULT NULL, uuid DEFAULT NULL,
                   timestamptz DEFAULT NULL, timestamptz DEFAULT NULL,
                   text[] DEFAULT NULL, boolean DEFAULT false)
                 RETURNS TABLE(memory_id uuid, similarity_score real)
                 LANGUAGE plpgsql STABLE SECURITY DEFINER
                 SET search_path = pg_catalog, pg_temp
                 SET plan_cache_mode = force_custom_plan
                 AS $body$
DECLARE
    target bigint := LEAST(GREATEST($4, 0), 1000);
    chunk_window bigint := GREATEST(target, 1);
    candidate_ids uuid[] := '{}'::uuid[];
    scanned_ids uuid[];
    fetched bigint;
    exact_budget bigint;
    owned bigint;
    walks boolean;
    gathers_first boolean;
    tagged uuid[];
    tagged_sql text;
    sorts text := current_setting('enable_sort');
    signature_window bigint := GREATEST(target * 4, 800);
    fours bit varying;
    twos bit varying;
    ones bit varying;
    ranked_ids uuid[];
    distances float8[];
    ranked bigint;
    scored bigint := 0;
    reach bigint;
    held_ids uuid[] := '{}'::uuid[];
    held_versions integer[];
    held_scores real[];
    far bigint;
    best_ids uuid[];
    best_scores real[];
BEGIN
    IF $7 = 'goal' THEN
        PERFORM proxiima_core.assert_goal_search_scope($1);
    ELSE
        PERFORM proxiima_core.assert_search_scope($1);
    END IF;
    IF public.vector_dims($3) IS DISTINCT FROM 3072 THEN
        RAISE EXCEPTION 'query vector does not match index width'
            USING ERRCODE = 'PX002';
    END IF;
    IF target = 0 THEN
        RETURN;
    END IF;
    SELECT LEAST(floor(sqrt(108 * target * GREATEST(c.reltuples, target))), 32000)::bigint
      INTO exact_budget
      FROM pg_catalog.pg_class c
     WHERE c.oid = 'proxiima_core.embeddings_hnsw_d3072'::regclass;
    IF $7 IS DISTINCT FROM 'goal' THEN
    SELECT count(*) INTO owned
      FROM (SELECT 1 FROM proxiima_core.embeddings emb
             WHERE emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND emb.dim = 3072
             LIMIT exact_budget + 1) owned_chunks;
    END IF;
    IF $12 IS NOT NULL THEN
        SELECT string_agg(format(
                   'SELECT t.memory_id
                      FROM (SELECT p.memory_id, p.schema_id FROM %s p
                             WHERE p.owner_id = ANY($1)
                               AND CASE WHEN $4 THEN p.tag @> $3 ELSE p.tag && $3 END
                            OFFSET 0) t
                     WHERE ($2 IS NULL OR t.schema_id = ANY($2))
                       AND ($5 IS NULL OR t.memory_id >= $5)
                       AND ($6 IS NULL OR t.memory_id < $6)', projection.attrelid::regclass),
                   ' UNION ALL ')
          INTO tagged_sql
          FROM pg_catalog.pg_attribute projection
          JOIN pg_catalog.pg_policy candidates ON candidates.polrelid = projection.attrelid
         WHERE projection.attname = 'tag'
           AND projection.attrelid <> 'proxiima_core.goal_projection'::regclass
           AND candidates.polname = 'proxiima_search_candidates';
        EXECUTE 'SELECT ARRAY(SELECT memory_id FROM (' || tagged_sql || ') t LIMIT $7)'
           INTO tagged USING $1, $6, $12, $13, $8, $9, exact_budget + 1;
        IF cardinality(tagged) > exact_budget THEN
            tagged := NULL;
        END IF;
    END IF;
    walks := $7 IS DISTINCT FROM 'goal' AND owned > exact_budget;
    gathers_first := tagged IS NOT NULL OR num_nonnulls($6, $7, $8, $9, $10, $11) > 0;
    LOOP
        IF walks AND NOT gathers_first THEN
        LOOP
            WITH scanned AS MATERIALIZED (
            SELECT emb.entity_id
              FROM proxiima_core.embeddings emb
             WHERE emb.dim = 3072
               AND emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND EXISTS (
                   SELECT 1 FROM proxiima_core.embedding_heads head
                    WHERE head.entity_id = emb.entity_id
                      AND head.model_id = emb.model_id
                      AND head.dim = emb.dim
                      AND head.embedding_version = emb.embedding_version
               )
               AND EXISTS (
                   SELECT 1 FROM proxiima_core.live_memory m
                    WHERE m.t = emb.entity_id
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
               )
             ORDER BY emb.vec::public.halfvec(3072) OPERATOR(public.<=>) $3::public.halfvec(3072)
             LIMIT chunk_window
            )
            SELECT COALESCE(array_agg(DISTINCT s.entity_id), '{}'::uuid[]), count(*)
              INTO scanned_ids, fetched FROM scanned s;
            SELECT ARRAY(SELECT DISTINCT id FROM unnest(candidate_ids || scanned_ids) id)
              INTO candidate_ids;
            EXIT WHEN fetched < chunk_window
                   OR cardinality(candidate_ids) >= target
                   OR chunk_window >= 1000;
            chunk_window := LEAST(chunk_window * 2, 1000);
        END LOOP;
            PERFORM set_config('enable_sort', sorts, true);
            EXIT WHEN cardinality(candidate_ids) >= target;
            walks := false;
        END IF;
        IF $7 = 'goal' THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m
                 WHERE (tagged IS NULL OR m.t = ANY(tagged))
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1))));
        ELSIF tagged IS NOT NULL THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE m.t = ANY(tagged)
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle)));
        ELSIF $5::boolean AND num_nonnulls($10, $11) = 0 THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.memory_head m
                 WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END);
            IF NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL THEN
                candidate_ids := ARRAY(
                    SELECT unnest(candidate_ids)
                     UNION
                    (SELECT m.t FROM proxiima_core.goal_visible_memory_heads() v
                      JOIN proxiima_core.live_memory m ON m.t = v.memory_t
                     WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END));
            END IF;
        ELSE
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE true
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END);
        END IF;
        EXIT WHEN NOT walks OR cardinality(candidate_ids) <= exact_budget;
        gathers_first := false;
        PERFORM set_config('enable_sort', 'off', true);
        candidate_ids := '{}'::uuid[];
    END LOOP;
    IF cardinality(candidate_ids) > 4 * signature_window THEN
            SELECT string_agg((level >> 2 & 1)::text, '' ORDER BY place)::bit varying,
                   string_agg((level >> 1 & 1)::text, '' ORDER BY place)::bit varying,
                   string_agg((level & 1)::text, '' ORDER BY place)::bit varying
              INTO fours, twos, ones
              FROM (SELECT place, LEAST(7, GREATEST(0, floor(4 + COALESCE(
                               2 * component * sqrt(public.vector_dims($3))
                                 / NULLIF(public.vector_norm($3), 0), 0))))::integer AS level
                      FROM unnest($3::real[]) WITH ORDINALITY query(component, place)) levels;
            SELECT array_agg(near.entity_id ORDER BY near.distance),
                   array_agg(near.distance ORDER BY near.distance), count(*)
              INTO ranked_ids, distances, ranked
              FROM (SELECT emb.entity_id,
                         4 * (emb.signature OPERATOR(public.<~>) fours)
                           + 2 * (emb.signature OPERATOR(public.<~>) twos)
                           + (emb.signature OPERATOR(public.<~>) ones) AS distance
                    FROM unnest(candidate_ids) eligible(t)
                    JOIN proxiima_core.embeddings emb ON emb.entity_id = eligible.t
                   WHERE emb.owner_id = ANY($1)
                     AND emb.model_id = $2
                     AND emb.dim = 3072
                  OFFSET 0) near;
            WHILE scored < ranked LOOP
                reach := width_bucket(distances[LEAST(signature_window, ranked)], distances);
                candidate_ids := ARRAY(SELECT DISTINCT id FROM unnest(ranked_ids[scored + 1:reach]) id
                                        WHERE id <> ALL(held_ids));
                scored := reach;
                signature_window := 2 * reach;
                SELECT held_ids || array_agg(w.entity_id),
                       held_versions || array_agg(w.embedding_version),
                       held_scores || array_agg(w.score)
                  INTO held_ids, held_versions, held_scores
                  FROM (SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND emb.dim = 3072
                   AND emb.entity_id = ANY(candidate_ids)
                 GROUP BY emb.entity_id, emb.embedding_version) w;
                SELECT array_agg(best.entity_id ORDER BY best.score DESC, best.entity_id DESC),
                       array_agg(best.score ORDER BY best.score DESC, best.entity_id DESC)
                  INTO best_ids, best_scores
                  FROM (
        SELECT s.entity_id, s.score
          FROM (SELECT * FROM unnest(held_ids, held_versions, held_scores)
                         held(entity_id, embedding_version, score)
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN proxiima_core.live_memory m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 3072
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                UNION ALL
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 3072
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1)))
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT target) best;
                SELECT count(*) INTO far FROM unnest(best_ids) id
                 WHERE id <> ALL(ranked_ids[
                           1:width_bucket(distances[scored / 2 + 1] - 0.5, distances)]);
                EXIT WHEN cardinality(best_ids) = target AND far * 100 <= target * 4;
            END LOOP;
            RETURN QUERY SELECT * FROM unnest(best_ids, best_scores);
        RETURN;
    END IF;
    RETURN QUERY
        SELECT s.entity_id, s.score
          FROM (SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND emb.dim = 3072
                   AND emb.entity_id = ANY(candidate_ids)
                 GROUP BY emb.entity_id, emb.embedding_version
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN proxiima_core.live_memory m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 3072
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))
                OR EXISTS (SELECT 1 FROM proxiima_core.memory_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle))
                UNION ALL
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.goal) m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = 3072
                  AND head.embedding_version = s.embedding_version
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND $7 = 'goal'
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $10)
                    AND ($11 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $11) AND (m.schema_id <> 'core/utterance-v1' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
           AND (NOT $5::boolean
                OR EXISTS (SELECT 1 FROM proxiima_core.goal_head mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle AND mh.owner_id = ANY($1)))
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT target;
END;
$body$;$generated_function$;
REVOKE ALL ON FUNCTION proxiima_core.vector_candidates_d3072(uuid[], text, public.vector, bigint, boolean, text[], text, uuid, uuid, timestamp with time zone, timestamp with time zone, text[], boolean) FROM PUBLIC;
EXECUTE format('SET LOCAL ROLE %I', original_role);
REVOKE CREATE ON SCHEMA proxiima_core FROM proxiima_search;
END
$install_candidate$;
