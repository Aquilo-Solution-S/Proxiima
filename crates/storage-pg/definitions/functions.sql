-- Functions and aggregate definitions owned by the proxiima_core catalog.
-- This file is the source for current core function definitions.
-- Definitions are replaceable; runtime and platform grants come from defaults.
--
-- Refusal contract: PX001 with a rule name in CONSTRAINT is a rule a caller can
-- run into; Rust types it. PX002 is everything else and stays internal.
-- One exception keeps its own code: P7677 (live_memory_owners_as) is control
-- flow caught in the same function.

-- Assertion functions

-- Schema evolution fence.  The schema id is already the complete SchemaRef
-- identity (including its version where applicable), so no second version
-- column or registry is involved.  The namespace keeps these locks separate
-- from memory-series and natural-key locks while remaining reproducible by
-- the migration executor.
CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_lock_key(schema_id text)
 RETURNS bigint
 LANGUAGE sql
 IMMUTABLE
 STRICT
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT hashtextextended('proxiima-schema-evolution:' || schema_id, 0)
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.lock_schema_evolution_shared(schema_id text)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    IF schema_id IS NULL OR btrim(schema_id) = '' THEN
        RAISE EXCEPTION 'schema evolution lock requires a nonblank schema id'
            USING ERRCODE = 'PX001', CONSTRAINT = 'schema_id_blank';
    END IF;
    PERFORM pg_advisory_xact_lock_shared(
        proxiima_core.schema_evolution_lock_key(schema_id)
    );
END
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.lock_schema_evolution_exclusive(schema_id text)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    relation_owner name;
BEGIN
    IF schema_id IS NULL OR btrim(schema_id) = '' THEN
        RAISE EXCEPTION 'schema evolution lock requires a nonblank schema id'
            USING ERRCODE = 'PX002';
    END IF;
    IF current_setting('app.proxiima_scope', true) IS DISTINCT FROM 'platform'
       OR EXISTS (
           SELECT 1
             FROM pg_roles
            WHERE rolname = current_user
              AND (rolsuper OR rolbypassrls)
       )
    THEN
        RAISE EXCEPTION 'schema evolution exclusive lock requires the validated platform migration lane'
            USING ERRCODE = 'PX001', CONSTRAINT = 'migration_lane_required';
    END IF;
    SELECT pg_get_userbyid(relowner)
      INTO relation_owner
      FROM pg_class
     WHERE oid = 'proxiima_core.schema_evolution'::regclass;
    IF relation_owner IS NULL OR NOT pg_has_role(current_user, relation_owner, 'USAGE') THEN
        RAISE EXCEPTION 'schema evolution exclusive lock requires schema metadata ownership'
            USING ERRCODE = 'PX001', CONSTRAINT = 'migration_lane_required';
    END IF;
    PERFORM pg_advisory_xact_lock(
        proxiima_core.schema_evolution_lock_key(schema_id)
    );
END
$function$;

-- Ordinary source writes stop once schema evolution records completion.
CREATE OR REPLACE FUNCTION proxiima_core.assert_schema_evolution_source_writable()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    incoming_schema_id text;
    incoming_kind text;
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    incoming_schema_id := NEW.schema_id;
    IF TG_TABLE_NAME = 'memory' THEN
        incoming_kind := NEW.kind::text;
    ELSIF TG_TABLE_NAME = 'goal_head' THEN
        incoming_kind := 'goal';
    ELSIF TG_TABLE_NAME = 'blob' THEN
        incoming_kind := 'cited_object';
    ELSE
        RAISE EXCEPTION 'unsupported schema evolution fence relation' USING ERRCODE = 'PX002';
    END IF;
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    PERFORM proxiima_core.lock_schema_evolution_shared(incoming_schema_id);
    IF EXISTS (
        SELECT 1
          FROM proxiima_core.schema_evolution evolution
         WHERE evolution.source_kind = incoming_kind
           AND evolution.source_schema_id = incoming_schema_id
    ) THEN
        RAISE EXCEPTION
            'schema % (%) has completed evolution; run the declared migration before writing it',
            incoming_schema_id, incoming_kind
            USING ERRCODE = 'PX001', CONSTRAINT = 'schema_evolution_completed',
                  HINT = 'write one of the declared target schemas with the migration-aware binary';
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.lock_schema_evolution_exclusive(text) FROM PUBLIC;
REVOKE ALL ON FUNCTION proxiima_core.assert_schema_evolution_source_writable() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_permits(
    requested_kind text, source_id uuid, target_id uuid
) RETURNS boolean
 LANGUAGE sql
 STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core'
AS $function$
    SELECT current_setting('app.proxiima_scope', true) = 'platform'
       AND NOT EXISTS (
           SELECT 1 FROM pg_roles
            WHERE rolname = current_user AND (rolsuper OR rolbypassrls)
       )
       AND pg_has_role(current_user,
           (SELECT relowner FROM pg_class
             WHERE oid = 'proxiima_core.schema_evolution_authority'::regclass), 'USAGE')
       AND EXISTS (
           SELECT 1
             FROM proxiima_core.schema_evolution_authority authority
            WHERE authority.xact = pg_current_xact_id()
              AND authority.record_kind = requested_kind
              AND authority.source_id = schema_evolution_permits.source_id
              AND authority.target_id = schema_evolution_permits.target_id
       )
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_head_permits(
    requested_kind text, source_id uuid, target_id uuid,
    source_handle uuid, target_handle uuid
) RETURNS boolean
 LANGUAGE sql STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core'
AS $function$
    SELECT proxiima_core.schema_evolution_permits(requested_kind, source_id, target_id)
       AND EXISTS (
           SELECT 1 FROM proxiima_core.schema_evolution_authority authority
            WHERE authority.xact = pg_current_xact_id()
              AND authority.record_kind = requested_kind
              AND authority.source_id = schema_evolution_head_permits.source_id
              AND authority.target_id = schema_evolution_head_permits.target_id
              AND authority.source_handle IS NOT DISTINCT FROM schema_evolution_head_permits.source_handle
              AND authority.target_handle IS NOT DISTINCT FROM schema_evolution_head_permits.target_handle
       )
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_mapping_matches(
    requested_kind text, source_id uuid, target_id uuid,
    source_schema text, target_schema text, record_owner uuid
) RETURNS boolean
 LANGUAGE sql STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core'
AS $function$
    SELECT proxiima_core.schema_evolution_permits(requested_kind, source_id, target_id)
       AND EXISTS (
           SELECT 1 FROM proxiima_core.schema_evolution_authority authority
            WHERE authority.xact = pg_current_xact_id()
              AND authority.record_kind = requested_kind
              AND authority.source_id = schema_evolution_mapping_matches.source_id
              AND authority.target_id = schema_evolution_mapping_matches.target_id
              AND authority.source_schema = schema_evolution_mapping_matches.source_schema
              AND authority.target_schema = schema_evolution_mapping_matches.target_schema
              AND authority.record_owner = schema_evolution_mapping_matches.record_owner
       )
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_target_matches(
    requested_kind text, source_id uuid, target_id uuid,
    target_schema text, record_owner uuid
) RETURNS boolean
 LANGUAGE sql STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core'
AS $function$
    SELECT proxiima_core.schema_evolution_permits(requested_kind, source_id, target_id)
       AND EXISTS (
           SELECT 1 FROM proxiima_core.schema_evolution_authority authority
            WHERE authority.xact = pg_current_xact_id()
              AND authority.record_kind = requested_kind
              AND authority.source_id = schema_evolution_target_matches.source_id
              AND authority.target_id = schema_evolution_target_matches.target_id
              AND authority.target_schema = schema_evolution_target_matches.target_schema
              AND authority.record_owner = schema_evolution_target_matches.record_owner
       )
$function$;

-- Resolve the same terminal identities for reference migration and source
-- retirement. Schema labels distinguish retained admissions between steps.
CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_terminal_mappings(
    requested_owner uuid, referenced_ids uuid[]
) RETURNS TABLE (
    record_kind text, source_id uuid, source_schema text, source_handle uuid,
    target_id uuid, target_schema text, target_handle uuid, record_owner uuid, primary_target boolean
)
 LANGUAGE sql STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core'
AS $function$
    WITH RECURSIVE mappings AS (
        SELECT a.record_kind, a.source_id, a.source_schema, a.source_handle,
               a.target_id, a.target_schema, a.target_handle, a.record_owner, a.primary_target
          FROM proxiima_core.schema_evolution_authority a
         WHERE a.xact = pg_current_xact_id()
           AND (a.record_owner = requested_owner OR a.source_id = ANY(referenced_ids))
           AND proxiima_core.schema_evolution_permits(a.record_kind, a.source_id, a.target_id)
        UNION
        SELECT p.record_kind, p.source_id, p.source_schema, p.source_handle,
               n.target_id, n.target_schema, n.target_handle, p.record_owner, p.primary_target AND n.primary_target
          FROM mappings p
          JOIN proxiima_core.schema_evolution_authority n
            ON n.xact = pg_current_xact_id()
           AND n.record_kind = p.record_kind AND n.record_owner = p.record_owner
           AND n.source_id = p.target_id AND n.source_schema = p.target_schema
    )
    SELECT DISTINCT p.record_kind, p.source_id, p.source_schema, p.source_handle,
                    p.target_id, p.target_schema, p.target_handle, p.record_owner, p.primary_target
      FROM mappings p
     WHERE NOT EXISTS (
         SELECT 1 FROM proxiima_core.schema_evolution_authority n
          WHERE n.xact = pg_current_xact_id()
            AND n.record_kind = p.record_kind AND n.record_owner = p.record_owner
            AND n.source_id = p.target_id AND n.source_schema = p.target_schema
     )
$function$;
REVOKE ALL ON FUNCTION proxiima_core.schema_evolution_terminal_mappings(uuid, uuid[]) FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_intermediate_memory_image_permits(
    memory_t uuid, image_schema text, final_schema text, memory_handle uuid,
    memory_kind proxiima_core.memory_kind, memory_owner uuid
) RETURNS boolean
 LANGUAGE sql STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core'
AS $function$
    SELECT image_schema IS DISTINCT FROM final_schema
       AND proxiima_core.schema_evolution_mapping_matches(
           'memory', memory_t, memory_t, image_schema, final_schema, memory_owner
       )
       AND EXISTS (
           SELECT 1
             FROM proxiima_core.memory_head head
            WHERE head.handle = memory_handle
              AND head.kind = memory_kind
              AND head.owner_id = memory_owner
              AND head.schema_id = final_schema
       )
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_intermediate_memory_schema_permits(
    memory_t uuid, image_schema text
) RETURNS boolean
 LANGUAGE sql STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core'
AS $function$
    SELECT proxiima_core.schema_evolution_permits('memory', memory_t, memory_t)
       AND EXISTS (
           SELECT 1
             FROM proxiima_core.schema_evolution_authority authority
            WHERE authority.xact = pg_current_xact_id()
              AND authority.record_kind = 'memory'
              AND authority.source_id = memory_t
              AND authority.target_id = memory_t
              AND authority.source_schema = image_schema
              AND authority.target_schema IS DISTINCT FROM image_schema
              AND authority.source_handle IS NOT DISTINCT FROM authority.target_handle
       )
$function$;

-- A historical witness may survive only when the exact source row being
-- migrated already carried that pin.  This is deliberately narrower than a
-- migration-wide waiver: an ordinary insert has no authority row, and a
-- target cannot invent a reference to an erased identity.
-- `Proxiima.Edges.pinAdmissionWitness`.
-- `Proxiima.ErasureExport.importEndpoint`: a pin an owner import carries to a
-- target its stream does not hold stays an endpoint only while nothing in
-- this store answers to that id, and only for the exact pin, from its source
-- version to its target, that the platform transaction writing the import
-- declared. A target this store holds is never admitted this way, so an
-- import cannot forge an edge into a memory it does not carry, and no other
-- write's pin is admitted by it. The declaration is evidence only inside the
-- platform scope, the store's own code, which the owner import's read pass
-- is the one writer of; an owner-scoped write can neither reach that scope
-- nor carry the setting past its transaction.
CREATE OR REPLACE FUNCTION proxiima_core.import_endpoint_permits(
    caller_scope text, source uuid, pin uuid
) RETURNS boolean
 LANGUAGE sql
 STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
    -- Always true or false, never NULL: the checks negate it.
    SELECT COALESCE(
           caller_scope = 'platform'
       AND (source::text || ':' || pin::text) = ANY (string_to_array(
               COALESCE(current_setting('proxiima_core.import_endpoints', true), ''), ','))
       AND NOT EXISTS (SELECT 1 FROM proxiima_core.memory_including_forgotten m WHERE m.t = pin)
       AND NOT EXISTS (SELECT 1 FROM proxiima_core.goal g WHERE g.t = pin)
       AND NOT EXISTS (SELECT 1 FROM proxiima_core.erased_pin_target e WHERE e.t = pin),
           false)
$function$;
REVOKE ALL ON FUNCTION proxiima_core.import_endpoint_permits(text, uuid, uuid) FROM PUBLIC;

-- An owner import reads each row through its table's row contract before it
-- writes any: every value through the column type's input function, no NULL
-- in a NOT NULL column the row names, and every CHECK constraint of the table
-- not false. The answer is the first row that fails, with its column or its
-- constraint, or no row. A column the row does not name takes its default at
-- the insert, so only the columns the row names are judged.
CREATE OR REPLACE FUNCTION proxiima_core.import_row_fault(target regclass, rows jsonb)
 RETURNS TABLE(row_index bigint, column_name text, rule_name text)
 LANGUAGE plpgsql
 STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    candidate record;
    field record;
    required name;
    rule record;
    failing bigint;
BEGIN
    BEGIN
        EXECUTE format('SELECT count(*) FROM jsonb_populate_recordset(NULL::%s, $1)', target)
            USING rows;
    EXCEPTION WHEN data_exception THEN
        -- Some row fails: find the first, and the first of its columns that
        -- fails alone.
        FOR candidate IN
            SELECT r.value, r.ordinality FROM jsonb_array_elements(rows) WITH ORDINALITY AS r
        LOOP
            BEGIN
                EXECUTE format('SELECT jsonb_populate_record(NULL::%s, $1)', target)
                    USING candidate.value;
            EXCEPTION WHEN data_exception THEN
                row_index := candidate.ordinality - 1;
                column_name := NULL;
                FOR field IN
                    SELECT f.key, f.value FROM jsonb_each(candidate.value) AS f ORDER BY f.key
                LOOP
                    BEGIN
                        EXECUTE format('SELECT jsonb_populate_record(NULL::%s, $1)', target)
                            USING jsonb_build_object(field.key, field.value);
                    EXCEPTION WHEN data_exception THEN
                        column_name := field.key;
                        EXIT;
                    END;
                END LOOP;
                RETURN NEXT;
                RETURN;
            END;
        END LOOP;
    END;
    FOR required IN
        SELECT a.attname FROM pg_catalog.pg_attribute a
         WHERE a.attrelid = target AND a.attnum > 0 AND NOT a.attisdropped AND a.attnotnull
         ORDER BY a.attnum
    LOOP
        SELECT r.ordinality - 1 INTO failing
          FROM jsonb_array_elements(rows) WITH ORDINALITY AS r
         WHERE r.value -> required::text = 'null'::jsonb
         ORDER BY r.ordinality LIMIT 1;
        IF FOUND THEN
            row_index := failing;
            column_name := required::text;
            RETURN NEXT;
            RETURN;
        END IF;
    END LOOP;
    FOR rule IN
        SELECT k.conname, pg_catalog.pg_get_expr(k.conbin, k.conrelid) AS expression
          FROM pg_catalog.pg_constraint k
         WHERE k.conrelid = target AND k.contype = 'c'
         ORDER BY k.conname
    LOOP
        EXECUTE format(
            'SELECT r.import_row_ord - 1 FROM (SELECT e.ord AS import_row_ord, '
            '(jsonb_populate_record(NULL::%s, e.v)).* '
            'FROM jsonb_array_elements($1) WITH ORDINALITY AS e(v, ord)) r '
            'WHERE (%s) IS FALSE ORDER BY 1 LIMIT 1',
            target, rule.expression)
            INTO failing USING rows;
        IF failing IS NOT NULL THEN
            row_index := failing;
            rule_name := rule.conname::text;
            RETURN NEXT;
            RETURN;
        END IF;
    END LOOP;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.import_row_fault(regclass, jsonb) FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_existing_pin_permits(
    requested_kind text, target_id uuid, pin uuid
) RETURNS boolean
 LANGUAGE sql STABLE SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
    SELECT EXISTS (
        SELECT 1
          FROM proxiima_core.schema_evolution_authority a
         WHERE requested_kind = 'memory'
           AND a.xact = pg_current_xact_id()
           AND a.record_kind = 'memory'
           AND a.target_id = schema_evolution_existing_pin_permits.target_id
           AND pin = ANY (a.source_pins)
        UNION ALL
        SELECT 1
          FROM proxiima_core.schema_evolution_authority a
         WHERE requested_kind = 'goal'
           AND a.xact = pg_current_xact_id()
           AND a.record_kind = 'goal'
           AND a.target_id = schema_evolution_existing_pin_permits.target_id
           AND pin = ANY (a.source_pins)
    )
$function$;
REVOKE ALL ON FUNCTION proxiima_core.schema_evolution_existing_pin_permits(text, uuid, uuid) FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.assert_schema_evolution_authority_writer()
 RETURNS trigger LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    IF current_setting('app.proxiima_scope', true) IS DISTINCT FROM 'platform'
       OR EXISTS (SELECT 1 FROM pg_roles WHERE rolname = current_user AND (rolsuper OR rolbypassrls))
       OR NOT pg_has_role(current_user,
           (SELECT relowner FROM pg_class WHERE oid = 'proxiima_core.schema_evolution_authority'::regclass), 'USAGE')
    THEN
        RAISE EXCEPTION 'schema evolution authority is writable only by the validated migration lane'
            USING ERRCODE = 'PX001', CONSTRAINT = 'migration_lane_required';
    END IF;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    IF TG_OP = 'UPDATE' THEN
        IF NEW.record_kind IS DISTINCT FROM OLD.record_kind
           OR NEW.source_id IS DISTINCT FROM OLD.source_id
           OR NEW.target_id IS DISTINCT FROM OLD.target_id
           OR NEW.source_schema IS DISTINCT FROM OLD.source_schema
           OR NEW.target_schema IS DISTINCT FROM OLD.target_schema
           OR NEW.source_handle IS DISTINCT FROM OLD.source_handle
           OR NEW.target_handle IS DISTINCT FROM OLD.target_handle
           OR NEW.record_owner IS DISTINCT FROM OLD.record_owner
           OR NEW.primary_target IS DISTINCT FROM OLD.primary_target
           OR NEW.source_pins IS DISTINCT FROM OLD.source_pins THEN
            RAISE EXCEPTION 'schema evolution authority is immutable' USING ERRCODE = 'PX002';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.record_kind = 'memory' THEN
        -- A certified read is the original row's own: a migration keeps it
        -- only on that row, rewritten in place (`Proxiima.Goals.changeFactRead`),
        -- so it is no captured pin another field or admission may retain.
        SELECT ARRAY(
                   SELECT unnest(source.origins || source.refs || source.goal_refs || source.guided_by || source.reads
               || CASE WHEN source.forked_from IS NULL THEN '{}'::uuid[] ELSE ARRAY[source.forked_from] END)
                   EXCEPT ALL SELECT unnest(source.reads))
          INTO NEW.source_pins
          FROM proxiima_core.memory_including_forgotten source
         WHERE source.t = NEW.source_id
           AND source.schema_id = NEW.source_schema
           AND source.owner_id = NEW.record_owner;
    ELSIF NEW.record_kind = 'goal' THEN
        -- Evidence is kept only by the original row, rewritten in place
        -- (`Proxiima.Goals.changeFactRead`): no captured pin.
        SELECT array_remove(ARRAY[source.close_fact_t, source.assignment_t, source.write_act_t], NULL)
               || source.dependency_t || source.motivated_by
          INTO NEW.source_pins
          FROM proxiima_core.goal source
         WHERE source.t = NEW.source_id
           AND source.schema_id = NEW.source_schema
           AND source.owner_id = NEW.record_owner;
    ELSIF NEW.record_kind = 'blob' THEN
        NEW.source_pins := '{}';
    END IF;
    IF NEW.record_kind IN ('memory', 'goal') AND NEW.source_pins IS NULL THEN
        RAISE EXCEPTION 'schema evolution authority source does not match its declared schema and owner'
            USING ERRCODE = 'PX002';
    END IF;
    RETURN NEW;
END
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.assert_schema_evolution_authority_drained()
 RETURNS trigger LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    IF EXISTS (SELECT 1 FROM proxiima_core.schema_evolution_authority
                WHERE xact = pg_current_xact_id()) THEN
        RAISE EXCEPTION 'schema evolution authority permits must be cleared before commit'
            USING ERRCODE = 'PX001', CONSTRAINT = 'evolution_permits_not_cleared';
    END IF;
    RETURN NULL;
END
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_blob_guard()
 RETURNS trigger LANGUAGE plpgsql
AS $function$
BEGIN
    IF NOT proxiima_core.schema_evolution_mapping_matches('blob', OLD.blob_id, NEW.blob_id, OLD.schema_id, NEW.schema_id, OLD.owner_id) THEN
        IF NEW.blob_id IS DISTINCT FROM OLD.blob_id
           OR NEW.schema_id IS DISTINCT FROM OLD.schema_id OR NEW.content_hash IS DISTINCT FROM OLD.content_hash
        THEN
            RAISE EXCEPTION 'append-only: blob identity cannot be updated' USING ERRCODE = 'PX002';
        END IF;
    ELSIF NEW.blob_id IS DISTINCT FROM OLD.blob_id OR NEW.owner_id IS DISTINCT FROM OLD.owner_id
       OR NEW.content_hash IS DISTINCT FROM OLD.content_hash
    THEN
        RAISE EXCEPTION 'schema evolution may only change blob schema identity' USING ERRCODE = 'PX002';
    END IF;
    RETURN NEW;
END
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_goal_guard()
 RETURNS trigger LANGUAGE plpgsql
AS $function$
DECLARE
    marked proxiima_core.goal := OLD;
BEGIN
    -- `Proxiima.ForgetRestore.goalMark`: a version takes its series' mark and
    -- nothing else with it.
    marked.forgotten_at := NEW.forgotten_at;
    marked.embed_text := NEW.embed_text;
    IF NEW IS NOT DISTINCT FROM marked AND EXISTS (
        SELECT 1 FROM proxiima_core.goal_head head
         WHERE head.handle = NEW.handle
           AND head.forgotten_at IS NOT DISTINCT FROM NEW.forgotten_at
    ) THEN
        RETURN NEW;
    END IF;
    IF NOT proxiima_core.schema_evolution_mapping_matches(
        'goal', OLD.t, NEW.t,
        OLD.schema_id, NEW.schema_id,
        OLD.owner_id
    ) THEN
        RAISE EXCEPTION 'append-only: goal does not accept UPDATE' USING ERRCODE = 'PX002';
    END IF;
    IF NEW.owner_id IS DISTINCT FROM OLD.owner_id OR NEW."by" IS DISTINCT FROM OLD."by"
       OR NEW.via IS DISTINCT FROM OLD.via OR NEW.state IS DISTINCT FROM OLD.state
    THEN
        RAISE EXCEPTION 'schema evolution may not alter Goal owner, writer, or state'
            USING ERRCODE = 'PX002';
    END IF;
    RETURN NEW;
END
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.goal_stamp_schema()
 RETURNS trigger LANGUAGE plpgsql
AS $function$
DECLARE
    head_schema text;
    head_forgotten_at timestamptz;
BEGIN
    SELECT schema_id, forgotten_at INTO head_schema, head_forgotten_at
      FROM proxiima_core.goal_head
     WHERE handle = NEW.handle AND owner_id = NEW.owner_id;
    IF head_schema IS NULL THEN
        -- The owner/head FK owns this refusal; do not replace its diagnostic
        -- when RLS hides a foreign series. Schema nullability still applies.
        RETURN NEW;
    END IF;
    IF NEW.schema_id IS NULL THEN
        NEW.schema_id := head_schema;
    ELSIF NEW.schema_id IS DISTINCT FROM head_schema THEN
        RAISE EXCEPTION 'goal schema must equal goal_head.schema_id'
            USING ERRCODE = 'PX001', CONSTRAINT = 'series_identity_fixed';
    END IF;
    -- `Proxiima.ForgetRestore.goalMark`: an imported version that carries
    -- another mark than its series is refused.
    IF NEW.forgotten_at IS NULL THEN
        NEW.forgotten_at := head_forgotten_at;
    ELSIF NEW.forgotten_at IS DISTINCT FROM head_forgotten_at THEN
        RAISE EXCEPTION 'every version of a goal series carries the mark of its series'
            USING ERRCODE = 'PX001', CONSTRAINT = 'series_identity_fixed';
    END IF;
    RETURN NEW;
END
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.goal_schema_head_alignment()
 RETURNS trigger LANGUAGE plpgsql
AS $function$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM proxiima_core.goal_head head
          WHERE head.handle = NEW.handle
           AND head.owner_id = NEW.owner_id AND head.schema_id = NEW.schema_id
    ) THEN
        RAISE EXCEPTION 'goal schema, handle, and owner must equal goal_head'
            USING ERRCODE = 'PX002';
    END IF;
    RETURN NEW;
END
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_replay_guard()
 RETURNS trigger LANGUAGE plpgsql
AS $function$
BEGIN
    -- A declaration moves with its result, and an edit's also with its
    -- predecessor, each by the evolution that moved it. The predecessor moves
    -- alone only in a store whose series an evolution parted before
    -- `Causa.admitsGoalPlacement` was checked. The predecessor's series
    -- follows it, and the key never changes.
    IF NEW.owner_id IS DISTINCT FROM OLD.owner_id
       OR NEW.edit_request IS DISTINCT FROM OLD.edit_request
       OR NEW.request_id IS DISTINCT FROM OLD.request_id
       OR (NEW.prior_goal_t IS DISTINCT FROM OLD.prior_goal_t AND NOT COALESCE(
            proxiima_core.schema_evolution_target_matches(
                'goal', OLD.prior_goal_t, NEW.prior_goal_t,
                (SELECT schema_id FROM proxiima_core.goal WHERE t = NEW.prior_goal_t),
                OLD.owner_id
            ), false))
       OR (NEW.prior_goal_t IS NOT DISTINCT FROM OLD.prior_goal_t
           AND NEW.prior_handle IS DISTINCT FROM OLD.prior_handle)
       OR NOT (
            COALESCE(proxiima_core.schema_evolution_target_matches(
                'goal', OLD.goal_t, NEW.goal_t,
                (SELECT schema_id FROM proxiima_core.goal WHERE t = NEW.goal_t),
                OLD.owner_id
            ), false)
            OR (NEW.goal_t = OLD.goal_t AND NEW.prior_goal_t IS DISTINCT FROM OLD.prior_goal_t)
       )
    THEN
        RAISE EXCEPTION 'append-only: goal replay identity does not accept UPDATE'
            USING ERRCODE = 'PX002';
    END IF;
    RETURN NEW;
END
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_ingest_key_guard()
 RETURNS trigger LANGUAGE plpgsql
AS $function$
BEGIN
    IF NOT proxiima_core.schema_evolution_target_matches(
        'memory', OLD.t, NEW.t,
        (SELECT schema_id FROM proxiima_core.memory_including_forgotten WHERE t = NEW.t),
        OLD.owner_id
    )
       OR NEW.owner_id IS DISTINCT FROM OLD.owner_id
       OR NEW.source_id IS DISTINCT FROM OLD.source_id
       OR NEW.ingest_key IS DISTINCT FROM OLD.ingest_key
    THEN
        RAISE EXCEPTION 'append-only: ingest identity does not accept UPDATE'
            USING ERRCODE = 'PX002';
    END IF;
    RETURN NEW;
END
$function$;

-- Drain the retired Fact schema before destructive DDL.
CREATE OR REPLACE FUNCTION proxiima_core.assert_fact_schema_drained(
    retired_schema_id text, retiring_tables text[]
) RETURNS void
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    surface text;
BEGIN
    IF current_setting('app.proxiima_scope', true) IS DISTINCT FROM 'platform'
       OR NOT EXISTS (
           SELECT 1 FROM pg_roles r
            WHERE r.rolname = current_user AND NOT r.rolsuper AND NOT r.rolbypassrls
              AND pg_has_role(current_user,
                    (SELECT relowner FROM pg_class
                      WHERE oid = 'proxiima_core.memory'::regclass), 'USAGE')
       ) THEN
        RAISE EXCEPTION 'schema DROP requires the migration role in platform scope'
            USING ERRCODE = 'PX002';
    END IF;
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'schema DROP requires READ COMMITTED for a fresh writer-fenced proof'
            USING ERRCODE = 'PX002';
    END IF;
    IF retired_schema_id IS NULL OR btrim(retired_schema_id) = ''
       OR retiring_tables IS NULL OR cardinality(retiring_tables) = 0
       OR array_ndims(retiring_tables) <> 1 THEN
        RAISE EXCEPTION 'schema DROP requires a schema identity and declared sidecar tables'
            USING ERRCODE = 'PX002';
    END IF;

    -- Conflicts with admission's ROW EXCLUSIVE lock and lasts through the
    -- caller's DDL and commit. VOLATILE PL/pgSQL reads get a fresh snapshot
    -- after this wait under READ COMMITTED.
    LOCK TABLE proxiima_core.memory IN SHARE ROW EXCLUSIVE MODE;
    PERFORM proxiima_core.owner_rls_census_table('proxiima_core', 'memory');
    FOREACH surface IN ARRAY retiring_tables LOOP
        IF surface IS NULL OR surface !~ '^[A-Za-z_][A-Za-z0-9_]*\.[A-Za-z_][A-Za-z0-9_]*$'
           OR NOT EXISTS (
            SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname || '.' || c.relname = surface AND c.relkind IN ('r', 'p')
               AND EXISTS (SELECT 1 FROM proxiima_core.spiice_surface s
                            WHERE s.table_name = surface)
        ) THEN
            RAISE EXCEPTION 'schema DROP sidecar % is not an existing declared table', surface
                USING ERRCODE = 'PX002';
        END IF;
    END LOOP;
    IF EXISTS (
        SELECT 1 FROM proxiima_core.memory_including_forgotten m
         WHERE m.schema_id = retired_schema_id OR m.sidecar_tables && retiring_tables
    ) THEN
        RAISE EXCEPTION 'cannot drop schema %: stored admissions still name the schema or its sidecars',
            retired_schema_id
            USING ERRCODE = 'PX002',
                  HINT = 'Run the erase-capable release first, with its registered host inverses and sidecars present, then retry this schema-only migration.';
    END IF;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.assert_fact_schema_drained(text, text[]) FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.assert_declared_sidecar_present() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    surface text := TG_ARGV[0];
    present boolean;
    persisted_sidecars text[];
BEGIN
    IF NOT (surface = ANY (NEW.sidecar_tables)) THEN
        RETURN NULL;
    END IF;
    SELECT m.sidecar_tables
      INTO persisted_sidecars
      FROM proxiima_core.memory_including_forgotten m
     WHERE m.t = NEW.t;
    IF NOT (surface = ANY (COALESCE(persisted_sidecars, '{}'::text[]))) THEN
        IF proxiima_core.schema_evolution_intermediate_memory_schema_permits(
            NEW.t, NEW.schema_id
        ) THEN
            RETURN NULL;
        END IF;
        RAISE EXCEPTION
            'memory % declares % in memory.sidecar_tables with no row in that table',
            NEW.t, surface
            USING ERRCODE = 'PX002';
    END IF;
    EXECUTE format('SELECT EXISTS (SELECT 1 FROM %s WHERE %I = $1)', surface, TG_ARGV[1])
       INTO present
      USING NEW.t;
    IF NOT present THEN
        RAISE EXCEPTION
            'memory % declares % in memory.sidecar_tables with no row in that table',
            NEW.t, surface
            USING ERRCODE = 'PX001', CONSTRAINT = 'sidecar_stamp_without_row',
                  SCHEMA = TG_TABLE_SCHEMA, TABLE = TG_TABLE_NAME,
                  HINT = 'a stamp with no row leaves the Memory declaring sidecar data '
                         || 'it does not have, so its reads, export and transfer come up '
                         || 'short; write through Engine::unit_of_work, which stamps '
                         || 'exactly the tables the write inserts into, in the same '
                         || 'transaction';
    END IF;
    RETURN NULL;
END;
$$;

-- The host read set's local probe (#677): `(t, owner_id)` of each live memory
-- of `ids` the owner scope named by `setting_names`/`setting_values` may read,
-- under owner RLS. The scope is set inside an exception block that always
-- ends by raising: its subtransaction rolls back, and with it every setting
-- the block made, so the reader scope never outlives this one statement (a
-- cancelled or dropped caller included). Security invoker: the caller's RLS
-- is the readability rule.
CREATE OR REPLACE FUNCTION proxiima_core.live_memory_owners_as(
    setting_names text[],
    setting_values text[],
    ids uuid[]
)
 RETURNS TABLE (memory_t uuid, memory_owner uuid)
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    found_t uuid[];
    found_owner uuid[];
BEGIN
    BEGIN
        PERFORM set_config(s.name, s.value, true)
           FROM unnest(setting_names, setting_values) AS s(name, value);
        SELECT array_agg(m.t), array_agg(m.owner_id) INTO found_t, found_owner
          FROM proxiima_core.live_memory m
         WHERE m.t = ANY (ids);
        RAISE EXCEPTION 'restore the owner scope' USING ERRCODE = 'P7677';
    EXCEPTION WHEN SQLSTATE 'P7677' THEN
        NULL;
    END;
    RETURN QUERY SELECT * FROM unnest(found_t, found_owner);
END;
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.assert_erased_pin_target_insert()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    IF pg_trigger_depth() < 2
       OR current_setting('proxiima_core.erased_pin_target_writer', true)
              IS DISTINCT FROM NEW.t::text
    THEN
        RAISE EXCEPTION
            'erased_pin_target is written only by a target deletion trigger'
            USING ERRCODE = 'PX002';
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM proxiima_core.memory_including_forgotten m
         WHERE m.t = NEW.t AND m.kind::text = NEW.kind::text
        UNION ALL
        SELECT 1 FROM proxiima_core.goal g
         WHERE g.t = NEW.t AND NEW.kind = 'goal'
    ) THEN
        RAISE EXCEPTION
            'erased_pin_target % must match the live row being deleted', NEW.t
            USING ERRCODE = 'PX002';
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NEW;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.assert_erased_pin_target_insert() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.assert_memory_declares_sidecar() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    surface text := TG_TABLE_SCHEMA || '.' || TG_TABLE_NAME;
    memory_t uuid := (to_jsonb(NEW) ->> TG_ARGV[0])::uuid;
BEGIN
    IF NOT EXISTS (
        SELECT 1
          FROM proxiima_core.memory_including_forgotten m
         WHERE m.t = memory_t
           AND m.sidecar_tables @> ARRAY[surface]
    ) THEN
        RAISE EXCEPTION
            'sidecar row in % for memory %, which does not declare % in memory.sidecar_tables',
            surface, memory_t, surface
            USING ERRCODE = 'PX001', CONSTRAINT = 'sidecar_row_unstamped',
                  SCHEMA = TG_TABLE_SCHEMA, TABLE = TG_TABLE_NAME,
                  HINT = 'forget, owner erase and owner export all reach a sidecar row '
                         || 'through memory.sidecar_tables and nowhere else, so an undeclared '
                         || 'row is reachable by none of them; write through '
                         || 'Engine::unit_of_work, which stamps the memory row with every '
                         || 'table the write touches, in the same transaction and before the '
                         || 'sidecar row';
    END IF;
    RETURN NEW;
END;
$$;

CREATE OR REPLACE FUNCTION proxiima_core.assert_owner_rls_census(target_schema text)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    base_table text;
    counted integer := 0;
BEGIN
    IF target_schema IS NULL OR to_regnamespace(quote_ident(target_schema)) IS NULL THEN
        RAISE EXCEPTION 'assert_owner_rls_census: schema % does not exist', COALESCE(target_schema, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    FOR base_table IN
        SELECT c.relname
          FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
         WHERE n.nspname = target_schema AND c.relkind IN ('r', 'p')
         ORDER BY c.relname
    LOOP
        PERFORM proxiima_core.owner_rls_census_table(target_schema, base_table);
        counted := counted + 1;
    END LOOP;
    IF counted = 0 THEN
        RAISE EXCEPTION 'assert_owner_rls_census: schema % has no tables', target_schema
            USING ERRCODE = 'PX002';
    END IF;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.assert_owner_rls_census(target_schema text) FROM PUBLIC;
COMMENT ON FUNCTION proxiima_core.assert_owner_rls_census(target_schema text) IS 'Raises on the first base table of the schema without ENABLE/FORCE RLS, the closed policy set and the owner-role platform policy.';

-- A proven original tells its proof, time and tool to the row that follows the
-- decision, in whatever space that row is. A row without words stays blank,
-- so its readers learn nothing (`Proxiima.Decisions.others_learn_only_a_count`).
CREATE OR REPLACE FUNCTION proxiima_core.tell_the_proof()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    UPDATE proxiima_core.decision_sentence s
       SET proof = NEW.proof, said_at = NEW.said_at, tool = NEW.tool,
           recorded_apart = NEW.recorded_apart
     WHERE s.t = NEW.t AND s.slot = NEW.slot AND s.words IS NOT NULL;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NULL;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.tell_the_proof() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.assert_row_not_still_declared() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    surface text := TG_ARGV[0];
    memory_t uuid := (to_jsonb(OLD) ->> TG_ARGV[1])::uuid;
    replaced boolean;
BEGIN
    EXECUTE format('SELECT EXISTS (SELECT 1 FROM %s WHERE %I = $1)', surface, TG_ARGV[1])
       INTO replaced USING memory_t;
    IF replaced AND EXISTS (
        SELECT 1
          FROM proxiima_core.schema_evolution_authority authority
         WHERE authority.xact = pg_current_xact_id()
           AND authority.record_kind = 'memory'
           AND authority.source_id = memory_t
           AND authority.target_id = memory_t
           AND authority.primary_target
    ) THEN
        RETURN NULL;
    END IF;
    IF EXISTS (
        SELECT 1
          FROM proxiima_core.memory_including_forgotten m
         WHERE m.t = memory_t
           AND m.sidecar_tables @> ARRAY[surface]
    ) THEN
        RAISE EXCEPTION
            'memory % still declares % in memory.sidecar_tables, so the row it declares there may not be deleted',
            memory_t, surface
            USING ERRCODE = 'PX002',
                  HINT = 'a stamp whose row was deleted leaves the Memory declaring '
                         || 'sidecar data that is gone, so its reads, export and transfer '
                         || 'come up short and nothing can repair it; delete the memory row '
                         || 'in the same transaction, which is what owner erase does';
    END IF;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION proxiima_core.assert_sidecar_stamp_declared()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
DECLARE
    undeclared text;
BEGIN
    -- Catalog lookup observes a concurrent DROP even when a repeatable-read
    -- writer's data snapshot still contains the registration. Admission
    -- already holds the memory writer lock, so the DROP guard cannot pass
    -- until this transaction ends.
    SELECT stamped INTO undeclared
      FROM unnest(NEW.sidecar_tables) AS stamped
     WHERE NOT EXISTS (
               SELECT 1
                 FROM proxiima_core.spiice_surface fs
                WHERE fs.table_name = stamped
                  AND to_regclass(fs.table_name) IS NOT NULL
           )
     LIMIT 1;
    IF undeclared IS NOT NULL THEN
        RAISE EXCEPTION
            'memory.sidecar_tables names %, which no spiice declares in proxiima_core.spiice_surface',
            undeclared
            USING ERRCODE = 'PX001', CONSTRAINT = 'sidecar_not_declared';
    END IF;
    RETURN NEW;
END;
$function$;

-- Immutability functions

CREATE OR REPLACE FUNCTION proxiima_core.enforce_installation_immutable()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    RAISE EXCEPTION 'write-once: the installation identity cannot be changed or removed'
        USING ERRCODE = 'PX002';
END;
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.enforce_publication_immutable()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    IF NEW.t IS DISTINCT FROM OLD.t
        OR NEW.event_id IS DISTINCT FROM OLD.event_id
        OR NEW.event_type IS DISTINCT FROM OLD.event_type
        OR NEW.envelope IS DISTINCT FROM OLD.envelope
        OR NEW.envelope_digest IS DISTINCT FROM OLD.envelope_digest
        OR NEW.owner_id IS DISTINCT FROM OLD.owner_id
        OR NEW.schema_id IS DISTINCT FROM OLD.schema_id
        OR NEW.schema_version IS DISTINCT FROM OLD.schema_version
        OR NEW.captured_at IS DISTINCT FROM OLD.captured_at
    THEN
        RAISE EXCEPTION
            'append-only: publication_outbox does not accept UPDATE of the captured event'
            USING ERRCODE = 'PX002';
    END IF;
    RETURN NEW;
END;
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.enforce_publication_origin_immutable()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    RAISE EXCEPTION 'append-only: publication_origin identity cannot be updated'
        USING ERRCODE = 'PX002';
END;
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.enforce_row_append_only()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    RAISE EXCEPTION 'append-only: % does not accept UPDATE', TG_TABLE_NAME
        USING ERRCODE = 'PX002';
END;
$function$;

-- Embedding functions

-- #519: a head deleted or moved to another owner leaves index debt in the
-- same transaction (migration 0050 describes the queue). One row per key:
-- the newest change replaces an older one. A statement trigger writes a whole
-- erase's deletes in one insert; an owner move, which only a transfer makes,
-- is one row's.
CREATE OR REPLACE FUNCTION proxiima_core.embedding_heads_deleted_index_debt() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO proxiima_core.vector_index_debt
        (entity_id, model_id, dim, owner_id, op, generation, moved_from_generation, enqueued_at)
    SELECT entity_id, model_id, dim, owner_id, 'delete', 0, 0, clock_timestamp() FROM deleted_heads
    ON CONFLICT (entity_id, model_id, dim) DO UPDATE
        SET owner_id = EXCLUDED.owner_id,
            op = EXCLUDED.op,
            generation = 0,
            moved_from_generation = 0,
            enqueued_at = clock_timestamp(),
            xact = pg_current_xact_id();
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION proxiima_core.embedding_head_moved_index_debt() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO proxiima_core.vector_index_debt
        (entity_id, model_id, dim, owner_id, op, generation, moved_from_generation, enqueued_at)
    VALUES (NEW.entity_id, NEW.model_id, NEW.dim, NEW.owner_id, 'owner', 0, 0, clock_timestamp())
    ON CONFLICT (entity_id, model_id, dim) DO UPDATE
        SET owner_id = EXCLUDED.owner_id,
            op = CASE WHEN proxiima_core.vector_index_debt.op = 'delete'
                      THEN 'delete'
                      ELSE 'owner' END,
            generation = 0,
            moved_from_generation = CASE
                WHEN proxiima_core.vector_index_debt.op = 'delete'
                 AND proxiima_core.vector_index_debt.generation > 0
                THEN proxiima_core.vector_index_debt.generation
                WHEN proxiima_core.vector_index_debt.op = 'delete'
                 AND proxiima_core.vector_index_debt.moved_from_generation > 0
                THEN proxiima_core.vector_index_debt.moved_from_generation
                ELSE 0 END,
            enqueued_at = CASE
                WHEN proxiima_core.vector_index_debt.op = 'delete'
                 AND (proxiima_core.vector_index_debt.generation > 0
                      OR proxiima_core.vector_index_debt.moved_from_generation > 0)
                THEN proxiima_core.vector_index_debt.enqueued_at
                ELSE clock_timestamp() END,
            xact = pg_current_xact_id();
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION proxiima_core.memory_head_changed_index_debt() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    INSERT INTO proxiima_core.vector_index_debt
        (entity_id, model_id, dim, owner_id, op, generation, moved_from_generation, enqueued_at)
    SELECT eh.entity_id, eh.model_id, eh.dim, eh.owner_id, 'head', 0, 0, clock_timestamp()
      FROM proxiima_core.embedding_heads eh
     WHERE eh.entity_id = OLD.t
        OR (TG_OP = 'UPDATE' AND eh.entity_id = NEW.t)
    ON CONFLICT (entity_id, model_id, dim) DO UPDATE
        SET owner_id = CASE WHEN proxiima_core.vector_index_debt.op = 'delete'
                            THEN proxiima_core.vector_index_debt.owner_id
                            ELSE EXCLUDED.owner_id END,
            op = CASE WHEN proxiima_core.vector_index_debt.op IN ('delete', 'owner')
                      THEN proxiima_core.vector_index_debt.op
                      ELSE 'head' END,
            generation = CASE WHEN proxiima_core.vector_index_debt.op = 'delete'
                                   AND proxiima_core.vector_index_debt.generation > 0
                              THEN proxiima_core.vector_index_debt.generation
                              ELSE 0 END,
            moved_from_generation = CASE
                WHEN proxiima_core.vector_index_debt.op = 'delete'
                 AND proxiima_core.vector_index_debt.moved_from_generation > 0
                THEN proxiima_core.vector_index_debt.moved_from_generation
                ELSE 0 END,
            enqueued_at = CASE
                WHEN proxiima_core.vector_index_debt.op = 'delete'
                 AND (proxiima_core.vector_index_debt.generation > 0
                      OR proxiima_core.vector_index_debt.moved_from_generation > 0)
                THEN proxiima_core.vector_index_debt.enqueued_at
                ELSE clock_timestamp() END,
            xact = pg_current_xact_id();
    RETURN NULL;
END;
$$;

-- Erasure functions

CREATE OR REPLACE FUNCTION proxiima_core.erased_pin_target_append_only()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    RAISE EXCEPTION 'erased_pin_target is append-only'
        USING ERRCODE = 'PX002';
END;
$function$;

-- `Causa.ErasedPinTarget` and `Causa.principle_6_erasure_leaves_no_dangling_pin`.
CREATE OR REPLACE FUNCTION proxiima_core.record_erased_pin_target(target uuid, target_kind proxiima_core.pin_target_kind)
 RETURNS void
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    existing_kind proxiima_core.pin_target_kind;
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    SELECT kind INTO existing_kind
      FROM proxiima_core.erased_pin_target
     WHERE t = target;
    IF FOUND THEN
        IF existing_kind <> target_kind THEN
            RAISE EXCEPTION
                'erased pin target % already records kind %, not %',
                target, existing_kind, target_kind
                USING ERRCODE = 'PX002';
        END IF;
        PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
        RETURN;
    END IF;
    PERFORM set_config('proxiima_core.erased_pin_target_writer', target::text, true);
    INSERT INTO proxiima_core.erased_pin_target (t, kind)
    VALUES (target, target_kind);
    PERFORM set_config('proxiima_core.erased_pin_target_writer', '', true);
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.record_erased_pin_target(target uuid, target_kind proxiima_core.pin_target_kind) FROM PUBLIC;

-- Goal functions

-- `Causa.hard_erase_goal_records_kind`.
CREATE OR REPLACE FUNCTION proxiima_core.goal_erase_witness()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    IF EXISTS (
        SELECT 1
          FROM proxiima_core.schema_evolution_terminal_mappings(NULL, ARRAY[OLD.t]) mapping
          JOIN proxiima_core.goal target
            ON target.t = mapping.target_id AND target.schema_id = mapping.target_schema
           AND target.owner_id = mapping.record_owner
         WHERE mapping.record_kind = 'goal' AND mapping.record_owner = OLD.owner_id
           AND mapping.source_id = OLD.t AND mapping.source_schema = OLD.schema_id
    ) THEN
        PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
        RETURN OLD;
    END IF;
    PERFORM proxiima_core.lock_erased_target(OLD.t, OLD.owner_id);
    PERFORM proxiima_core.record_erased_pin_target(OLD.t, 'goal');
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN OLD;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.goal_erase_witness() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.goal_head_t_only()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    IF proxiima_core.schema_evolution_mapping_matches('goal', OLD.t, NEW.t, OLD.schema_id, NEW.schema_id, OLD.owner_id)
       AND proxiima_core.schema_evolution_head_permits('goal', OLD.t, NEW.t, OLD.handle, NEW.handle) THEN
        IF NEW.handle IS DISTINCT FROM OLD.handle OR NEW.owner_id IS DISTINCT FROM OLD.owner_id
           OR NEW.authority_generation < OLD.authority_generation
        THEN
            RAISE EXCEPTION 'schema evolution may not alter Goal handle, owner, or authority generation'
                USING ERRCODE = 'PX002';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.handle IS DISTINCT FROM OLD.handle
       OR NEW.schema_id IS DISTINCT FROM OLD.schema_id
       OR NEW.owner_id IS DISTINCT FROM OLD.owner_id
       OR NEW.authority_generation IS DISTINCT FROM OLD.authority_generation THEN
        RAISE EXCEPTION 'goal_head is frozen except t and forgotten_at'
            USING ERRCODE = 'PX002';
    END IF;
    -- Only a closed series, so no version arrives while it is hidden:
    -- `Proxiima.ForgetRestore.no_version_follows_a_forget`.
    IF NEW.forgotten_at IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM proxiima_core.goal g
         WHERE g.t = NEW.t AND g.state IN ('Achieved', 'Abandoned')
    ) THEN
        RAISE EXCEPTION 'only a closed goal is forgotten'
            USING ERRCODE = 'PX002';
    END IF;
    RETURN NEW;
END;
$function$;

-- A forget and a restore of a series mark each of its versions.
CREATE OR REPLACE FUNCTION proxiima_core.goal_head_forgotten()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    UPDATE proxiima_core.goal SET forgotten_at = NEW.forgotten_at
     WHERE handle = NEW.handle;
    RETURN NULL;
END;
$function$;

-- `Proxiima.Goals.GoalState.terminal`.
CREATE OR REPLACE FUNCTION proxiima_core.goal_no_later_after_terminal()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    IF EXISTS (
        SELECT 1 FROM proxiima_core.goal source
         WHERE source.handle = NEW.handle AND source.owner_id = NEW.owner_id
           AND source.state = NEW.state
           AND proxiima_core.schema_evolution_mapping_matches(
               'goal', source.t, NEW.t, source.schema_id, NEW.schema_id, source.owner_id)
    ) THEN
        RETURN NEW;
    END IF;
    IF EXISTS (
        SELECT 1 FROM proxiima_core.goal g
         WHERE g.handle = NEW.handle
           AND g.state IN ('Achieved', 'Abandoned')
           AND g.t <> NEW.t
    ) THEN
        RAISE EXCEPTION 'terminal goal admits no later t'
            USING ERRCODE = 'PX001', CONSTRAINT = 'terminal_goal_later';
    END IF;
    RETURN NEW;
END;
$function$;

-- `Proxiima.Goals.parentRevision`.
CREATE OR REPLACE FUNCTION proxiima_core.goal_parent_fixed()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    -- #514: a series keeps the parent it was decomposed under.
    IF EXISTS (
        SELECT 1
          FROM proxiima_core.goal prior
          JOIN proxiima_core.goal_head target_head ON target_head.handle = NEW.handle
         WHERE prior.handle = NEW.handle
           AND proxiima_core.schema_evolution_mapping_matches(
               'goal', prior.t, NEW.t, prior.schema_id, target_head.schema_id, prior.owner_id)
    ) THEN
        RETURN NEW;
    END IF;
    IF EXISTS (
        SELECT 1 FROM proxiima_core.goal g
         WHERE g.handle = NEW.handle
           AND g.parent_handle IS DISTINCT FROM NEW.parent_handle
    ) THEN
        RAISE EXCEPTION 'goal series parent is fixed'
            USING ERRCODE = 'PX001', CONSTRAINT = 'series_identity_fixed';
    END IF;
    -- `Proxiima.Goals.followRevision`: a series keeps the follow-up it was
    -- set with, so a reverse read holds of every version, imports included.
    IF EXISTS (
        SELECT 1 FROM proxiima_core.goal g
         WHERE g.handle = NEW.handle
           AND g.follows_handle IS DISTINCT FROM NEW.follows_handle
    ) THEN
        RAISE EXCEPTION 'goal series follow-up is fixed'
            USING ERRCODE = 'PX001', CONSTRAINT = 'series_identity_fixed';
    END IF;
    RETURN NEW;
END;
$function$;

-- `Causa.replayEvidence`, the read `Proxiima.Goals.evidenceDeclaration`
-- states: the evidence in force at version `upto` of the Goal series
-- `series`, folded over the series' rows up to it in `t` order. Each row is
-- decoded alone by `Proxiima.Goals.rowStatement` (`Causa.decodeRow`): an
-- Achieved row appends, a non-empty list or `evidence_cleared` revises, any
-- other row is silent. So the latest revising row gives the list, and the
-- Achieved row, terminal and so at most one, appends the handles it adds.
-- `declared_by` is the row that declared, and pins, each handle; no row
-- holds a handle it did not declare.
--
-- Invoker rights: the caller's `goal` read policy decides the rows folded.
-- An owner reads its whole series, and `goal_read_admitted` admits every
-- row of a granted series, so a guest folds the same rows as the owner.
--
-- Cost: the series' rows up to `upto` are read twice, once for the latest
-- revising row and once for the Achieved row (a bitmap scan of `goal_pkey`
-- in measured plans, not a backward walk that stops at the first match). A
-- series holds tens of rows. No pinned search_path, so the planner inlines
-- it into the calling statement; every name in it is qualified.
CREATE OR REPLACE FUNCTION proxiima_core.goal_evidence_in_force(series uuid, upto uuid)
 RETURNS TABLE(ordinal bigint, memory_t uuid, declared_by uuid)
 LANGUAGE sql
 STABLE
AS $function$
    WITH revised AS (
        SELECT s.t, s.evidence_t
          FROM proxiima_core.goal s
         WHERE s.handle = series AND s.t <= upto
           AND s.state <> 'Achieved'::proxiima_core.goal_state
           AND (s.evidence_t <> '{}'::uuid[] OR s.evidence_cleared)
         ORDER BY s.t DESC
         LIMIT 1
    ), base AS (
        SELECT p.ord, p.id, r.t
          FROM revised r
         CROSS JOIN LATERAL unnest(r.evidence_t) WITH ORDINALITY AS p(id, ord)
    ), appended AS (
        SELECT p.ord, p.id, s.t
          FROM proxiima_core.goal s
         CROSS JOIN LATERAL unnest(s.evidence_t) WITH ORDINALITY AS p(id, ord)
         WHERE s.handle = series AND s.t <= upto
           AND s.state = 'Achieved'::proxiima_core.goal_state
           AND p.id NOT IN (SELECT b.id FROM base b)
    )
    SELECT pg_catalog.row_number() OVER (ORDER BY x.part, x.ord), x.id, x.t
      FROM (SELECT 0 AS part, b.ord, b.id, b.t FROM base b
            UNION ALL
            SELECT 1, a.ord, a.id, a.t FROM appended a) x
$function$;

-- `Causa.goal_motivations_valid`. The trigger also checks declared pins against erasure.
-- `Proxiima.Identity.admissionIdAvailable`.
CREATE OR REPLACE FUNCTION proxiima_core.goal_pin_target_checks()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
    pin uuid;
    kept_evidence uuid[] := '{}';
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    -- `Proxiima.Goals.changeFactRead`: only the original row, rewritten in
    -- place, keeps the evidence it already held.
    IF TG_OP = 'UPDATE' THEN
        kept_evidence := OLD.evidence_t;
    END IF;
    PERFORM proxiima_core.lock_pin_targets(
        array_remove(
            ARRAY[NEW.t, NEW.close_fact_t, NEW.assignment_t, NEW.write_act_t],
            NULL
        ) || NEW.dependency_t || NEW.evidence_t || NEW.motivated_by
    );
    SELECT e.t INTO pin
      FROM proxiima_core.erased_pin_target e
     WHERE e.t = ANY (
         array_remove(
             ARRAY[NEW.close_fact_t, NEW.assignment_t, NEW.write_act_t], NULL
         ) || NEW.dependency_t || NEW.motivated_by
     )
       AND NOT proxiima_core.schema_evolution_existing_pin_permits('goal', NEW.t, e.t)
     UNION ALL
    SELECT e.t
      FROM proxiima_core.erased_pin_target e
     WHERE e.t = ANY (NEW.evidence_t)
       AND e.t <> ALL (kept_evidence)
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'goal declaration names erased target %', pin
            USING ERRCODE = 'PX002';
    END IF;
    IF EXISTS (SELECT 1 FROM proxiima_core.erased_pin_target WHERE t = NEW.t)
       OR EXISTS (SELECT 1 FROM proxiima_core.memory_including_forgotten WHERE t = NEW.t)
    THEN
        RAISE EXCEPTION 'goal t % collides with an existing entity', NEW.t
            USING ERRCODE = 'PX001', CONSTRAINT = 'version_taken';
    END IF;
    -- `Proxiima.Goals.changeFactRead`: a goal-change Fact of this store is no
    -- evidence. Another store's is refused where its answer is read. Only the
    -- original row, rewritten in place, keeps the evidence it already held.
    SELECT p.id INTO pin
      FROM unnest(NEW.evidence_t) AS p(id)
      JOIN proxiima_core.memory_including_forgotten m ON m.t = p.id
     WHERE m.schema_id = 'core/goal-change-v1'
       AND p.id <> ALL (kept_evidence)
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'evidence % names a goal-change Fact, which is no pin target', pin
            USING ERRCODE = 'PX001', CONSTRAINT = 'goal_change_pinned';
    END IF;
    IF EXISTS (
        SELECT 1
          FROM unnest(NEW.motivated_by) AS p(id)
          LEFT JOIN proxiima_core.memory_including_forgotten m ON m.t = p.id
         WHERE (m.t IS NULL OR m.kind <> 'perspective'::proxiima_core.memory_kind)
           AND NOT (m.t IS NULL AND EXISTS (
               SELECT 1 FROM proxiima_core.erased_pin_target e
                WHERE e.t=p.id AND e.kind='perspective'
                  AND proxiima_core.schema_evolution_existing_pin_permits('goal', NEW.t, p.id)
           ))
           AND NOT proxiima_core.import_endpoint_permits(previous_scope, NEW.t, p.id)
    ) THEN
        RAISE EXCEPTION 'goal motivation targets must be Perspective versions'
            USING ERRCODE = 'PX001', CONSTRAINT = 'goal_motivation_not_perspective';
    END IF;
    IF EXISTS (
        SELECT 1
          FROM unnest(NEW.motivated_by) AS p(id)
          JOIN proxiima_core.memory_including_forgotten m ON m.t = p.id
         WHERE m.owner_id <> NEW.owner_id
    ) THEN
        RAISE EXCEPTION 'goal motivation target owner differs from Goal owner'
            USING ERRCODE = 'PX001', CONSTRAINT = 'goal_motivation_owner_differs';
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NEW;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.goal_pin_target_checks() FROM PUBLIC;

-- Group functions

-- The platform gateway acquires all trees before these ordered kind and
-- projection keys. Keep the key construction beside the membership writers.
CREATE OR REPLACE FUNCTION proxiima_core.lock_authority_targets(p_owners uuid[], p_subjects uuid[])
 RETURNS void
 LANGUAGE plpgsql VOLATILE SECURITY INVOKER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    target uuid;
BEGIN
    FOR target IN SELECT DISTINCT id FROM unnest(p_owners) AS ids(id) ORDER BY id
    LOOP
        PERFORM pg_advisory_xact_lock(
            hashtextextended('proxiima-owner-kind:' || target::text, 0));
    END LOOP;
    FOR target IN SELECT DISTINCT id FROM unnest(p_subjects) AS ids(id) ORDER BY id
    LOOP
        PERFORM pg_advisory_xact_lock(
            hashtextextended('proxiima-group-projection:' || target::text, 0));
    END LOOP;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.lock_authority_targets(uuid[], uuid[]) FROM PUBLIC;

-- The authenticated subject's authority projection is distinct from memory
-- owner reach. VOLATILE gives the query after a lock wait a fresh snapshot.
-- This read uses the unit's own authenticated person.
CREATE OR REPLACE FUNCTION proxiima_core.read_subject_authority(p_subject uuid)
 RETURNS TABLE(group_id uuid, read_ceiling proxiima_core.memory_ceiling,
               write_ceiling proxiima_core.memory_ceiling,
               goal_access proxiima_core.goal_access, administers boolean, manage boolean)
 LANGUAGE plpgsql VOLATILE SECURITY INVOKER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_subject text := current_setting('app.authority_subject', true);
BEGIN
    IF current_setting('app.proxiima_scope', true) IS DISTINCT FROM 'owner'
       OR p_subject IS NULL
       OR NULLIF(current_setting('app.subject', true), '')::uuid IS DISTINCT FROM p_subject
    THEN
        RAISE EXCEPTION USING ERRCODE = 'PX002',
            MESSAGE = 'authority reads require the authenticated subject';
    END IF;
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION USING ERRCODE = 'PX001', CONSTRAINT = 'read_committed_required',
            MESSAGE = 'authority reads require READ COMMITTED';
    END IF;
    -- Membership writers take owner-kind before rebuilding the projection.
    -- The latter fence covers an empty projection and inherited memberships.
    PERFORM pg_advisory_xact_lock_shared(
        hashtextextended('proxiima-owner-kind:' || p_subject::text, 0));
    PERFORM pg_advisory_xact_lock_shared(
        hashtextextended('proxiima-group-projection:' || p_subject::text, 0));
    PERFORM set_config('app.authority_subject', p_subject::text, true);
    IF EXISTS (SELECT 1 FROM proxiima_core.owners o
                WHERE o.owner_id = p_subject AND o.kind = 'group') THEN
        RAISE EXCEPTION USING ERRCODE = 'PX001', CONSTRAINT = 'authority_subject_not_person',
            MESSAGE = 'authority subject must be a person';
    END IF;
    RETURN QUERY
        SELECT m.group_id, m.read_ceiling, m.write_ceiling, m.goal_access,
               m.administers, m.manage
          FROM proxiima_core.group_role_projection m
         WHERE m.member_user_id = p_subject
         ORDER BY m.group_id;
    PERFORM set_config('app.authority_subject', COALESCE(previous_subject, ''), true);
EXCEPTION WHEN OTHERS THEN
    PERFORM set_config('app.authority_subject', COALESCE(previous_subject, ''), true);
    RAISE;
END
$function$;

-- `Proxiima.OwnerAuthority.groupForest`. A parent can have multiple children at any nesting depth.
CREATE OR REPLACE FUNCTION proxiima_core.group_edge_before_write()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    IF TG_OP = 'DELETE' THEN
        PERFORM proxiima_core.lock_group_tree(OLD.child_group_id);
        PERFORM pg_advisory_xact_lock(
            hashtextextended('proxiima-owner-kind:' || OLD.child_group_id::text, 0));
        PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
        RETURN OLD;
    END IF;
    IF TG_OP = 'UPDATE' AND (NEW.child_group_id, NEW.parent_group_id) <> (OLD.child_group_id, OLD.parent_group_id) THEN
        RAISE EXCEPTION 'group edge identity is immutable'
            USING ERRCODE = 'PX002';
    END IF;
    PERFORM proxiima_core.lock_group_trees(NEW.child_group_id, NEW.parent_group_id);
    IF NEW.child_group_id <= NEW.parent_group_id THEN
        PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-owner-kind:' || NEW.child_group_id::text, 0));
        PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-owner-kind:' || NEW.parent_group_id::text, 0));
    ELSE
        PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-owner-kind:' || NEW.parent_group_id::text, 0));
        PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-owner-kind:' || NEW.child_group_id::text, 0));
    END IF;
    IF NEW.child_group_id = NEW.parent_group_id THEN
        RAISE EXCEPTION 'a group cannot contain itself'
            USING ERRCODE = 'PX001', CONSTRAINT = 'group_contains_itself';
    END IF;
    IF EXISTS (
        WITH RECURSIVE descendants(group_id) AS (
            SELECT NEW.parent_group_id
          UNION ALL SELECT e.parent_group_id FROM descendants d
            JOIN proxiima_core.group_edges e ON e.child_group_id = d.group_id
        ) SELECT 1 FROM descendants WHERE group_id = NEW.child_group_id
    ) THEN
        RAISE EXCEPTION 'group edge would create a cycle'
            USING ERRCODE = 'PX001', CONSTRAINT = 'group_cycle';
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.group_edge_before_write() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.group_lock_request_cleanup()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    DELETE FROM proxiima_core.group_lock_request WHERE request_id = NEW.request_id;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.group_lock_request_cleanup() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.group_lock_request_trigger()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    IF TG_OP = 'INSERT' THEN
        IF NEW.right_group_id IS NULL THEN
            PERFORM proxiima_core.lock_group_tree(NEW.left_group_id);
        ELSE
            PERFORM proxiima_core.lock_group_trees(NEW.left_group_id, NEW.right_group_id);
        END IF;
        IF NEW.right_group_id IS NULL THEN
            NEW.member_is_group := false;
        ELSE
            IF NEW.left_group_id <= NEW.right_group_id THEN
                PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-owner-kind:' || NEW.left_group_id::text, 0));
                PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-owner-kind:' || NEW.right_group_id::text, 0));
            ELSE
                PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-owner-kind:' || NEW.right_group_id::text, 0));
                PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-owner-kind:' || NEW.left_group_id::text, 0));
            END IF;
            SELECT EXISTS (
                SELECT 1 FROM proxiima_core.owners
                 WHERE owner_id = NEW.right_group_id AND kind = 'group'
            ) INTO NEW.member_is_group;
        END IF;
        PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
        RETURN NEW;
    END IF;
    RETURN OLD;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.group_lock_request_trigger() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.group_membership_before_write()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    member_kind proxiima_core.owner_kind;
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    PERFORM proxiima_core.lock_group_tree(COALESCE(NEW.group_id, OLD.group_id));
    -- `Proxiima.HolderCaps.adminRowWriteAdmitted`.
    IF TG_OP <> 'INSERT' AND OLD.relation = 'admin'
       AND (TG_OP = 'DELETE' OR NEW.relation <> 'admin')
       AND EXISTS (SELECT 1 FROM proxiima_core.group_account
                    WHERE group_id = OLD.group_id AND account_id = OLD.member_user_id) THEN
        RAISE EXCEPTION 'the account of a group keeps its admin row until another account is named'
            USING ERRCODE = 'PX001', CONSTRAINT = 'group_account_admin';
    END IF;
    IF TG_OP = 'DELETE' THEN
        PERFORM pg_advisory_xact_lock(
            hashtextextended('proxiima-owner-kind:' || OLD.member_user_id::text, 0));
        PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
        RETURN OLD;
    END IF;
    IF TG_OP = 'UPDATE' AND (NEW.group_id, NEW.member_user_id) <> (OLD.group_id, OLD.member_user_id) THEN
        RAISE EXCEPTION 'membership identity is immutable'
            USING ERRCODE = 'PX002';
    END IF;
    PERFORM pg_advisory_xact_lock(
        hashtextextended('proxiima-owner-kind:' || NEW.member_user_id::text, 0));
    SELECT kind INTO member_kind FROM proxiima_core.owners WHERE owner_id = NEW.member_user_id;
    IF member_kind = 'group' THEN
        RAISE EXCEPTION 'owner % is a group; use the group edge write', NEW.member_user_id
            USING ERRCODE = 'PX001', CONSTRAINT = 'member_is_group';
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.group_membership_before_write() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.group_projection_after_write()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    users uuid[];
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    IF TG_TABLE_NAME = 'group_memberships' THEN
        users := ARRAY[COALESCE(NEW.member_user_id, OLD.member_user_id)];
    ELSE
        WITH RECURSIVE descendants(group_id) AS (
            SELECT COALESCE(NEW.child_group_id, OLD.child_group_id)
          UNION ALL SELECT e.child_group_id FROM descendants d
            JOIN proxiima_core.group_edges e ON e.parent_group_id = d.group_id
        )
        SELECT COALESCE(array_agg(DISTINCT m.member_user_id), '{}') INTO users
          FROM descendants d JOIN proxiima_core.group_memberships m ON m.group_id = d.group_id;
    END IF;
    IF cardinality(users) > 0 THEN PERFORM proxiima_core.rebuild_group_role_projection(users); END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.group_projection_after_write() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.group_projection_write_guard()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    IF current_setting('proxiima.projection_maintenance', true) IS DISTINCT FROM 'on'
       OR pg_trigger_depth() < 2 THEN
        RAISE EXCEPTION 'group_role_projection is maintained by membership triggers'
            USING ERRCODE = 'PX002';
    END IF;
    RETURN COALESCE(NEW, OLD);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.group_projection_write_guard() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.group_tree_root(p_group uuid)
 RETURNS uuid
 LANGUAGE sql
 STABLE SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
    WITH RECURSIVE parents(group_id, depth) AS (
        SELECT p_group, 0
      UNION ALL
        SELECT e.parent_group_id, p.depth + 1
          FROM parents p JOIN proxiima_core.group_edges e
            ON e.child_group_id = p.group_id
    )
    SELECT group_id FROM parents ORDER BY depth DESC LIMIT 1
$function$;
REVOKE ALL ON FUNCTION proxiima_core.group_tree_root(p_group uuid) FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.group_truncate_guard()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    RAISE EXCEPTION '% cannot be truncated; membership projection requires row triggers', TG_TABLE_NAME
        USING ERRCODE = 'PX002';
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.group_truncate_guard() FROM PUBLIC;

-- `Causa.Group.mount` and `Causa.Group.union`.
CREATE OR REPLACE FUNCTION proxiima_core.rebuild_group_role_projection(p_users uuid[])
 RETURNS void
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    user_row record;
    user_id uuid;
    accounts uuid[];
    previous_scope text := current_setting('app.proxiima_scope', true);
    previous_maintenance text := current_setting('proxiima.projection_maintenance', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    PERFORM set_config('proxiima.projection_maintenance', 'on', true);
    -- A change of roles moves holdings between each user and the accounts of
    -- the groups they gain or lose a role in (`Proxiima.HolderCaps.holderOf`).
    SELECT COALESCE(array_agg(a.account_id), '{}') INTO accounts
      FROM proxiima_core.group_role_projection p
      JOIN proxiima_core.group_account a ON a.group_id = p.group_id
     WHERE p.member_user_id = ANY (p_users);
    FOR user_row IN
        SELECT DISTINCT u AS user_id
          FROM unnest(COALESCE(p_users, '{}')) AS u
         ORDER BY u
    LOOP
        user_id := user_row.user_id;
        PERFORM pg_advisory_xact_lock(
            hashtextextended('proxiima-group-projection:' || user_id::text, 0));
        DELETE FROM proxiima_core.group_role_projection WHERE member_user_id = user_id;
        INSERT INTO proxiima_core.group_role_projection
        (member_user_id, group_id, read_ceiling, write_ceiling, goal_access, administers, manage)
    WITH RECURSIVE paths(member_user_id, group_id, read_ceiling, write_ceiling,
                         goal_access, administers, manage) AS (
        SELECT m.member_user_id, m.group_id, r.read_ceiling, r.write_ceiling,
               r.goal_access, r.administers, r.manage
          FROM proxiima_core.group_memberships m
          JOIN proxiima_core.relation_roles() r ON r.relation = m.relation
         WHERE m.member_user_id = user_id
        UNION ALL
        SELECT p.member_user_id, e.parent_group_id,
               LEAST(p.read_ceiling, r.read_ceiling),
               LEAST(p.write_ceiling, r.write_ceiling),
               LEAST(p.goal_access, r.goal_access),
               p.administers AND r.administers,
               p.manage AND r.manage
          FROM paths p JOIN proxiima_core.group_edges e ON e.child_group_id = p.group_id
          JOIN proxiima_core.relation_roles() r ON r.relation = e.relation
    )
    SELECT member_user_id, group_id, max(read_ceiling), max(write_ceiling),
           max(goal_access), bool_or(administers), bool_or(manage)
      FROM paths GROUP BY member_user_id, group_id;
    END LOOP;
    -- Both sides, held as the commit-time check holds them
    -- (`Proxiima.HolderCaps.writeLockOrder`), so a check never reads a
    -- holder's holdings half moved.
    PERFORM proxiima_core.holder_lock(p_users || accounts || ARRAY(
        SELECT a.account_id
          FROM proxiima_core.group_role_projection p
          JOIN proxiima_core.group_account a ON a.group_id = p.group_id
         WHERE p.member_user_id = ANY (p_users)));
    PERFORM set_config('proxiima.projection_maintenance', COALESCE(previous_maintenance, ''), true);
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.rebuild_group_role_projection(p_users uuid[]) FROM PUBLIC;

-- Owner-RLS installation functions

CREATE OR REPLACE FUNCTION proxiima_core.install_owner_rls(target_schema text, owner_id_tables text[], fk_parent_tables text[], ownerless_tables text[], memory_owner_tables text[] DEFAULT '{}'::text[])
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    classified text[] := COALESCE(owner_id_tables, '{}') || COALESCE(fk_parent_tables, '{}')
        || COALESCE(ownerless_tables, '{}') || COALESCE(memory_owner_tables, '{}');
    listed text;
    relation record;
    parents jsonb := '{}';
    chain text;
    hops integer;
    class proxiima_core.owner_rls_class;
    classes integer;
    installed integer := 0;
    follows text[];
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    IF target_schema IS NULL OR target_schema IN ('proxiima_core', 'public', 'information_schema')
       OR target_schema LIKE 'pg\_%' THEN
        RAISE EXCEPTION 'install_owner_rls: % is not a spiice schema', COALESCE(target_schema, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    IF to_regnamespace(quote_ident(target_schema)) IS NULL THEN
        RAISE EXCEPTION 'install_owner_rls: schema % does not exist', target_schema
            USING ERRCODE = 'PX002';
    END IF;
    -- The host's Follows tables of this schema (sync_owner_follows): each
    -- gets the follows rule whatever class it is listed in, and needs no
    -- listing at all.
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    SELECT COALESCE(array_agg(substr(f.table_name, length(target_schema) + 2)), '{}')
      INTO follows
      FROM proxiima_core.owner_follows AS f
     WHERE split_part(f.table_name, '.', 1) = target_schema;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    FOREACH listed IN ARRAY classified LOOP
        classes := (listed = ANY(COALESCE(owner_id_tables, '{}')))::integer
            + (listed = ANY(COALESCE(fk_parent_tables, '{}')))::integer
            + (listed = ANY(COALESCE(ownerless_tables, '{}')))::integer
            + (listed = ANY(COALESCE(memory_owner_tables, '{}')))::integer;
        IF classes > 1 THEN
            RAISE EXCEPTION 'install_owner_rls: %.% is classified % times', target_schema, listed, classes
                USING ERRCODE = 'PX002';
        END IF;
        IF NOT EXISTS (
            SELECT 1 FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
             WHERE n.nspname = target_schema AND c.relname = listed AND c.relkind IN ('r', 'p')
        ) THEN
            RAISE EXCEPTION 'install_owner_rls: classified table %.% does not exist', target_schema, listed
                USING ERRCODE = 'PX002';
        END IF;
    END LOOP;

    -- Each FK-parent table's owner-bearing FK, resolved before any policy.
    FOR relation IN
        SELECT c.oid, c.relname,
               EXISTS (
                   SELECT 1 FROM pg_attribute AS a
                    WHERE a.attrelid = c.oid AND a.attname = 'owner_id'
                      AND NOT a.attisdropped AND a.attnum > 0
               ) AS has_owner_id
          FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
         WHERE n.nspname = target_schema AND c.relkind IN ('r', 'p')
           AND c.relname = ANY(COALESCE(fk_parent_tables, '{}'))
         ORDER BY c.relname
    LOOP
        IF relation.has_owner_id THEN
            RAISE EXCEPTION 'install_owner_rls: %.% has an owner_id column but is not in owner_id_tables',
                target_schema, relation.relname
                USING ERRCODE = 'PX002';
        END IF;
        parents := parents || jsonb_build_object(relation.relname,
            proxiima_core.owner_rls_parent_fk('install_owner_rls', target_schema, relation.relname));
    END LOOP;
    FOR chain IN SELECT jsonb_object_keys(parents) LOOP
        listed := chain;
        hops := 0;
        WHILE parents -> listed ->> 'parent_schema' = target_schema
              AND parents ? (parents -> listed ->> 'parent_table') LOOP
            listed := parents -> listed ->> 'parent_table';
            hops := hops + 1;
            IF listed = chain OR hops > 1000 THEN
                RAISE EXCEPTION 'install_owner_rls: %.% reaches itself through its parent FKs; its policies would recurse',
                    target_schema, chain
                    USING ERRCODE = 'PX002';
            END IF;
        END LOOP;
    END LOOP;

    FOR relation IN
        SELECT c.oid, n.nspname AS schema_name, c.relname,
               EXISTS (
                   SELECT 1 FROM pg_attribute AS a
                    WHERE a.attrelid = c.oid AND a.attname = 'owner_id'
                      AND NOT a.attisdropped AND a.attnum > 0
               ) AS has_owner_id
          FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
         WHERE n.nspname = target_schema AND c.relkind IN ('r', 'p')
         ORDER BY c.relname
    LOOP
        IF relation.relname <> ALL(classified) AND relation.relname <> ALL(follows) THEN
            RAISE EXCEPTION 'owner RLS classification missing for %.%', relation.schema_name, relation.relname
                USING ERRCODE = 'PX002';
        END IF;
        IF relation.has_owner_id AND relation.relname <> ALL(COALESCE(owner_id_tables, '{}')
                || COALESCE(memory_owner_tables, '{}'))
           AND NOT (relation.relname = ANY(follows) AND relation.relname <> ALL(classified)) THEN
            RAISE EXCEPTION 'install_owner_rls: %.% has an owner_id column but is not in owner_id_tables',
                relation.schema_name, relation.relname
                USING ERRCODE = 'PX002';
        END IF;

        class := CASE
            WHEN relation.relname = ANY(COALESCE(owner_id_tables, '{}')) THEN 'owner_id'
            WHEN relation.relname = ANY(COALESCE(memory_owner_tables, '{}')) THEN 'memory_owner'
            WHEN relation.relname = ANY(COALESCE(ownerless_tables, '{}')) THEN 'ownerless'
            WHEN relation.relname = ANY(COALESCE(fk_parent_tables, '{}')) THEN 'fk_parent'
        END;
        IF class = 'owner_id' AND NOT relation.has_owner_id THEN
            RAISE EXCEPTION 'install_owner_rls: %.% is in owner_id_tables but has no owner_id column',
                relation.schema_name, relation.relname
                USING ERRCODE = 'PX002';
        END IF;

        IF relation.relname = ANY(follows) THEN
            IF class IS NOT NULL THEN
                RAISE NOTICE 'install_owner_rls: %.% is a Follows table; the host installs Follows owner RLS, so its class % is superseded',
                    relation.schema_name, relation.relname, class;
            END IF;
            PERFORM proxiima_core.owner_rls_apply_follows(
                'install_owner_rls', relation.schema_name, relation.relname);
            installed := installed + 1;
            CONTINUE;
        END IF;
        PERFORM proxiima_core.owner_rls_install_class(
            'install_owner_rls', 'in ' || class::text || '_tables',
            relation.schema_name, relation.relname, class, 'owner_id');
        installed := installed + 1;
    END LOOP;

    IF installed = 0 THEN
        RAISE EXCEPTION 'install_owner_rls: schema % has no tables', target_schema
            USING ERRCODE = 'PX002';
    END IF;

    PERFORM proxiima_core.assert_owner_rls_census(target_schema);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.install_owner_rls(target_schema text, owner_id_tables text[], fk_parent_tables text[], ownerless_tables text[], memory_owner_tables text[]) FROM PUBLIC;
COMMENT ON FUNCTION proxiima_core.install_owner_rls(target_schema text, owner_id_tables text[], fk_parent_tables text[], ownerless_tables text[], memory_owner_tables text[]) IS 'Owner-RLS policies for one spiice schema from its table classification; refuses an unclassified table. A table in proxiima_core.owner_follows gets the host follows rule whatever class it is listed in, and may be left out (docs/build-a-spiice.md §2, docs/host-integration.md §Boot a composed host).';

CREATE OR REPLACE FUNCTION proxiima_core.install_owner_rls_table(target_schema text, target_table text, class proxiima_core.owner_rls_class, owner_column text DEFAULT 'owner_id'::text)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    rel_oid oid;
    has_owner_id boolean;
    column_type oid;
    hop jsonb;
    next_table text;
    visited text[];
    follows boolean;
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    IF target_schema IS NULL OR target_schema IN ('proxiima_core', 'public', 'information_schema')
       OR target_schema LIKE 'pg\_%' THEN
        RAISE EXCEPTION 'install_owner_rls_table: % is not a spiice schema', COALESCE(target_schema, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    IF to_regnamespace(quote_ident(target_schema)) IS NULL THEN
        RAISE EXCEPTION 'install_owner_rls_table: schema % does not exist', target_schema
            USING ERRCODE = 'PX002';
    END IF;
    SELECT c.oid INTO rel_oid
      FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
     WHERE n.nspname = target_schema AND c.relname = target_table AND c.relkind IN ('r', 'p');
    IF rel_oid IS NULL THEN
        RAISE EXCEPTION 'install_owner_rls_table: %.% is not an existing base table',
            target_schema, COALESCE(target_table, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    IF class IS NULL THEN
        RAISE EXCEPTION 'install_owner_rls_table: %.% has no class', target_schema, target_table
            USING ERRCODE = 'PX002';
    END IF;
    IF owner_column IS NULL THEN
        RAISE EXCEPTION 'install_owner_rls_table: %.% has a NULL owner_column', target_schema, target_table
            USING ERRCODE = 'PX002';
    END IF;
    IF class <> 'owner_id' AND owner_column <> 'owner_id' THEN
        RAISE EXCEPTION 'install_owner_rls_table: %.% is class %, whose policies read no owner column; owner_column belongs to class owner_id',
            target_schema, target_table, class
            USING ERRCODE = 'PX002';
    END IF;
    has_owner_id := EXISTS (
        SELECT 1 FROM pg_attribute AS a
         WHERE a.attrelid = rel_oid AND a.attname = 'owner_id'
           AND NOT a.attisdropped AND a.attnum > 0
    );
    IF has_owner_id AND class IN ('fk_parent', 'ownerless') THEN
        RAISE EXCEPTION 'install_owner_rls_table: %.% has an owner_id column but is class %; a table with owner_id is class owner_id or memory_owner',
            target_schema, target_table, class
            USING ERRCODE = 'PX002';
    END IF;
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    SELECT EXISTS (
        SELECT 1 FROM proxiima_core.owner_follows AS f
         WHERE f.table_name = target_schema || '.' || target_table
    ) INTO follows;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    IF follows THEN
        RAISE NOTICE 'install_owner_rls_table: %.% is a Follows table; the host installs Follows owner RLS, so its class % is superseded',
            target_schema, target_table, class;
        PERFORM proxiima_core.owner_rls_apply_follows('install_owner_rls_table', target_schema, target_table);
        PERFORM proxiima_core.owner_rls_census_table(target_schema, target_table);
        RETURN;
    END IF;

    CASE class
        WHEN 'owner_id' THEN
            SELECT a.atttypid INTO column_type
              FROM pg_attribute AS a
             WHERE a.attrelid = rel_oid AND a.attname = owner_column
               AND NOT a.attisdropped AND a.attnum > 0;
            IF NOT FOUND THEN
                RAISE EXCEPTION 'install_owner_rls_table: %.% is class owner_id but has no % column',
                    target_schema, target_table, owner_column
                    USING ERRCODE = 'PX002';
            END IF;
            IF column_type <> 'uuid'::regtype THEN
                RAISE EXCEPTION 'install_owner_rls_table: %.%.% is %, not uuid; an owner column holds a proxiima_core.owners id, so store OwnerRef::stable_key_uuid() in a uuid column and keep the personal:<uuid> / group:<uuid> string at the edge',
                    target_schema, target_table, owner_column, format_type(column_type, NULL)
                    USING ERRCODE = 'PX002';
            END IF;
        WHEN 'fk_parent' THEN
            -- The chain of parents must not return to this table: the
            -- policies would recurse on every read. Only the parents are
            -- known, so follow them through every in-schema table without an
            -- owner_id column; proxiima_core, a table with an owner column and
            -- a parent without a resolvable FK end the chain.
            hop := proxiima_core.owner_rls_parent_fk('install_owner_rls_table', target_schema, target_table);
            visited := ARRAY[target_table];
            WHILE hop ->> 'parent_schema' = target_schema LOOP
                next_table := hop ->> 'parent_table';
                IF next_table = ANY(visited) THEN
                    RAISE EXCEPTION 'install_owner_rls_table: %.% reaches itself through its parent FKs; its policies would recurse',
                        target_schema, target_table
                        USING ERRCODE = 'PX002';
                END IF;
                visited := visited || next_table;
                EXIT WHEN EXISTS (
                    SELECT 1 FROM pg_attribute AS a
                     WHERE a.attrelid = format('%I.%I', target_schema, next_table)::regclass
                       AND a.attname = 'owner_id' AND NOT a.attisdropped AND a.attnum > 0
                );
                hop := proxiima_core.owner_rls_find_parent_fk(target_schema, next_table);
                EXIT WHEN hop IS NULL OR (NOT (hop ->> 'on_key')::boolean AND (hop ->> 'candidates')::integer > 1);
            END LOOP;
        WHEN 'ownerless' THEN
            NULL;
        WHEN 'memory_owner' THEN
            NULL;
    END CASE;

    PERFORM proxiima_core.owner_rls_install_class(
        'install_owner_rls_table', format('class %s', class),
        target_schema, target_table, class, owner_column);
    PERFORM proxiima_core.owner_rls_census_table(target_schema, target_table);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.install_owner_rls_table(target_schema text, target_table text, class proxiima_core.owner_rls_class, owner_column text) FROM PUBLIC;
COMMENT ON FUNCTION proxiima_core.install_owner_rls_table(target_schema text, target_table text, class proxiima_core.owner_rls_class, owner_column text) IS 'Owner-RLS policies for one table of a spiice or host schema; the per-table form of install_owner_rls. A table in proxiima_core.owner_follows gets the host follows rule instead of class owner_id or memory_owner (docs/build-a-spiice.md §2, docs/host-integration.md §Boot a composed host).';

-- One call installs a memory sidecar: its foreign key to proxiima_core.memory,
-- its surface row, its integrity triggers (the shapes of
-- crates/storage-pg/src/integrity.rs) and its owner-RLS policies, so a spiice
-- migration names no core table. registrant is the spiice id. Re-running it
-- with the same arguments changes nothing; the owner mode is read from the
-- table, never passed.
-- `Proxiima.Payloads.installMemorySidecar`.
CREATE OR REPLACE FUNCTION proxiima_core.install_sidecar(target_schema text, target_table text, registrant text, class proxiima_core.owner_rls_class DEFAULT NULL::proxiima_core.owner_rls_class, memory_key text DEFAULT 't'::text)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    rel_oid oid;
    key_attnum smallint;
    cascading name;
    derived text;
    stored_spiice text;
    has_owner_id boolean;
    follows boolean;
    pinned boolean;
    surface text;
BEGIN
    IF current_setting('app.proxiima_scope', true) IS DISTINCT FROM 'platform' THEN
        RAISE EXCEPTION 'install_sidecar: runs in platform scope only'
            USING ERRCODE = 'PX002';
    END IF;
    IF registrant IS NULL OR registrant = '' THEN
        RAISE EXCEPTION 'install_sidecar: %.% needs the id of the spiice that registers it',
            COALESCE(target_schema, 'NULL'), COALESCE(target_table, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    -- quote_ident leaves only a plain lower-case name that is no reserved
    -- word unchanged: the trigger generators spell these names unquoted.
    IF target_schema IS NULL OR quote_ident(target_schema) <> target_schema OR octet_length(target_schema) > 63 THEN
        RAISE EXCEPTION 'install_sidecar: schema % is not a plain lower-case identifier of at most 63 bytes', COALESCE(target_schema, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    IF target_table IS NULL OR quote_ident(target_table) <> target_table OR octet_length(target_table) > 63 THEN
        RAISE EXCEPTION 'install_sidecar: table %.% is not a plain lower-case identifier of at most 63 bytes', target_schema, COALESCE(target_table, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    IF memory_key IS NULL OR quote_ident(memory_key) <> memory_key OR octet_length(memory_key) > 63 THEN
        RAISE EXCEPTION 'install_sidecar: %.% memory key % is not a plain lower-case identifier of at most 63 bytes',
            target_schema, target_table, COALESCE(memory_key, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    FOREACH derived IN ARRAY ARRAY[
        target_table || '_' || memory_key || '_fkey',
        target_table || '_declared_by_memory',
        target_table || '_declared_by_memory_on_update',
        target_table || '_declared_by_memory_on_delete',
        'memory_declares_' || target_schema || '_' || target_table
    ] LOOP
        IF octet_length(derived) > 63 THEN
            RAISE EXCEPTION 'install_sidecar: %.% would need the name %, longer than 63 bytes; shorten the table, schema or key name',
                target_schema, target_table, derived
                USING ERRCODE = 'PX002';
        END IF;
    END LOOP;

    -- A write locks the memory before its sidecar; so does this.
    LOCK TABLE proxiima_core.memory IN ACCESS EXCLUSIVE MODE;
    SELECT c.oid INTO rel_oid
      FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
     WHERE n.nspname = target_schema AND c.relname = target_table AND c.relkind IN ('r', 'p');
    IF rel_oid IS NULL THEN
        RAISE EXCEPTION 'install_sidecar: %.% is not an existing base table', target_schema, target_table
            USING ERRCODE = 'PX002';
    END IF;
    SELECT a.attnum INTO key_attnum
      FROM pg_attribute AS a
     WHERE a.attrelid = rel_oid AND a.attname = memory_key AND NOT a.attisdropped AND a.attnum > 0;
    IF key_attnum IS NULL THEN
        RAISE EXCEPTION 'install_sidecar: %.% has no column %', target_schema, target_table, memory_key
            USING ERRCODE = 'PX002';
    END IF;
    -- A sidecar row goes with its own memory and with nothing else, whichever
    -- installer ran first: install_reference refuses a cascade on a
    -- registered sidecar, this one a cascade the table already has.
    SELECT k.conname INTO cascading
      FROM pg_constraint AS k
     WHERE k.conrelid = rel_oid AND k.contype = 'f'
       AND k.confrelid = 'proxiima_core.memory'::regclass
       AND k.confdeltype = 'c'
       AND k.conkey <> ARRAY[key_attnum]
     ORDER BY k.conname
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'install_sidecar: %.% goes with another memory through %, but a memory sidecar''s rows go with their own memory only; drop that constraint in this migration and reference the other memory with install_reference(..., ''no_action''), and an erase takes both series together',
            target_schema, target_table, cascading
            USING ERRCODE = 'PX002';
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint AS k
         WHERE k.conrelid = rel_oid AND k.contype = 'f'
           AND k.confrelid = 'proxiima_core.memory'::regclass
           AND k.conkey = ARRAY[key_attnum]
           AND k.confkey = ARRAY[(SELECT a.attnum FROM pg_attribute AS a
                                   WHERE a.attrelid = 'proxiima_core.memory'::regclass AND a.attname = 't')]
    ) THEN
        EXECUTE format('ALTER TABLE %I.%I ADD CONSTRAINT %I FOREIGN KEY (%I) REFERENCES proxiima_core.memory (t)',
            target_schema, target_table, target_table || '_' || memory_key || '_fkey', memory_key);
    END IF;

    surface := target_schema || '.' || target_table;
    INSERT INTO proxiima_core.spiice_surface (table_name, spiice_id)
    VALUES (surface, registrant)
    ON CONFLICT (table_name) DO NOTHING;
    SELECT s.spiice_id INTO stored_spiice FROM proxiima_core.spiice_surface AS s WHERE s.table_name = surface;
    IF stored_spiice <> registrant THEN
        RAISE EXCEPTION 'install_sidecar: %.% is already registered to spiice %, not %',
            target_schema, target_table, stored_spiice, registrant
            USING ERRCODE = 'PX002';
    END IF;

    has_owner_id := EXISTS (
        SELECT 1 FROM pg_attribute AS a
         WHERE a.attrelid = rel_oid AND a.attname = 'owner_id' AND NOT a.attisdropped AND a.attnum > 0
    );
    follows := EXISTS (SELECT 1 FROM proxiima_core.owner_follows AS f WHERE f.table_name = surface);
    pinned := has_owner_id AND NOT follows;

    EXECUTE format('CREATE OR REPLACE TRIGGER %I BEFORE INSERT ON %I.%I FOR EACH ROW EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar(%L)',
        target_table || '_declared_by_memory', target_schema, target_table, memory_key);
    EXECUTE format('CREATE OR REPLACE TRIGGER %I BEFORE UPDATE OF %I ON %I.%I FOR EACH ROW EXECUTE FUNCTION proxiima_core.assert_memory_declares_sidecar(%L)',
        target_table || '_declared_by_memory_on_update', memory_key, target_schema, target_table, memory_key);
    -- An owner-pinned sidecar gets no delete guard and no presence trigger
    -- (crates/storage-pg/src/sidecars/frozen.rs, presence_trigger_artifacts).
    EXECUTE format('DROP TRIGGER IF EXISTS %I ON %I.%I',
        target_table || '_declared_by_memory_on_delete', target_schema, target_table);
    EXECUTE format('DROP TRIGGER IF EXISTS %I ON proxiima_core.memory',
        'memory_declares_' || target_schema || '_' || target_table);
    IF NOT pinned THEN
        EXECUTE format('CREATE CONSTRAINT TRIGGER %I AFTER DELETE ON %I.%I DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION proxiima_core.assert_row_not_still_declared(%L, %L)',
            target_table || '_declared_by_memory_on_delete', target_schema, target_table, surface, memory_key);
        EXECUTE format('CREATE CONSTRAINT TRIGGER %I AFTER INSERT OR UPDATE OF sidecar_tables ON proxiima_core.memory DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (%L = ANY (NEW.sidecar_tables)) EXECUTE FUNCTION proxiima_core.assert_declared_sidecar_present(%L, %L)',
            'memory_declares_' || target_schema || '_' || target_table, surface, surface, memory_key);
    END IF;

    PERFORM proxiima_core.install_owner_rls_table(target_schema, target_table,
        COALESCE(class, CASE WHEN has_owner_id THEN 'owner_id' ELSE 'fk_parent' END::proxiima_core.owner_rls_class));
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.install_sidecar(target_schema text, target_table text, registrant text, class proxiima_core.owner_rls_class, memory_key text) FROM PUBLIC;
COMMENT ON FUNCTION proxiima_core.install_sidecar(target_schema text, target_table text, registrant text, class proxiima_core.owner_rls_class, memory_key text) IS 'Installs one memory sidecar in a spiice migration: the foreign key to proxiima_core.memory (kept when the table already has one), refusing a table that cascades from a memory on any other column, the spiice_surface row, the declaration and key-repoint triggers, the delete guard and presence trigger unless the table has its own owner_id and is not a Follows table, and its owner-RLS policies through install_owner_rls_table. Idempotent; platform scope only. class defaults to owner_id for a table with an owner_id column, else fk_parent.';

-- One call gives a column of a spiice or host table its foreign key to a core
-- row (a memory, an owner or a lexical language), so a migration names no
-- core table. referenced and on_delete are closed
-- vocabularies. The constraint is the record: erase reads the foreign keys to
-- a memory from the catalog, and the table's DROP takes the constraint along.
-- `Proxiima.Payloads.installReference`.
CREATE OR REPLACE FUNCTION proxiima_core.install_reference(target_schema text, target_table text, reference_column text, referenced text, on_delete text)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    rel_oid oid;
    column_attnum smallint;
    column_type oid;
    referenced_table regclass;
    referenced_key text;
    referenced_type regtype;
    constraint_name text;
    existing record;
    recorded record;
BEGIN
    IF current_setting('app.proxiima_scope', true) IS DISTINCT FROM 'platform' THEN
        RAISE EXCEPTION 'install_reference: runs in platform scope only'
            USING ERRCODE = 'PX002';
    END IF;
    IF target_schema IS NULL OR target_schema IN ('proxiima_core', 'public', 'information_schema')
       OR target_schema LIKE 'pg\_%' THEN
        RAISE EXCEPTION 'install_reference: % is not a spiice schema', COALESCE(target_schema, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    CASE referenced
        WHEN 'memory' THEN
            referenced_table := 'proxiima_core.memory';
            referenced_key := 't';
            referenced_type := 'uuid';
        WHEN 'owner' THEN
            referenced_table := 'proxiima_core.owners';
            referenced_key := 'owner_id';
            referenced_type := 'uuid';
        WHEN 'lexical_language' THEN
            referenced_table := 'proxiima_core.lexical_languages';
            referenced_key := 'config';
            referenced_type := 'regconfig';
        ELSE
            RAISE EXCEPTION 'install_reference: %.% references %, which is not memory, owner or lexical_language',
                target_schema, COALESCE(target_table, 'NULL'), COALESCE(referenced, 'NULL')
                USING ERRCODE = 'PX002';
    END CASE;
    IF on_delete IS NULL OR on_delete NOT IN ('no_action', 'cascade') THEN
        RAISE EXCEPTION 'install_reference: %.% has the delete action %, which is neither no_action nor cascade',
            target_schema, COALESCE(target_table, 'NULL'), COALESCE(on_delete, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    IF referenced = 'owner' AND on_delete = 'cascade' THEN
        RAISE EXCEPTION 'install_reference: %.% cannot cascade from its owner; no erase deletes the owner''s registration, so the table''s declared erase rule removes its rows',
            target_schema, COALESCE(target_table, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    IF referenced = 'lexical_language' AND on_delete = 'cascade' THEN
        RAISE EXCEPTION 'install_reference: %.% cannot cascade from its lexical language; lexical_language_forget refuses a language while a row holds it, so a cascade would never run',
            target_schema, COALESCE(target_table, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;

    SELECT c.oid INTO rel_oid
      FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
     WHERE n.nspname = target_schema AND c.relname = target_table AND c.relkind IN ('r', 'p');
    IF rel_oid IS NULL THEN
        RAISE EXCEPTION 'install_reference: %.% is not an existing base table',
            target_schema, COALESCE(target_table, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    SELECT a.attnum, a.atttypid INTO column_attnum, column_type
      FROM pg_attribute AS a
     WHERE a.attrelid = rel_oid AND a.attname = reference_column AND NOT a.attisdropped AND a.attnum > 0;
    IF column_attnum IS NULL THEN
        RAISE EXCEPTION 'install_reference: %.% has no column %',
            target_schema, target_table, COALESCE(reference_column, 'NULL')
            USING ERRCODE = 'PX002';
    END IF;
    IF column_type <> referenced_type THEN
        RAISE EXCEPTION 'install_reference: %.%.% is %, not %; a memory and an owner are named by their uuid, a lexical language by its regconfig',
            target_schema, target_table, reference_column, format_type(column_type, NULL), referenced_type
            USING ERRCODE = 'PX002';
    END IF;
    -- A registered sidecar row goes with its own memory and with nothing else:
    -- the stamp of that memory would otherwise name a row a cascade deleted.
    IF on_delete = 'cascade' AND EXISTS (
        SELECT 1 FROM proxiima_core.spiice_surface AS s
         WHERE s.table_name = target_schema || '.' || target_table
    ) THEN
        RAISE EXCEPTION 'install_reference: %.% is a memory sidecar, whose rows go with their own memory only; reference the other memory with no_action, and an erase takes both series together',
            target_schema, target_table
            USING ERRCODE = 'PX002';
    END IF;
    constraint_name := target_table || '_' || reference_column || '_fkey';
    IF octet_length(constraint_name) > 63 THEN
        RAISE EXCEPTION 'install_reference: %.% would need the name %, longer than 63 bytes; shorten the table or column name',
            target_schema, target_table, constraint_name
            USING ERRCODE = 'PX002';
    END IF;

    -- A write locks the core row before the row that names it; so does this.
    EXECUTE format('LOCK TABLE %s IN SHARE ROW EXCLUSIVE MODE', referenced_table);
    SELECT k.conname,
           CASE k.confdeltype WHEN 'a' THEN 'no_action' WHEN 'c' THEN 'cascade'
                              ELSE pg_get_constraintdef(k.oid) END AS delete_action
      INTO existing
      FROM pg_constraint AS k
     WHERE k.conrelid = rel_oid AND k.contype = 'f'
       AND k.confrelid = referenced_table
       AND k.conkey = ARRAY[column_attnum]
       AND k.confkey = ARRAY[(SELECT a.attnum FROM pg_attribute AS a
                               WHERE a.attrelid = referenced_table AND a.attname = referenced_key)]
     -- A key with another delete action first: one that matches hides none.
     ORDER BY (k.confdeltype = CASE on_delete WHEN 'cascade' THEN 'c' ELSE 'a' END), k.conname
     LIMIT 1;
    IF NOT FOUND THEN
        EXECUTE format('ALTER TABLE %I.%I ADD CONSTRAINT %I FOREIGN KEY (%I) REFERENCES %s (%I)%s',
            target_schema, target_table, constraint_name, reference_column, referenced_table, referenced_key,
            CASE on_delete WHEN 'cascade' THEN ' ON DELETE CASCADE' ELSE '' END);
    ELSIF existing.delete_action <> on_delete THEN
        RAISE EXCEPTION 'install_reference: %.%.% already references its % through %, whose delete action is %, not %; drop that constraint in this migration before the call',
            target_schema, target_table, reference_column, referenced, existing.conname, existing.delete_action, on_delete
            USING ERRCODE = 'PX002';
    END IF;

    -- The owner policies of a table read its foreign keys into core. A
    -- reference that leaves the recorded class without one parent is refused
    -- here, in the migration that adds it, instead of by every later run.
    SELECT r.class, r.owner_column INTO recorded
      FROM proxiima_core.owner_rls_table AS r
     WHERE r.schema_name = target_schema AND r.table_name = target_table;
    IF FOUND THEN
        PERFORM proxiima_core.install_owner_rls_table(
            target_schema, target_table, recorded.class, recorded.owner_column);
    END IF;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.install_reference(target_schema text, target_table text, reference_column text, referenced text, on_delete text) FROM PUBLIC;
COMMENT ON FUNCTION proxiima_core.install_reference(target_schema text, target_table text, reference_column text, referenced text, on_delete text) IS 'Installs the foreign key of one column of a spiice or host table to a core row, in a migration: referenced is memory (a uuid column, to proxiima_core.memory.t), owner (a uuid column, to proxiima_core.owners.owner_id) or lexical_language (a regconfig column, to proxiima_core.lexical_languages.config), on_delete is no_action or cascade. An owner reference, a lexical-language reference and a reference of a registered memory sidecar take no_action only. The constraint is named <table>_<column>_fkey; foreign keys the column already has are kept when each has the same delete action, and refused otherwise. Idempotent; platform scope only (docs/host-integration.md §Core references).';

-- Restore SELECT-only access to core views after blanket table grants.
CREATE OR REPLACE FUNCTION proxiima_core.restrict_view_grants()
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    found record;
BEGIN
    FOR found IN
        SELECT DISTINCT c.oid::regclass AS view_name, g.grantee
          FROM pg_class AS c
          JOIN pg_namespace AS n ON n.oid = c.relnamespace
          CROSS JOIN LATERAL (
              SELECT a.grantee, a.privilege_type
                FROM aclexplode(c.relacl) AS a
              UNION ALL
              SELECT a.grantee, a.privilege_type
                FROM pg_attribute AS col
                CROSS JOIN LATERAL aclexplode(col.attacl) AS a
               WHERE col.attrelid = c.oid
                 AND col.attnum > 0
                 AND NOT col.attisdropped
                 AND col.attacl IS NOT NULL
          ) AS g
         WHERE n.nspname = 'proxiima_core'
           AND c.relkind = 'v'
           AND g.grantee <> c.relowner
           AND g.privilege_type <> 'SELECT'
    LOOP
        IF found.grantee = 0 THEN
            EXECUTE format('REVOKE INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER, MAINTAIN ON %s FROM PUBLIC CASCADE',
                           found.view_name);
        ELSE
            EXECUTE format('REVOKE INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER, MAINTAIN ON %s FROM %I CASCADE',
                           found.view_name, (SELECT r.rolname FROM pg_roles AS r WHERE r.oid = found.grantee));
        END IF;
    END LOOP;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.restrict_view_grants() FROM PUBLIC;
COMMENT ON FUNCTION proxiima_core.restrict_view_grants() IS 'Revokes every privilege but SELECT on every view of proxiima_core from every role other than the view owner, PUBLIC included; column grants and grants a grantee passed on go too. Run by the platform role after any blanket grant on the schema''s tables; the runtime boot guard refuses a core view the runtime role may write (docs/host-integration.md §SQL contract).';

-- Host only: record the Follows tables of the schemas this binary composes
-- and install their owner RLS. The host calls it from its Rust registry
-- (pg_sidecar!(owner: follows)) in the migration lane: once before the
-- spiice sources, when a table may not exist yet and is only marked, and once
-- after them. Marks of other schemas are left alone, so binaries composing
-- different bundles over one database do not undo each other.
-- Follows RLS requires a recorded marker, a live Memory and an index leading with owner_id.
CREATE OR REPLACE FUNCTION proxiima_core.sync_owner_follows(schemas text[], tables text[])
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    listed text;
    rel_schema text;
    rel_name text;
    rel_oid oid;
    owner_attnum smallint;
    index_name text;
BEGIN
    IF current_setting('app.proxiima_scope', true) IS DISTINCT FROM 'platform' THEN
        RAISE EXCEPTION 'sync_owner_follows: runs in platform scope only'
            USING ERRCODE = 'PX001', CONSTRAINT = 'platform_scope_required';
    END IF;
    IF schemas IS NULL OR tables IS NULL THEN
        RAISE EXCEPTION 'sync_owner_follows: schemas and tables must not be NULL'
            USING ERRCODE = 'PX002';
    END IF;
    FOREACH rel_schema IN ARRAY schemas LOOP
        IF rel_schema IS NULL OR rel_schema IN ('proxiima_core', 'public', 'information_schema')
           OR rel_schema LIKE 'pg\_%' THEN
            RAISE EXCEPTION 'sync_owner_follows: % is not a spiice schema', COALESCE(rel_schema, 'NULL')
                USING ERRCODE = 'PX002';
        END IF;
    END LOOP;
    FOREACH listed IN ARRAY tables LOOP
        IF listed IS NULL OR listed <> lower(listed) OR listed !~ '^[^.]+\.[^.]+$' THEN
            RAISE EXCEPTION 'sync_owner_follows: % is not a lowercase schema.table name', COALESCE(listed, 'NULL')
                USING ERRCODE = 'PX002';
        END IF;
        IF split_part(listed, '.', 1) <> ALL(schemas) THEN
            RAISE EXCEPTION 'sync_owner_follows: % is outside the composed schemas %', listed, schemas
                USING ERRCODE = 'PX002';
        END IF;
    END LOOP;

    DELETE FROM proxiima_core.owner_follows AS f
     WHERE split_part(f.table_name, '.', 1) = ANY(schemas)
       AND f.table_name <> ALL(tables);
    INSERT INTO proxiima_core.owner_follows (table_name)
    SELECT DISTINCT unnest(tables)
    ON CONFLICT DO NOTHING;
    -- A Follows table has one governor: its mark.
    DELETE FROM proxiima_core.owner_rls_table AS r
     WHERE r.schema_name || '.' || r.table_name = ANY(tables);

    FOR listed IN SELECT DISTINCT unnest(tables) ORDER BY 1 LOOP
        rel_schema := split_part(listed, '.', 1);
        rel_name := split_part(listed, '.', 2);
        SELECT c.oid INTO rel_oid
          FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
         WHERE n.nspname = rel_schema AND c.relname = rel_name AND c.relkind IN ('r', 'p');
        -- Not created yet: the spiice lane creates it, its installer run
        -- applies the follows rule, and the post-lane sync adds the index.
        CONTINUE WHEN rel_oid IS NULL;

        PERFORM proxiima_core.owner_rls_apply_follows('sync_owner_follows', rel_schema, rel_name);

        SELECT a.attnum INTO owner_attnum
          FROM pg_attribute AS a
         WHERE a.attrelid = rel_oid AND a.attname = 'owner_id' AND NOT a.attisdropped AND a.attnum > 0;
        IF NOT EXISTS (
            SELECT 1 FROM pg_index AS i
              JOIN pg_class AS ic ON ic.oid = i.indexrelid
              JOIN pg_am AS am ON am.oid = ic.relam
             WHERE i.indrelid = rel_oid AND i.indisvalid AND am.amname = 'btree'
               AND i.indkey[0] = owner_attnum
        ) THEN
            index_name := left(rel_name, 40) || '_owner_follows_idx';
            IF EXISTS (
                SELECT 1 FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
                 WHERE n.nspname = rel_schema AND c.relname = index_name
            ) THEN
                RAISE EXCEPTION 'sync_owner_follows: %.% exists but is no valid btree index leading with %.owner_id',
                    rel_schema, index_name, listed
                    USING ERRCODE = 'PX002';
            END IF;
            EXECUTE format('CREATE INDEX %I ON %I.%I (owner_id)', index_name, rel_schema, rel_name);
        END IF;

        PERFORM proxiima_core.owner_rls_census_table(rel_schema, rel_name);
    END LOOP;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.sync_owner_follows(schemas text[], tables text[]) FROM PUBLIC;
COMMENT ON FUNCTION proxiima_core.sync_owner_follows(schemas text[], tables text[]) IS 'Host only: replaces the owner_follows marks of the composed schemas with the registry Follows tables, and gives each existing one the follows owner RLS (owner_id AND EXISTS over its memory) and a btree index leading with owner_id.';

-- Remove records for dropped tables; sync_owner_follows regenerates Follows policies.
-- Refresh recorded forced owner RLS after the definitions pass.
CREATE OR REPLACE FUNCTION proxiima_core.reinstall_owner_rls()
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    recorded record;
BEGIN
    IF current_setting('app.proxiima_scope', true) IS DISTINCT FROM 'platform' THEN
        RAISE EXCEPTION 'reinstall_owner_rls: runs in platform scope only'
            USING ERRCODE = 'PX001', CONSTRAINT = 'platform_scope_required';
    END IF;
    DELETE FROM proxiima_core.owner_rls_table AS r
     WHERE to_regclass(format('%I.%I', r.schema_name, r.table_name)) IS NULL;
    DELETE FROM proxiima_core.owner_rls_installed AS i
     WHERE to_regclass(format('%I.%I', i.schema_name, i.table_name)) IS NULL;
    FOR recorded IN
        SELECT r.schema_name, r.table_name, r.class, r.owner_column
          FROM proxiima_core.owner_rls_table AS r
         WHERE NOT EXISTS (SELECT 1 FROM proxiima_core.owner_follows AS f
                            WHERE f.table_name = r.schema_name || '.' || r.table_name)
         ORDER BY r.schema_name, r.table_name
    LOOP
        PERFORM proxiima_core.install_owner_rls_table(
            recorded.schema_name, recorded.table_name, recorded.class, recorded.owner_column);
    END LOOP;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.reinstall_owner_rls() FROM PUBLIC;
COMMENT ON FUNCTION proxiima_core.reinstall_owner_rls() IS 'Host only: re-applies the recorded class of every table in proxiima_core.owner_rls_table through install_owner_rls_table and drops the records of tables that no longer exist. Run at the end of every migration run.';

-- Lexical functions

-- `Proxiima.Search.retireConfiguration`.
CREATE OR REPLACE FUNCTION proxiima_core.lexical_language_forget(config_to_forget regconfig)
 RETURNS void
 LANGUAGE plpgsql
AS $function$
DECLARE
    holder_table text;
BEGIN
    IF config_to_forget IS NULL THEN
        RAISE EXCEPTION 'lexical configuration must not be null'
            USING ERRCODE = 'PX002';
    END IF;
    IF config_to_forget = proxiima_core.lexical_config() THEN
        RAISE EXCEPTION 'cannot forget %: it is the default lexical configuration',
            config_to_forget
            USING ERRCODE = 'PX002';
    END IF;

    BEGIN
        DELETE FROM proxiima_core.lexical_languages
         WHERE config = config_to_forget;
        -- Zero rows deleted = not registered: nothing to forget.
    EXCEPTION
        WHEN foreign_key_violation THEN
            GET STACKED DIAGNOSTICS holder_table = TABLE_NAME;
            RAISE EXCEPTION 'cannot forget %: rows in % still reference it',
                config_to_forget, holder_table
                USING ERRCODE = 'PX002';
    END;
END
$function$;
COMMENT ON FUNCTION proxiima_core.lexical_language_forget(config_to_forget regconfig) IS 'Remove a configuration from the active-language set, refusing while any row still holds it in an FK-stamped lexical_language column. The FK checks serialize this against in-flight writes. Run this BEFORE dropping a custom text search configuration: PostgreSQL allows the drop with rows still referencing it, and those rows are then un-updatable (cache lookup failed on the dangling OID).';

CREATE OR REPLACE FUNCTION proxiima_core.lexical_query_text(config regconfig, query_text text)
 RETURNS text
 LANGUAGE sql
 STABLE PARALLEL SAFE
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
    WITH query_source AS MATERIALIZED (
        SELECT segment[1] AS token, ordinal
          FROM regexp_matches(query_text, '([[:alnum:]]+|[^[:alnum:]]+)', 'g')
               WITH ORDINALITY AS parts(segment, ordinal)
    ), query_tokens AS MATERIALIZED (
        SELECT token, ordinal,
               sum(length(token) - length(replace(token, '"', '')))
                   OVER (ORDER BY ordinal) % 2 = 1 AS in_phrase,
               sum(length(token)) OVER (ORDER BY ordinal) AS end_position
          FROM query_source
    ), query_words AS MATERIALIZED (
        SELECT DISTINCT token
          FROM query_tokens
         WHERE token ~ '[[:alpha:]]'
    ), query_languages AS MATERIALIZED (
        SELECT l.config FROM proxiima_core.lexical_languages l
        UNION ALL
        SELECT config WHERE NOT EXISTS (SELECT 1 FROM proxiima_core.lexical_languages)
    ), query_stopwords AS MATERIALIZED (
        SELECT l.config, w.token
          FROM query_languages l
          CROSS JOIN query_words w
         WHERE EXISTS (
             SELECT 1 FROM pg_catalog.ts_debug(l.config, w.token) d
              WHERE d.token = w.token AND d.lexemes = ARRAY[]::text[]
         )
    ), query_stopword_counts AS (
        SELECT s.config, count(*) AS stopword_count
          FROM query_stopwords s
          JOIN query_tokens t USING (token)
         GROUP BY s.config
    ), query_dominant_languages AS (
        SELECT config FROM query_stopword_counts
         WHERE stopword_count = (SELECT max(stopword_count) FROM query_stopword_counts)
    ), query_removed_words AS MATERIALIZED (
        SELECT DISTINCT s.token FROM query_stopwords s
        JOIN query_dominant_languages l USING (config)
    ), query_or_probes AS MATERIALIZED (
        -- Let PostgreSQL's parser distinguish a binary OR from an ordinary word.
        -- A sentinel operand exposes parser state even for consecutive OR tokens.
        SELECT t.ordinal,
               websearch_to_tsquery('pg_catalog.simple'::regconfig,
                   left(query_text, t.end_position::integer) || ' proxiimaoperatorprobe')::text AS with_or,
               websearch_to_tsquery('pg_catalog.simple'::regconfig,
                   left(query_text, (t.end_position - length(t.token))::integer)
                       || ' proxiimaoperatorprobe')::text AS without_or
          FROM query_tokens t
         WHERE lower(t.token) = 'or' AND NOT t.in_phrase
           AND substr(query_text, (t.end_position + 1)::integer, 1) NOT IN ('-', '_')
           AND substr(query_text, (t.end_position + 2)::integer) ~ '[^[:space:]]'
    ), query_or_operators AS MATERIALIZED (
        SELECT ordinal FROM query_or_probes
         WHERE length(with_or) - length(replace(with_or, ' | ', ''))
             > length(without_or) - length(replace(without_or, ' | ', ''))
    ), query_removed_tokens AS MATERIALIZED (
        SELECT t.ordinal FROM query_tokens t
        JOIN query_removed_words w USING (token)
         WHERE NOT EXISTS (SELECT 1 FROM query_or_operators o WHERE o.ordinal = t.ordinal)
    ), query_operand_counts AS (
        SELECT t.ordinal,
               count(*) FILTER (WHERE t.token ~ '[[:alnum:]]'
                   AND removed.ordinal IS NULL AND o.ordinal IS NULL)
                   OVER (ORDER BY t.ordinal) AS operands_before,
               count(*) FILTER (WHERE t.token ~ '[[:alnum:]]'
                   AND removed.ordinal IS NULL AND o.ordinal IS NULL)
                   OVER () AS operands_total
          FROM query_tokens t
          LEFT JOIN query_removed_tokens removed USING (ordinal)
          LEFT JOIN query_or_operators o USING (ordinal)
    ), query_retained_or AS (
        -- Removed operands can leave a leading OR or a run of adjacent ORs.
        SELECT min(o.ordinal) AS ordinal FROM query_or_operators o
        JOIN query_operand_counts counts USING (ordinal)
         WHERE operands_before > 0 AND operands_before < operands_total
         GROUP BY operands_before
    ), query_rendered_tokens AS MATERIALIZED (
        SELECT t.ordinal,
               CASE WHEN EXISTS (
                   SELECT 1 FROM query_removed_tokens removed WHERE removed.ordinal = t.ordinal
               ) THEN ''
               WHEN EXISTS (SELECT 1 FROM query_removed_tokens)
                AND EXISTS (SELECT 1 FROM query_or_operators o WHERE o.ordinal = t.ordinal)
                AND NOT EXISTS (SELECT 1 FROM query_retained_or o WHERE o.ordinal = t.ordinal)
               THEN ''
               -- A removed negated word must not transfer its minus to the next word.
               WHEN right(t.token, 1) = '-' AND EXISTS (
                   SELECT 1 FROM query_removed_tokens removed
                    WHERE removed.ordinal = t.ordinal + 1
               ) AND strpos(websearch_to_tsquery('pg_catalog.simple'::regconfig,
                   left(query_text, t.end_position::integer)
                       || 'proxiimaoperatorprobe')::text, '!''proxiimaoperatorprobe''') > 0
               THEN rtrim(t.token, '-')
               ELSE t.token END AS token
          FROM query_tokens t
    )
    SELECT COALESCE(string_agg(
               -- A deleted compound prefix must not turn its following dash into NOT.
               CASE WHEN left(t.token, 1) = '-' AND EXISTS (
                   SELECT 1 FROM query_removed_tokens removed
                    WHERE removed.ordinal = t.ordinal - 1
               ) AND strpos(websearch_to_tsquery('pg_catalog.simple'::regconfig,
                   (SELECT string_agg(prefix.token, '' ORDER BY prefix.ordinal)
                      FROM query_rendered_tokens prefix WHERE prefix.ordinal <= t.ordinal)
                       || 'proxiimaoperatorprobe')::text, '!''proxiimaoperatorprobe''') > 0
               THEN ltrim(t.token, '-')
               ELSE t.token END,
               '' ORDER BY t.ordinal
           ), query_text)
      FROM query_rendered_tokens t
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.lexical_scrub(txt text)
 RETURNS text
 LANGUAGE sql
 IMMUTABLE PARALLEL SAFE STRICT
AS $function$ SELECT regexp_replace(
       regexp_replace(txt, '[[:punct:]]+', ' ', 'g'),
       '\m[[:alnum:]]{255}[[:alnum:]]+\M', ' ', 'g') $function$;

CREATE OR REPLACE FUNCTION proxiima_core.lexical_tsv(txt text)
 RETURNS tsvector
 LANGUAGE sql
 STABLE PARALLEL SAFE STRICT
AS $function$ SELECT to_tsvector(proxiima_core.lexical_config(), proxiima_core.lexical_scrub(txt)) $function$;

CREATE OR REPLACE FUNCTION proxiima_core.lexical_tsv(config regconfig, txt text)
 RETURNS tsvector
 LANGUAGE sql
 IMMUTABLE PARALLEL SAFE STRICT
AS $function$ SELECT to_tsvector(config, proxiima_core.lexical_scrub(txt)) $function$;

CREATE OR REPLACE FUNCTION proxiima_core.remember_lexical_language()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    INSERT INTO proxiima_core.lexical_languages (config)
    VALUES (NEW.lexical_language)
    ON CONFLICT DO NOTHING;
    RETURN NEW;
END;
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.set_lexical_config(cfg text)
 RETURNS void
 LANGUAGE sql
AS $function$ INSERT INTO proxiima_core.lexical_languages (config)
   VALUES (cfg::regconfig)
   ON CONFLICT DO NOTHING;
   INSERT INTO proxiima_core.lexical_default (singleton, config)
   VALUES (true, cfg::regconfig)
   ON CONFLICT (singleton) DO UPDATE
   SET config = EXCLUDED.config $function$;

-- Lock functions

-- Host membership locks require the caller's READ COMMITTED transaction and hold through its completion.
CREATE OR REPLACE FUNCTION proxiima_core.lock_group_tree(p_group uuid)
 RETURNS void
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    before_root uuid;
    after_root uuid;
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION USING
            ERRCODE = 'PX001', CONSTRAINT = 'read_committed_required',
            MESSAGE = 'nested group membership writes require READ COMMITTED';
    END IF;
    LOOP
        before_root := proxiima_core.group_tree_root(p_group);
        before_root := COALESCE(before_root, p_group);
        PERFORM pg_advisory_xact_lock(
            hashtextextended('proxiima-group-tree:' || before_root::text, 0));
        after_root := proxiima_core.group_tree_root(p_group);
        after_root := COALESCE(after_root, p_group);
        EXIT WHEN before_root = after_root;
    END LOOP;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.lock_group_tree(p_group uuid) FROM PUBLIC;

-- Host membership locks require the caller's READ COMMITTED transaction and hold through its completion.
CREATE OR REPLACE FUNCTION proxiima_core.lock_group_trees(p_left uuid, p_right uuid)
 RETURNS void
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    left_root uuid;
    right_root uuid;
    checked_left uuid;
    checked_right uuid;
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION USING ERRCODE = 'PX001', CONSTRAINT = 'read_committed_required',
            MESSAGE = 'nested group membership writes require READ COMMITTED';
    END IF;
    LOOP
        left_root := proxiima_core.group_tree_root(p_left);
        right_root := proxiima_core.group_tree_root(p_right);
        left_root := COALESCE(left_root, p_left);
        right_root := COALESCE(right_root, p_right);
        IF left_root <= right_root THEN
            PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-group-tree:' || left_root::text, 0));
            IF left_root <> right_root THEN
                PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-group-tree:' || right_root::text, 0));
            END IF;
        ELSE
            PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-group-tree:' || right_root::text, 0));
            PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-group-tree:' || left_root::text, 0));
        END IF;
        checked_left := proxiima_core.group_tree_root(p_left);
        checked_right := proxiima_core.group_tree_root(p_right);
        EXIT WHEN checked_left = left_root AND checked_right = right_root;
    END LOOP;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.lock_group_trees(p_left uuid, p_right uuid) FROM PUBLIC;

-- Refuse an owner the erase removed. Every acquisition of an owner fence and
-- every registration of an owner runs this; only the erase's own acquisitions,
-- lock_owner_fence_for_erase and lock_owner_fence_shared_for_erase, do not.
-- Every scope reads the marks
-- (policies.sql). `Proxiima.ErasureExport.removedOwnerOrder`.
CREATE OR REPLACE FUNCTION proxiima_core.refuse_removed_owners(owners uuid[])
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    removed uuid;
BEGIN
    SELECT r.owner_id INTO removed
      FROM proxiima_core.removed_owners r
     WHERE r.owner_id = ANY (COALESCE(owners, '{}'::uuid[]))
     ORDER BY r.owner_id
     LIMIT 1;
    IF removed IS NOT NULL THEN
        RAISE EXCEPTION 'owner % is removed', removed
            USING ERRCODE = 'PX001', CONSTRAINT = 'owner_removed';
    END IF;
END;
$function$;

-- The number of memory series whose owner a committed transaction moved,
-- since the store began (proxiima_core.memory_owner_move_count). The
-- platform role reads it in platform scope, as every ownerless table; any
-- other caller sees no row and gets NULL.
CREATE OR REPLACE FUNCTION proxiima_core.memory_owner_moves()
 RETURNS bigint
 LANGUAGE sql STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core'
AS $function$
    SELECT moves FROM proxiima_core.memory_owner_move_count
$function$;

-- The deferred trigger memory_head_owner_moves adds one for each series whose
-- head changed owner, so no path that moves a series can skip the count. A
-- row hidden by row security would be an update of nothing, so it is refused.
-- Moves hold their owners' fences exclusively, so two moves share no space and
-- no holder counter row; only a move takes this row, so one that waits for it
-- holds no lock the move holding it waits for.
CREATE OR REPLACE FUNCTION proxiima_core.count_memory_owner_move()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    UPDATE proxiima_core.memory_owner_move_count SET moves = moves + 1;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'the owner move count is not visible to this transaction'
            USING ERRCODE = 'PX002';
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NULL;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.count_memory_owner_move() FROM PUBLIC;

-- The taker of the owner fence key for every caller but the erase, which
-- takes its owner's fence through lock_owner_fence_for_erase, or
-- lock_owner_fence_shared_for_erase for one source. Fences are
-- taken in sorted order, and a removed owner is refused once its fence is
-- held, in either mode. An exclusive taker also records its owners in a
-- transaction-local setting that lock_erased_target reads as a hint; the hint
-- is never trusted.
CREATE OR REPLACE FUNCTION proxiima_core.lock_owner_fences(owners uuid[], exclusive boolean)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    fence_owner uuid;
    added boolean := false;
    recorded text[] := string_to_array(
        COALESCE(current_setting('proxiima_core.owner_fence_exclusive', true), ''), ','
    );
BEGIN
    FOR fence_owner IN
        SELECT DISTINCT id
          FROM unnest(COALESCE(owners, '{}'::uuid[])) AS fences(id)
         WHERE id IS NOT NULL
         ORDER BY id
    LOOP
        IF exclusive THEN
            PERFORM pg_advisory_xact_lock(
                hashtextextended('proxiima-owner-fence:' || fence_owner::text, 0)
            );
            IF NOT fence_owner::text = ANY (recorded) THEN
                recorded := recorded || fence_owner::text;
                added := true;
            END IF;
        ELSE
            PERFORM pg_advisory_xact_lock_shared(
                hashtextextended('proxiima-owner-fence:' || fence_owner::text, 0)
            );
        END IF;
    END LOOP;
    IF added THEN
        PERFORM set_config(
            'proxiima_core.owner_fence_exclusive',
            array_to_string(recorded, ','),
            true
        );
    END IF;
    PERFORM proxiima_core.refuse_removed_owners(owners);
END;
$function$;

-- Binds platform scope to the open transaction: every owner setting is
-- cleared, so nothing an owner transaction bound is left. It refuses a
-- connection whose database or role is not the one the boot validated, or
-- whose role came to pass row security, before anything is bound.
CREATE OR REPLACE FUNCTION proxiima_core.bind_platform_scope(
    validated_database bigint, validated_role bigint)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
BEGIN
    IF NOT EXISTS (
        SELECT 1
          FROM pg_catalog.pg_database d CROSS JOIN pg_catalog.pg_roles r
         WHERE d.datname = current_database() AND r.rolname = current_user
           AND d.oid::bigint = validated_database AND r.oid::bigint = validated_role
           AND NOT r.rolsuper AND NOT r.rolbypassrls)
    THEN
        RAISE EXCEPTION 'platform database identity changed after boot'
            USING ERRCODE = 'PX002';
    END IF;
    PERFORM set_config('app.proxiima_scope', 'platform', true),
            set_config('app.owner', '{}', true),
            set_config('app.read_abstraction', '{}', true),
            set_config('app.read_perspective', '{}', true),
            set_config('app.read_goal', '{}', true),
            set_config('app.write_owner', '{}', true),
            set_config('app.write_abstraction', '{}', true),
            set_config('app.write_perspective', '{}', true),
            set_config('app.work_goal', '{}', true),
            set_config('app.manage_owner', '{}', true),
            set_config('app.goal_subject', '', true);
END;
$function$;

-- Registers an owner on first sight as a personal one; a registered owner
-- keeps its row. No conflict target is intentional: `(owner_id)` and
-- `(owner_id, kind)` are both unique, and either must settle the same first
-- sighting.
CREATE OR REPLACE FUNCTION proxiima_core.ensure_owner_row(seen_owner uuid)
 RETURNS void
 LANGUAGE sql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
    INSERT INTO proxiima_core.owners (owner_id, kind)
    VALUES (seen_owner, 'personal')
    ON CONFLICT DO NOTHING
$function$;

-- What a write takes before it claims a key or writes a row, in one round
-- trip: its owner's shared fence, the shared fences of the sources it writes
-- from in the order given, then the owner's row. A write whose transaction
-- holds the owner's fence and row already passes `owner_held`; one with scope
-- fences to take in between registers the owner after them.
CREATE OR REPLACE FUNCTION proxiima_core.take_write_fences(
    write_owner uuid, owner_held boolean, sources text[], registers boolean)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    IF NOT owner_held THEN
        PERFORM proxiima_core.lock_owner_fences(ARRAY[write_owner], false);
    END IF;
    PERFORM pg_advisory_xact_lock_shared(
                hashtextextended('proxiima-source-fence:' || write_owner::text || ':' || u.source, 0)
            )
       FROM unnest(sources) WITH ORDINALITY AS u(source, ord)
      ORDER BY u.ord;
    IF registers THEN
        PERFORM proxiima_core.ensure_owner_row(write_owner);
    END IF;
END;
$function$;

-- The two advisory keys of an owner's embedding route: the route revision
-- lock, which orders every embedding write of the owner against a raise of
-- its minimum revision, and the floor-write lock, which orders two writes
-- that settle that minimum. The order they are taken in is documented in
-- src/verbs/fact_embeddings/route_revision.rs.
CREATE OR REPLACE FUNCTION proxiima_core.route_revision_lock_key(route_owner uuid)
 RETURNS bigint
 LANGUAGE sql
 IMMUTABLE
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT hashtextextended('proxiima-embedding-route-rev:' || route_owner::text, 0)
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.route_floor_lock_key(route_owner uuid)
 RETURNS bigint
 LANGUAGE sql
 IMMUTABLE
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT hashtextextended('proxiima-embedding-route-floor:' || route_owner::text, 0)
$function$;

-- Refuses to read an embedding route row under a snapshot isolation: after a
-- wait for its lock, the row read could predate the raise the lock waited for.
CREATE OR REPLACE FUNCTION proxiima_core.require_route_read_committed()
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'embedding route revision floors are read only under READ COMMITTED'
            USING ERRCODE = 'PX002';
    END IF;
END;
$function$;

-- Keeps a search's continuation plan: deletes the expired plans, stores this
-- one for `ttl_seconds`, then deletes the least recently used others until at
-- most `most_plans` of at most `most_bytes` together are left. Stores take
-- turns under the table lock, so concurrent stores on any replica cannot both
-- count a plan the other evicts, and every other store waits for this one's
-- transaction. The clock is read as each statement runs, after any wait.
CREATE OR REPLACE FUNCTION proxiima_core.keep_search_plan(
    kept_plan uuid, kept_base text, kept_fingerprint text, kept_body bytea,
    ttl_seconds double precision, most_plans bigint, most_bytes bigint)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    kept_bytes bigint;
BEGIN
    LOCK TABLE proxiima_core.search_continuation_plans IN SHARE ROW EXCLUSIVE MODE;
    DELETE FROM proxiima_core.search_continuation_plans WHERE expires_at <= clock_timestamp();
    INSERT INTO proxiima_core.search_continuation_plans
           (plan_id, base_fingerprint, fingerprint, body, expires_at)
    VALUES (kept_plan, kept_base, kept_fingerprint, kept_body,
            clock_timestamp() + make_interval(secs => ttl_seconds))
    RETURNING plan_bytes INTO kept_bytes;
    IF kept_bytes > most_bytes THEN
        RAISE EXCEPTION 'a search continuation plan of % bytes exceeds the bound of % bytes',
            kept_bytes, most_bytes
            USING ERRCODE = 'PX002';
    END IF;
    -- A continuation moves a plan's expiry on by the same time to live, so
    -- the latest expiry is the most recently used plan.
    DELETE FROM proxiima_core.search_continuation_plans AS plan
     USING (SELECT plan_id,
                   row_number() OVER newest AS place,
                   sum(plan_bytes) OVER newest AS bytes
              FROM proxiima_core.search_continuation_plans
             WHERE plan_id <> kept_plan
            WINDOW newest AS (ORDER BY expires_at DESC, plan_id DESC
                              ROWS UNBOUNDED PRECEDING)) AS others
     WHERE plan.plan_id = others.plan_id
       AND (others.place >= most_plans OR others.bytes + kept_bytes > most_bytes);
END;
$function$;

-- The embedding route rows of `owners`, read under their route revision
-- locks, and with `floors` under their floor-write locks too, all shared:
-- every owner's route revision lock in ascending order, then every owner's
-- floor-write lock. Each statement of a volatile function reads what was
-- committed when it began, so the rows are never older than the locks.
CREATE OR REPLACE FUNCTION proxiima_core.lock_route_rows(owners uuid[], floors boolean)
 RETURNS TABLE(owner_id uuid, min_revision bigint, purge_epoch bigint,
               retired_model_ids text[], retired_dims smallint[])
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    ordered uuid[] := ARRAY(SELECT DISTINCT id FROM unnest(owners) AS o(id) ORDER BY id);
    route_owner uuid;
BEGIN
    PERFORM proxiima_core.require_route_read_committed();
    FOREACH route_owner IN ARRAY ordered LOOP
        PERFORM pg_advisory_xact_lock_shared(proxiima_core.route_revision_lock_key(route_owner));
    END LOOP;
    IF floors THEN
        FOREACH route_owner IN ARRAY ordered LOOP
            PERFORM pg_advisory_xact_lock_shared(proxiima_core.route_floor_lock_key(route_owner));
        END LOOP;
    END IF;
    RETURN QUERY
        SELECT r.owner_id, r.min_revision, r.purge_epoch, r.retired_model_ids, r.retired_dims
          FROM proxiima_core.embedding_route_revisions r
         WHERE r.owner_id = ANY (ordered);
END;
$function$;

-- The embedding route row of `route_owner`, read under its floor-write lock,
-- which this takes `exclusive` or shared. Without `waits`, a lock another
-- transaction holds in a conflicting mode answers `taken` false and no row.
-- `taken` with a NULL owner means the owner has no row.
CREATE OR REPLACE FUNCTION proxiima_core.lock_route_floor(
    route_owner uuid, exclusive boolean, waits boolean,
    OUT taken boolean, OUT owner_id uuid, OUT min_revision bigint, OUT purge_epoch bigint,
    OUT retired_model_ids text[], OUT retired_dims smallint[])
 RETURNS record
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    lock_key bigint := proxiima_core.route_floor_lock_key(route_owner);
BEGIN
    PERFORM proxiima_core.require_route_read_committed();
    taken := true;
    IF waits AND exclusive THEN
        PERFORM pg_advisory_xact_lock(lock_key);
    ELSIF waits THEN
        PERFORM pg_advisory_xact_lock_shared(lock_key);
    ELSIF exclusive THEN
        taken := pg_try_advisory_xact_lock(lock_key);
    ELSE
        taken := pg_try_advisory_xact_lock_shared(lock_key);
    END IF;
    IF taken THEN
        SELECT r.owner_id, r.min_revision, r.purge_epoch, r.retired_model_ids, r.retired_dims
          INTO owner_id, min_revision, purge_epoch, retired_model_ids, retired_dims
          FROM proxiima_core.embedding_route_revisions r
         WHERE r.owner_id = route_owner;
    END IF;
END;
$function$;

-- The erase's own exclusive acquisition of its owner's fence: the one
-- acquisition that does not refuse a removed owner, so an erase of an owner
-- it already removed finishes. It records the hint as lock_owner_fences does.
-- No role but its owner, the platform role that runs the erase, may execute it.
CREATE OR REPLACE FUNCTION proxiima_core.lock_owner_fence_for_erase(owner uuid)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    recorded text[] := string_to_array(
        COALESCE(current_setting('proxiima_core.owner_fence_exclusive', true), ''), ','
    );
BEGIN
    PERFORM pg_advisory_xact_lock(
        hashtextextended('proxiima-owner-fence:' || owner::text, 0)
    );
    IF NOT owner::text = ANY (recorded) THEN
        PERFORM set_config(
            'proxiima_core.owner_fence_exclusive',
            array_to_string(recorded || owner::text, ','),
            true
        );
    END IF;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.lock_owner_fence_for_erase(owner uuid) FROM PUBLIC;

-- A source-scope erase's own shared acquisition of its owner's fence. Like
-- the whole erase's, it does not refuse a removed owner, so the erase reads
-- its admission under the fence and answers a request on a removed person as
-- it answers any person. It records no hint: the fence is shared. No role but
-- its owner, the platform role that runs the erase, may execute it.
CREATE OR REPLACE FUNCTION proxiima_core.lock_owner_fence_shared_for_erase(owner uuid)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    PERFORM pg_advisory_xact_lock_shared(
        hashtextextended('proxiima-owner-fence:' || owner::text, 0)
    );
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.lock_owner_fence_shared_for_erase(owner uuid) FROM PUBLIC;

-- The one taker of the version lock (`proxiima-forget:<t>`). Every holder of a
-- version lock on a row holds the shared or exclusive fence of that row's
-- owner, so an owner's exclusive fence excludes every such holder.
-- Targets without a row have no owner and need no fence. Every writer runs
-- READ COMMITTED, so each lookup sees rows committed since the last one.
-- The owners settle under their fences before the version locks: a transfer
-- that moved a target away has committed once its source's fence is granted,
-- and while the current owner's fence is held no transfer moves the row
-- again. So the version locks are never held while the fence of an owner a
-- transfer moved a target to is awaited, which is the order its erase takes
-- them in. Only a row first committed after the version locks adds an owner
-- after them.
-- The lookup runs under the caller's row security: the runtime role may not
-- execute a definer, so the pin triggers, which bind platform scope before
-- they call this, fence every owner, and a direct caller fences the owners
-- whose rows it can read.
CREATE OR REPLACE FUNCTION proxiima_core.lock_pin_targets(targets uuid[])
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    ids uuid[];
    owners uuid[];
    new_owners uuid[];
    held uuid[] := '{}'::uuid[];
    version_locked boolean := false;
BEGIN
    SELECT COALESCE(array_agg(DISTINCT id ORDER BY id), '{}'::uuid[])
      INTO ids
      FROM unnest(COALESCE(targets, '{}'::uuid[])) AS pins(id)
     WHERE id IS NOT NULL;
    IF ids = '{}'::uuid[] THEN
        RETURN;
    END IF;
    LOOP
        SELECT COALESCE(array_agg(DISTINCT row_owner ORDER BY row_owner), '{}'::uuid[])
          INTO owners
          FROM (
              SELECT m.owner_id AS row_owner
                FROM proxiima_core.memory_including_forgotten m
               WHERE m.t = ANY (ids)
              UNION ALL
              SELECT g.owner_id
                FROM proxiima_core.goal g
               WHERE g.t = ANY (ids)
          ) rows;
        IF owners <@ held THEN
            EXIT WHEN version_locked;
            -- One statement, in the sorted order of `ids`.
            PERFORM pg_advisory_xact_lock(
                        hashtextextended('proxiima-forget:' || u.target::text, 0)
                    )
               FROM unnest(ids) WITH ORDINALITY AS u(target, ord)
              ORDER BY u.ord;
            version_locked := true;
        ELSE
            -- Only the owners not yet fenced; each is taken once.
            SELECT COALESCE(array_agg(o ORDER BY o), '{}'::uuid[])
              INTO new_owners
              FROM unnest(owners) AS o
             WHERE NOT (o = ANY (held));
            PERFORM proxiima_core.lock_owner_fences(new_owners, false);
            held := held || new_owners;
        END IF;
    END LOOP;
END;
$function$;

-- The advisory key of a Memory series' handle: a namespace apart from the
-- version locks, since a handle and a `t` may be the same id.
CREATE OR REPLACE FUNCTION proxiima_core.memory_handle_lock_key(series uuid)
 RETURNS bigint
 LANGUAGE sql
 IMMUTABLE
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT hashtextextended('proxiima-memory-handle:' || series::text, 0)
$function$;

-- What a new version of a series another transaction can name waits for, in
-- one round trip: the lock of its handle, the version locks of `targets`,
-- then the row of its head, which stays locked. `head` is the version that
-- row names, NULL for a series with no version; `stands` is whether that
-- version is still one of `series_owner` and not forgotten.
CREATE OR REPLACE FUNCTION proxiima_core.lock_memory_series(
    series uuid, series_owner uuid, targets uuid[], OUT head uuid, OUT stands boolean)
 RETURNS record
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    PERFORM pg_advisory_xact_lock(proxiima_core.memory_handle_lock_key(series));
    PERFORM proxiima_core.lock_pin_targets(targets);
    SELECT h.t, m.t IS NOT NULL INTO head, stands
      FROM proxiima_core.memory_head h
      LEFT JOIN proxiima_core.memory_including_forgotten m
        ON m.t = h.t AND m.owner_id = series_owner AND m.forgotten_at IS NULL
     WHERE h.handle = series
       FOR UPDATE OF h;
END;
$function$;

-- The witness triggers' lock. The setting is a hint: the owner's exclusive
-- fence is taken again, which is a local no-op when held and a real
-- acquisition when the setting was forged, so protection is never skipped.
-- That fence excludes every version-lock holder on the owner's rows.
CREATE OR REPLACE FUNCTION proxiima_core.lock_erased_target(target uuid, owner uuid)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    IF owner::text = ANY (string_to_array(
        COALESCE(current_setting('proxiima_core.owner_fence_exclusive', true), ''), ','
    )) THEN
        PERFORM proxiima_core.lock_owner_fences(ARRAY[owner], true);
    ELSE
        PERFORM proxiima_core.lock_pin_targets(ARRAY[target]);
    END IF;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.lock_erased_target(target uuid, owner uuid) FROM PUBLIC;

-- Memory functions

CREATE OR REPLACE FUNCTION proxiima_core.memory_align_head()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
DECLARE
    head_kind proxiima_core.memory_kind;
    head_owner uuid;
    head_schema text;
BEGIN
    SELECT kind, owner_id, schema_id INTO head_kind, head_owner, head_schema
      FROM proxiima_core.memory_head
     WHERE handle = NEW.handle;
    IF head_kind IS DISTINCT FROM NEW.kind
       OR head_owner IS DISTINCT FROM NEW.owner_id
       OR head_schema IS DISTINCT FROM NEW.schema_id THEN
        IF proxiima_core.schema_evolution_intermediate_memory_image_permits(
            NEW.t, NEW.schema_id, head_schema, NEW.handle, NEW.kind, NEW.owner_id
        ) THEN
            RETURN NEW;
        END IF;
        RAISE EXCEPTION 'memory kind/owner/schema must equal memory_head'
            USING ERRCODE = 'PX001', CONSTRAINT = 'series_identity_fixed';
    END IF;
    RETURN NEW;
END;
$function$;

-- `Proxiima.SchemaEvolution.identityRoutes`. The capture inverse follows the mapped admission across owners.
-- `Causa.hard_erase_memory_records_kind`.
CREATE OR REPLACE FUNCTION proxiima_core.memory_erase_witness()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    IF EXISTS (
        SELECT 1
          FROM proxiima_core.schema_evolution_terminal_mappings(NULL, ARRAY[OLD.t]) mapping
          JOIN proxiima_core.memory_including_forgotten target
            ON target.t = mapping.target_id AND target.schema_id = mapping.target_schema
           AND target.owner_id = mapping.record_owner
         WHERE mapping.record_kind = 'memory' AND mapping.record_owner = OLD.owner_id
           AND mapping.source_id = OLD.t AND mapping.source_schema = OLD.schema_id
    ) THEN
        PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
        RETURN OLD;
    END IF;
    DELETE FROM proxiima_core.publication_outbox outbox
     USING proxiima_core.schema_evolution_publication link
    WHERE link.memory_t = OLD.t AND outbox.t = link.publication_t;
    DELETE FROM proxiima_core.publication_origin origin
     USING proxiima_core.schema_evolution_publication link
    WHERE link.memory_t = OLD.t AND origin.t = link.publication_t;
    PERFORM proxiima_core.lock_erased_target(OLD.t, OLD.owner_id);
    -- Forget keeps the row (#488), so deleting a memory row is always an
    -- erase and always leaves a witness.
    PERFORM proxiima_core.record_erased_pin_target(
        OLD.t, OLD.kind::text::proxiima_core.pin_target_kind
    );
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN OLD;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.memory_erase_witness() FROM PUBLIC;

-- Holder caps (`Proxiima.HolderCaps`). Bytes are charged per space and writer
-- (`Proxiima.HolderCaps.byteCharge`). The bytes a blob counts when a space
-- and writer first cite it: the largest size any upload of it declared,
-- whatever the upload's status. An upload is of a blob when it names it, or
-- when the blob is an uploaded object (`core/uploaded-blob-v1`) with the
-- upload's owner and content hash, as a staged upload is before it completes.
-- A completion that comes later changes nothing.
CREATE OR REPLACE FUNCTION proxiima_core.holder_blob_bytes(cap_blob uuid)
 RETURNS bigint
 LANGUAGE sql
 STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
    SELECT COALESCE(max(sized.bytes), 0)
      FROM (
          SELECT up.expected_byte_len AS bytes
            FROM proxiima_core.blob_uploads up
           WHERE up.blob_id = cap_blob
          UNION ALL
          SELECT up.expected_byte_len
            FROM proxiima_core.blob b
            JOIN proxiima_core.blob_uploads up
              ON up.owner_id = b.owner_id AND up.content_hash = b.content_hash
           WHERE b.blob_id = cap_blob AND b.schema_id = 'core/uploaded-blob-v1'
      ) sized
$function$;

-- The holder tables' policy admits the table owner's role under the platform
-- scope and nothing else; any other caller sees fewer rows and would get a
-- wrong answer instead of an error. Every holder function a host calls checks
-- the same two things first.
CREATE OR REPLACE FUNCTION proxiima_core.holder_cap_require_platform()
 RETURNS void
 LANGUAGE plpgsql
 STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    IF current_setting('app.proxiima_scope', true) IS DISTINCT FROM 'platform'
       OR NOT pg_has_role(current_user,
              (SELECT relowner FROM pg_catalog.pg_class
                WHERE oid = 'proxiima_core.holder_cap'::regclass), 'USAGE') THEN
        RAISE EXCEPTION 'holder caps: runs in platform scope under the platform role only'
            USING ERRCODE = 'PX001', CONSTRAINT = 'platform_scope_required';
    END IF;
END;
$function$;

-- Whom a live memory of `space` written by `writer` counts against
-- (`Proxiima.HolderCaps.holderOf`): a person's own space counts against that
-- person; in a group, the writer while the writer is a registered person with
-- a role there (the flat role projection), otherwise the group's account, and
-- NULL when the group names none. Reads across owners need platform scope.
CREATE OR REPLACE FUNCTION proxiima_core.holder_of(space uuid, writer uuid)
 RETURNS uuid
 LANGUAGE plpgsql
 STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    PERFORM proxiima_core.holder_cap_require_platform();
    IF NOT EXISTS (SELECT 1 FROM proxiima_core.owners WHERE owner_id = space AND kind = 'group') THEN
        RETURN space;
    END IF;
    IF EXISTS (SELECT 1 FROM proxiima_core.group_role_projection p
                 JOIN proxiima_core.owners o ON o.owner_id = p.member_user_id AND o.kind = 'personal'
                WHERE p.member_user_id = writer AND p.group_id = space) THEN
        RETURN writer;
    END IF;
    RETURN (SELECT account_id FROM proxiima_core.group_account WHERE group_id = space);
END;
$function$;

-- What a holder holds, from the counters, in the three index ranges of
-- `Proxiima.HolderCaps.holdingRanges`: the total of their own space, their
-- counters as a writer in groups where they have a role, and for each group
-- they are the account of, its total minus the counters of its current
-- members. None of the ranges reads a departed writer's counter. Called by
-- the commit-time check under the platform scope. A table function with no
-- SET clause, so a caller's plan inlines it and shows the three ranges.
CREATE OR REPLACE FUNCTION proxiima_core.holder_held(holder uuid)
 RETURNS TABLE(memories bigint, cited_bytes numeric)
 LANGUAGE sql
 STABLE
AS $function$
    SELECT COALESCE(sum(r.memories), 0)::bigint, COALESCE(sum(r.cited_bytes), 0)
      FROM (
          SELECT s.memories, s.cited_bytes
            FROM proxiima_core.holder_space_count s
           WHERE s.space_id = holder
             AND NOT EXISTS (SELECT 1 FROM proxiima_core.owners o
                              WHERE o.owner_id = holder AND o.kind = 'group')
          UNION ALL
          SELECT c.memories, c.cited_bytes
            FROM proxiima_core.holder_count c
            JOIN proxiima_core.group_role_projection p
              ON p.member_user_id = c.writer_id AND p.group_id = c.space_id
           WHERE c.writer_id = holder
          UNION ALL
          SELECT s.memories - COALESCE(m.memories, 0), s.cited_bytes - COALESCE(m.cited_bytes, 0)
            FROM proxiima_core.group_account a
            JOIN proxiima_core.holder_space_count s ON s.space_id = a.group_id
            LEFT JOIN LATERAL (
                SELECT sum(c.memories) AS memories, sum(c.cited_bytes) AS cited_bytes
                  FROM proxiima_core.group_role_projection p
                  JOIN proxiima_core.owners o
                    ON o.owner_id = p.member_user_id AND o.kind = 'personal'
                  JOIN proxiima_core.holder_count c
                    ON c.space_id = p.group_id AND c.writer_id = p.member_user_id
                 WHERE p.group_id = a.group_id
            ) m ON true
           WHERE a.account_id = holder
      ) r
$function$;

-- What each holder holds, counted from the rows with no counter, so it
-- answers on a store with no cap: the live memories (one per series head
-- whose current version is not forgotten) that count against the holder, and
-- per space and writer the bytes of the distinct blobs they cite. The
-- maintained counters charge a blob when its first counted citation arrives
-- and refund it when its last leaves, so a change of its upload record in
-- between shows here only.
CREATE OR REPLACE FUNCTION proxiima_core.holder_holdings(holders uuid[])
 RETURNS TABLE(holder_id uuid, memories bigint, cited_bytes numeric)
 LANGUAGE plpgsql
 STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    PERFORM proxiima_core.holder_cap_require_platform();
    RETURN QUERY
    WITH asked AS (
        SELECT DISTINCT a.holder FROM unnest(holders) AS a(holder)
    ), live AS (
        SELECT a.holder, h.owner_id AS space_id, m.by AS writer_id, m.blob_id
          FROM asked a
          JOIN proxiima_core.memory_head h ON h.owner_id = a.holder
          JOIN proxiima_core.memory_including_forgotten m ON m.t = h.t
         WHERE m.forgotten_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM proxiima_core.owners o
                            WHERE o.owner_id = a.holder AND o.kind = 'group')
        UNION ALL
        SELECT a.holder, h.owner_id, m.by, m.blob_id
          FROM asked a
          JOIN proxiima_core.group_role_projection p ON p.member_user_id = a.holder
          JOIN proxiima_core.owners o ON o.owner_id = a.holder AND o.kind = 'personal'
          JOIN proxiima_core.memory_head h ON h.owner_id = p.group_id
          JOIN proxiima_core.memory_including_forgotten m ON m.t = h.t
         WHERE m.forgotten_at IS NULL AND m.by = a.holder
        UNION ALL
        SELECT a.holder, h.owner_id, m.by, m.blob_id
          FROM asked a
          JOIN proxiima_core.group_account g ON g.account_id = a.holder
          JOIN proxiima_core.memory_head h ON h.owner_id = g.group_id
          JOIN proxiima_core.memory_including_forgotten m ON m.t = h.t
         WHERE m.forgotten_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM proxiima_core.group_role_projection p
                             JOIN proxiima_core.owners o
                               ON o.owner_id = p.member_user_id AND o.kind = 'personal'
                            WHERE p.group_id = g.group_id AND p.member_user_id = m.by)
    )
    SELECT a.holder,
           (SELECT count(*) FROM live l WHERE l.holder = a.holder),
           (SELECT COALESCE(sum(proxiima_core.holder_blob_bytes(b.blob_id)::numeric), 0)
              FROM (SELECT DISTINCT l.space_id, l.writer_id, l.blob_id
                      FROM live l
                     WHERE l.holder = a.holder AND l.blob_id IS NOT NULL) b)
      FROM asked a;
END;
$function$;

-- A schema evolution writes under permits only the validated migration lane
-- can insert, so its writes are the migration's own and no cap refuses them.
CREATE OR REPLACE FUNCTION proxiima_core.schema_evolution_lane_open()
 RETURNS boolean
 LANGUAGE sql
 STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
    SELECT EXISTS (
        SELECT 1 FROM proxiima_core.schema_evolution_authority
         WHERE xact = pg_current_xact_id())
$function$;

-- The cap regime (`Proxiima.HolderCaps.writeLockOrder`, its first lock):
-- every memory write takes it shared at commit before it reads anything, and
-- setting or lifting a cap takes it exclusively, so a census never runs
-- beside a write that saw an uncapped store and no cap changes between a
-- write's reconcile and its check.
CREATE OR REPLACE FUNCTION proxiima_core.holder_regime_lock_key()
 RETURNS bigint
 LANGUAGE sql
 IMMUTABLE
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT hashtextextended('proxiima_core.holder_cap_regime', 0)
$function$;

-- The group trees of `spaces`, shared, in root order: a membership writer
-- and set_group_account hold a tree exclusively, so who holds a series cannot
-- change between a write's check and its commit. A personal space has no tree.
CREATE OR REPLACE FUNCTION proxiima_core.holder_lock_trees(spaces uuid[])
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    roots uuid[];
    root uuid;
    locked uuid[] := '{}';
BEGIN
    LOOP
        roots := ARRAY(
            SELECT DISTINCT COALESCE(proxiima_core.group_tree_root(s), s)
              FROM unnest(spaces) AS s
             WHERE EXISTS (SELECT 1 FROM proxiima_core.owners
                            WHERE owner_id = s AND kind = 'group')
             ORDER BY 1);
        EXIT WHEN roots <@ locked;
        FOREACH root IN ARRAY roots LOOP
            IF NOT root = ANY (locked) THEN
                PERFORM pg_advisory_xact_lock_shared(
                    hashtextextended('proxiima-group-tree:' || root::text, 0));
                locked := locked || root;
            END IF;
        END LOOP;
    END LOOP;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.holder_lock_trees(uuid[]) FROM PUBLIC;

-- Count the whole store into empty counters: the store's first cap, under the
-- regime held exclusively.
CREATE OR REPLACE FUNCTION proxiima_core.holder_census()
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    INSERT INTO proxiima_core.holder_series (handle, space_id, writer_id, blob_id)
    SELECT h.handle, h.owner_id, m.by, m.blob_id
      FROM proxiima_core.memory_head h
      JOIN proxiima_core.memory_including_forgotten m ON m.t = h.t
     WHERE m.forgotten_at IS NULL;
    INSERT INTO proxiima_core.holder_blob (space_id, writer_id, blob_id, bytes_charged, citations)
    SELECT space_id, writer_id, blob_id, proxiima_core.holder_blob_bytes(blob_id), count(*)
      FROM proxiima_core.holder_series
     WHERE blob_id IS NOT NULL
     GROUP BY space_id, writer_id, blob_id;
    INSERT INTO proxiima_core.holder_count (space_id, writer_id, memories, cited_bytes)
    SELECT s.space_id, s.writer_id, count(*),
           COALESCE((SELECT sum(b.bytes_charged) FROM proxiima_core.holder_blob b
                      WHERE b.space_id = s.space_id AND b.writer_id = s.writer_id), 0)
      FROM proxiima_core.holder_series s
     GROUP BY s.space_id, s.writer_id;
    INSERT INTO proxiima_core.holder_space_count (space_id, memories, cited_bytes)
    SELECT space_id, sum(memories), sum(cited_bytes)
      FROM proxiima_core.holder_count
     GROUP BY space_id;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.holder_census() FROM PUBLIC;

-- Whether the store keeps the holder counters: while some holder or some
-- space has a cap (`Proxiima.HolderCaps.counterWork`). Callers hold the cap
-- regime, so the answer cannot change before they commit.
CREATE OR REPLACE FUNCTION proxiima_core.holder_counted()
 RETURNS boolean
 LANGUAGE sql
 STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
    SELECT EXISTS (SELECT 1 FROM proxiima_core.holder_cap)
        OR EXISTS (SELECT 1 FROM proxiima_core.space_cap)
$function$;

-- Delete every counter and this transaction's notes of them: the store's
-- last cap was lifted, under the regime held exclusively.
CREATE OR REPLACE FUNCTION proxiima_core.holder_counters_drop()
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    DELETE FROM proxiima_core.holder_blob;
    DELETE FROM proxiima_core.holder_series;
    DELETE FROM proxiima_core.holder_count;
    DELETE FROM proxiima_core.holder_space_count;
    PERFORM proxiima_core.holder_notes_clear();
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.holder_counters_drop() FROM PUBLIC;

-- Set a holder's caps; all-NULL lifts them. The store's first cap counts the
-- store, and lifting its last cap drops the counters
-- (`Proxiima.HolderCaps.counterWork`). Either holds the cap regime
-- exclusively, so it waits for every write that is committing and the caps
-- cannot change between a write's reconcile and its check. A cap below the
-- holdings refuses only what raises them. Platform scope, READ COMMITTED.
CREATE OR REPLACE FUNCTION proxiima_core.set_holder_cap(cap_holder uuid, cap_memories bigint, cap_cited_bytes bigint)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    PERFORM proxiima_core.holder_cap_require_platform();
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'setting a holder cap requires a READ COMMITTED transaction'
            USING ERRCODE = 'PX001', CONSTRAINT = 'read_committed_required';
    END IF;
    IF cap_memories IS NULL AND cap_cited_bytes IS NULL THEN
        IF NOT EXISTS (SELECT 1 FROM proxiima_core.holder_cap WHERE holder_id = cap_holder) THEN
            RETURN;
        END IF;
        PERFORM pg_advisory_xact_lock(proxiima_core.holder_regime_lock_key());
        DELETE FROM proxiima_core.holder_cap WHERE holder_id = cap_holder;
        IF NOT proxiima_core.holder_counted() THEN
            PERFORM proxiima_core.holder_counters_drop();
        END IF;
        RETURN;
    END IF;
    PERFORM pg_advisory_xact_lock(proxiima_core.holder_regime_lock_key());
    IF NOT proxiima_core.holder_counted() THEN
        PERFORM proxiima_core.holder_census();
    END IF;
    INSERT INTO proxiima_core.holder_cap (holder_id, memories, cited_bytes)
    VALUES (cap_holder, cap_memories, cap_cited_bytes)
    ON CONFLICT (holder_id) DO UPDATE
        SET memories = EXCLUDED.memories, cited_bytes = EXCLUDED.cited_bytes;
END;
$function$;

-- Set a space's cap on the live memories it holds; NULL lifts it. Counts and
-- drops the counters as set_holder_cap does, under the same regime held
-- exclusively. A cap below the space's total refuses only what raises it.
-- Platform scope, READ COMMITTED.
CREATE OR REPLACE FUNCTION proxiima_core.set_space_cap(cap_space uuid, cap_memories bigint)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    PERFORM proxiima_core.holder_cap_require_platform();
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'setting a space cap requires a READ COMMITTED transaction'
            USING ERRCODE = 'PX001', CONSTRAINT = 'read_committed_required';
    END IF;
    IF cap_memories IS NULL THEN
        IF NOT EXISTS (SELECT 1 FROM proxiima_core.space_cap WHERE space_id = cap_space) THEN
            RETURN;
        END IF;
        PERFORM pg_advisory_xact_lock(proxiima_core.holder_regime_lock_key());
        DELETE FROM proxiima_core.space_cap WHERE space_id = cap_space;
        IF NOT proxiima_core.holder_counted() THEN
            PERFORM proxiima_core.holder_counters_drop();
        END IF;
        RETURN;
    END IF;
    PERFORM pg_advisory_xact_lock(proxiima_core.holder_regime_lock_key());
    IF NOT proxiima_core.holder_counted() THEN
        PERFORM proxiima_core.holder_census();
    END IF;
    INSERT INTO proxiima_core.space_cap (space_id, memories)
    VALUES (cap_space, cap_memories)
    ON CONFLICT (space_id) DO UPDATE SET memories = EXCLUDED.memories;
END;
$function$;

-- Name the person `account_group`'s memories count against when their writer
-- has no role in it, or clear it with NULL. The account must hold a direct
-- admin row in the group, and that row cannot end while it is named
-- (`Proxiima.HolderCaps.adminRowWriteAdmitted`). Holds the group's tree
-- exclusively, as a membership write does, so no memory write of the tree
-- commits beside it, and the old and the new account as holders, so no check
-- of either reads its holdings half moved. Platform scope, READ COMMITTED.
CREATE OR REPLACE FUNCTION proxiima_core.set_group_account(account_group uuid, account_person uuid)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    PERFORM proxiima_core.holder_cap_require_platform();
    PERFORM proxiima_core.lock_group_tree(account_group);
    PERFORM proxiima_core.holder_lock(ARRAY[
        (SELECT account_id FROM proxiima_core.group_account WHERE group_id = account_group),
        account_person]);
    IF account_person IS NULL THEN
        DELETE FROM proxiima_core.group_account WHERE group_id = account_group;
        RETURN;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM proxiima_core.group_memberships
                    WHERE group_id = account_group AND member_user_id = account_person
                      AND relation = 'admin') THEN
        RAISE EXCEPTION 'the account of a group is one of its direct admins'
            USING ERRCODE = 'PX001', CONSTRAINT = 'group_account_admin';
    END IF;
    INSERT INTO proxiima_core.group_account (group_id, account_id)
    VALUES (account_group, account_person)
    ON CONFLICT (group_id) DO UPDATE SET account_id = EXCLUDED.account_id;
END;
$function$;

-- Take every member and every subgroup out of `emptied` and clear its account,
-- holding each lock the removals take before the first row leaves, every kind
-- in one ordered batch (`Proxiima.HolderCaps.batchLockOrder`): the group's
-- tree, the owner kind of each direct member and subgroup, the projection key
-- of everyone with a role in the group, then their holders and the account of
-- every group they hold a role in. One removal after another would take each
-- one's keys a batch at a time, and a writer taking two of them in the other
-- order would wait on this one while it waits on the writer. Platform scope,
-- READ COMMITTED.
CREATE OR REPLACE FUNCTION proxiima_core.empty_group(emptied uuid)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    members uuid[];
    users uuid[];
BEGIN
    PERFORM proxiima_core.holder_cap_require_platform();
    PERFORM proxiima_core.lock_group_tree(emptied);
    SELECT ARRAY(
        SELECT m.member_user_id FROM proxiima_core.group_memberships m WHERE m.group_id = emptied
        UNION SELECT e.child_group_id FROM proxiima_core.group_edges e WHERE e.parent_group_id = emptied)
      INTO members;
    SELECT ARRAY(
        SELECT DISTINCT p.member_user_id FROM proxiima_core.group_role_projection p
         WHERE p.group_id = emptied)
      INTO users;
    PERFORM proxiima_core.lock_authority_targets(members, users);
    PERFORM proxiima_core.holder_lock(users || ARRAY(
        SELECT a.account_id
          FROM proxiima_core.group_role_projection p
          JOIN proxiima_core.group_account a ON a.group_id = p.group_id
         WHERE p.member_user_id = ANY (users)));
    DELETE FROM proxiima_core.group_account WHERE group_id = emptied;
    DELETE FROM proxiima_core.group_edges WHERE parent_group_id = emptied;
    DELETE FROM proxiima_core.group_memberships WHERE group_id = emptied;
END;
$function$;

-- Move `moved` out of the group that holds it, if one does, into `entered` as
-- `moved_relation`, holding each lock the old edge's removal and the new
-- edge's insert take before either changes, every kind in one ordered batch
-- (`Proxiima.HolderCaps.batchLockOrder`): the trees of both groups, the owner
-- kind of both, the projection key of everyone with a role in `moved`, then
-- their holders and the account of every group they hold a role in now or
-- will in `entered` and above it. The moved group's own tree, which it roots
-- once out of the old one, no other writer reaches while the old one is held.
-- Removing the edge and then adding the new one would hold the people while
-- it waits for the entered groups' accounts, and a writer taking one of each
-- in the other order would wait on this one while it waits on the writer.
-- Platform scope, READ COMMITTED.
CREATE OR REPLACE FUNCTION proxiima_core.move_group(moved uuid, entered uuid, moved_relation proxiima_core.membership_relation)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    users uuid[];
BEGIN
    PERFORM proxiima_core.holder_cap_require_platform();
    PERFORM proxiima_core.lock_group_trees(moved, entered);
    SELECT ARRAY(
        SELECT DISTINCT p.member_user_id FROM proxiima_core.group_role_projection p
         WHERE p.group_id = moved)
      INTO users;
    PERFORM proxiima_core.lock_authority_targets(ARRAY[moved, entered], users);
    PERFORM proxiima_core.holder_lock(users || ARRAY(
        SELECT a.account_id
          FROM proxiima_core.group_role_projection p
          JOIN proxiima_core.group_account a ON a.group_id = p.group_id
         WHERE p.member_user_id = ANY (users)) || ARRAY(
        WITH RECURSIVE above(group_id) AS (
            SELECT entered
          UNION SELECT e.parent_group_id FROM above u
            JOIN proxiima_core.group_edges e ON e.child_group_id = u.group_id)
        SELECT a.account_id FROM above u
          JOIN proxiima_core.group_account a ON a.group_id = u.group_id));
    DELETE FROM proxiima_core.group_edges WHERE child_group_id = moved;
    INSERT INTO proxiima_core.group_edges (child_group_id, parent_group_id, relation)
    VALUES (moved, entered, moved_relation);
END;
$function$;

-- The name of a transaction-local setting about one space and writer whose
-- counter this transaction changed: `delta` (what its own changes did to the
-- counter, as memories and bytes) and `added` (it added a version, a restore,
-- a transfer in or a repointed blob there). The commit-time check sums them
-- per holder, resolved then, after the transaction's last change of a role
-- or an account.
CREATE OR REPLACE FUNCTION proxiima_core.holder_pair_flag(flag text, space uuid, writer uuid)
 RETURNS text
 LANGUAGE sql
 IMMUTABLE
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT 'app.proxiima_holder_' || flag || '.p' || replace(space::text, '-', '_')
        || '_' || replace(writer::text, '-', '_')
$function$;

-- The setting that lists the writers this transaction noted in one space;
-- `app.proxiima_holder_spaces` lists the spaces.
CREATE OR REPLACE FUNCTION proxiima_core.holder_writers_flag(space uuid)
 RETURNS text
 LANGUAGE sql
 IMMUTABLE
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT 'app.proxiima_holder_writers.s' || replace(space::text, '-', '_')
$function$;

-- Add one change to a space and writer's delta, and mark it added.
CREATE OR REPLACE FUNCTION proxiima_core.holder_note(space uuid, writer uuid, memories bigint, cited_bytes numeric, adds boolean)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    setting text := proxiima_core.holder_pair_flag('delta', space, writer);
    noted text := COALESCE(current_setting(setting, true), '');
    writers text;
BEGIN
    IF noted = '' THEN
        noted := '0,0';
        writers := COALESCE(current_setting(proxiima_core.holder_writers_flag(space), true), '');
        IF writers = '' THEN
            PERFORM set_config('app.proxiima_holder_spaces',
                COALESCE(NULLIF(current_setting('app.proxiima_holder_spaces', true), '') || ',', '')
                    || space::text, true);
        END IF;
        PERFORM set_config(proxiima_core.holder_writers_flag(space),
            COALESCE(NULLIF(writers, '') || ',', '') || writer::text, true);
    END IF;
    PERFORM set_config(setting,
        (split_part(noted, ',', 1)::bigint + memories)::text || ','
            || (split_part(noted, ',', 2)::numeric + cited_bytes)::text, true);
    IF adds THEN
        PERFORM set_config(proxiima_core.holder_pair_flag('added', space, writer), 'on', true);
    END IF;
END;
$function$;

-- Every space and writer this transaction noted, with its delta and whether
-- it added.
CREATE OR REPLACE FUNCTION proxiima_core.holder_notes()
 RETURNS TABLE(space_id uuid, writer_id uuid, memories bigint, cited_bytes numeric, added boolean)
 LANGUAGE sql
 STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
    SELECT s.space::uuid, w.writer::uuid,
           split_part(d.delta, ',', 1)::bigint, split_part(d.delta, ',', 2)::numeric,
           COALESCE(current_setting(
               proxiima_core.holder_pair_flag('added', s.space::uuid, w.writer::uuid), true), '') = 'on'
      FROM unnest(string_to_array(
               NULLIF(current_setting('app.proxiima_holder_spaces', true), ''), ',')) AS s(space)
     CROSS JOIN LATERAL unnest(string_to_array(
               current_setting(proxiima_core.holder_writers_flag(s.space::uuid), true), ',')) AS w(writer)
     CROSS JOIN LATERAL (SELECT current_setting(
               proxiima_core.holder_pair_flag('delta', s.space::uuid, w.writer::uuid), true) AS delta) d
$function$;

-- Forget this transaction's notes: lifting the store's last cap drops the
-- counters they were changes of.
CREATE OR REPLACE FUNCTION proxiima_core.holder_notes_clear()
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    noted record;
BEGIN
    FOR noted IN SELECT space_id, writer_id FROM proxiima_core.holder_notes() LOOP
        PERFORM set_config(proxiima_core.holder_pair_flag('delta', noted.space_id, noted.writer_id), '', true);
        PERFORM set_config(proxiima_core.holder_pair_flag('added', noted.space_id, noted.writer_id), '', true);
        PERFORM set_config(proxiima_core.holder_writers_flag(noted.space_id), '', true);
    END LOOP;
    PERFORM set_config('app.proxiima_holder_spaces', '', true);
END;
$function$;

-- The capped holders this transaction raised: its notes summed per holder,
-- resolved now. A holder it raised that it also added for is checked.
CREATE OR REPLACE FUNCTION proxiima_core.holder_raised()
 RETURNS TABLE(holder uuid, memories bigint, cited_bytes numeric, added boolean)
 LANGUAGE sql
 STABLE
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
    SELECT q.holder, q.memories, q.cited_bytes, q.added
      FROM (SELECT proxiima_core.holder_of(n.space_id, n.writer_id) AS holder,
                   sum(n.memories)::bigint AS memories, sum(n.cited_bytes) AS cited_bytes,
                   bool_or(n.added) AS added
              FROM proxiima_core.holder_notes() n
             GROUP BY 1) q
     WHERE (q.memories > 0 OR q.cited_bytes > 0)
       AND EXISTS (SELECT 1 FROM proxiima_core.holder_cap c WHERE c.holder_id = q.holder)
$function$;

-- Hold `holders`, exclusively and in id order, until the transaction ends
-- (`Proxiima.HolderCaps.writeLockOrder`, its holders). The commit-time check
-- holds every capped holder the transaction raised, and whatever moves
-- holdings between holders (a change of roles, set_group_account) holds both
-- sides, so what the check reads of a holder cannot change before it commits.
CREATE OR REPLACE FUNCTION proxiima_core.holder_lock(holders uuid[])
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    locked uuid;
BEGIN
    FOR locked IN SELECT DISTINCT h FROM unnest(holders) AS h WHERE h IS NOT NULL ORDER BY 1 LOOP
        PERFORM pg_advisory_xact_lock(hashtextextended('proxiima-holder:' || locked::text, 0));
    END LOOP;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.holder_lock(uuid[]) FROM PUBLIC;

-- Add `memories` and `cited_bytes` to a space's total and to one space and
-- writer's counter, the total first, as every counter change takes them. An
-- existing row is updated in place: an insert's CHECK would see a negative
-- change before its conflict.
CREATE OR REPLACE FUNCTION proxiima_core.holder_count_add(space uuid, writer uuid, memories bigint, cited_bytes numeric)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    UPDATE proxiima_core.holder_space_count AS s
       SET memories = s.memories + holder_count_add.memories,
           cited_bytes = s.cited_bytes + holder_count_add.cited_bytes
     WHERE s.space_id = space;
    IF NOT FOUND THEN
        INSERT INTO proxiima_core.holder_space_count AS s (space_id, memories, cited_bytes)
        VALUES (space, memories, cited_bytes)
        ON CONFLICT (space_id) DO UPDATE
            SET memories = s.memories + EXCLUDED.memories,
                cited_bytes = s.cited_bytes + EXCLUDED.cited_bytes;
    END IF;
    UPDATE proxiima_core.holder_count AS c
       SET memories = c.memories + holder_count_add.memories,
           cited_bytes = c.cited_bytes + holder_count_add.cited_bytes
     WHERE c.space_id = space AND c.writer_id = writer;
    IF NOT FOUND THEN
        INSERT INTO proxiima_core.holder_count AS c (space_id, writer_id, memories, cited_bytes)
        VALUES (space, writer, memories, cited_bytes)
        ON CONFLICT (space_id, writer_id) DO UPDATE
            SET memories = c.memories + EXCLUDED.memories,
                cited_bytes = c.cited_bytes + EXCLUDED.cited_bytes;
    END IF;
END;
$function$;

-- Keep holder_series, holder_blob and the counters equal to the rows, for one
-- series, in the order of `Proxiima.HolderCaps.writeLockOrder`: the cap regime
-- shared (and nothing more on a store with no cap,
-- `Proxiima.HolderCaps.counterWork`), the series' head row, the group trees of
-- the space the series leaves and the space it is in, then the counters (each
-- space's total before its pairs and blobs), and
-- a note of each space and writer it changed for the commit-time check. It
-- reads the series' final state at commit and changes nothing when the series
-- already counts as it should, so any number of events for one series is one
-- change. `adds` marks an event that can raise holdings: a new version, a
-- restore, a transfer in or a repointed blob.
CREATE OR REPLACE FUNCTION proxiima_core.holder_reconcile_series(series uuid, adds boolean)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    head_space uuid;
    head_writer uuid;
    head_blob uuid;
    head_live boolean;
    stored_space uuid;
    stored_writer uuid;
    stored_blob uuid;
    stored_found boolean;
    want_space uuid;
    want_writer uuid;
    want_blob uuid;
    left_cites bigint;
    charged numeric;
    fresh boolean;
    old_db numeric := 0;
    new_db numeric := 0;
BEGIN
    PERFORM pg_advisory_xact_lock_shared(proxiima_core.holder_regime_lock_key());
    IF NOT proxiima_core.holder_counted() THEN
        RETURN;
    END IF;
    -- Two reconciles of one series run one after the other, on its head row:
    -- the second reads what the first committed.
    PERFORM 1 FROM proxiima_core.memory_head WHERE handle = series FOR NO KEY UPDATE;
    SELECT space_id, writer_id, blob_id INTO stored_space, stored_writer, stored_blob
      FROM proxiima_core.holder_series WHERE handle = series;
    stored_found := FOUND;
    SELECT h.owner_id, m.by, m.blob_id, m.forgotten_at IS NULL
      INTO head_space, head_writer, head_blob, head_live
      FROM proxiima_core.memory_head h
      JOIN proxiima_core.memory_including_forgotten m ON m.t = h.t
     WHERE h.handle = series;
    IF COALESCE(head_live, false) THEN
        want_space := head_space;
        want_writer := head_writer;
        want_blob := head_blob;
    END IF;
    PERFORM proxiima_core.holder_lock_trees(ARRAY[stored_space, want_space]);
    IF adds AND want_space IS NOT NULL THEN
        PERFORM proxiima_core.holder_note(want_space, want_writer, 0, 0, true);
    END IF;
    IF stored_found AND (stored_space, stored_writer, stored_blob)
                        IS NOT DISTINCT FROM (want_space, want_writer, want_blob) THEN
        RETURN;
    ELSIF NOT stored_found AND want_space IS NULL THEN
        RETURN;
    END IF;
    -- A change takes the totals of both spaces before any other counter row,
    -- in id order, so two changes in one space wait on its total and never on
    -- each other's pairs or blobs.
    PERFORM 1 FROM proxiima_core.holder_space_count
     WHERE space_id IN (stored_space, want_space) ORDER BY space_id FOR UPDATE;
    IF stored_found THEN
        DELETE FROM proxiima_core.holder_series WHERE handle = series;
        IF stored_blob IS NOT NULL THEN
            UPDATE proxiima_core.holder_blob SET citations = citations - 1
             WHERE space_id = stored_space AND writer_id = stored_writer AND blob_id = stored_blob
            RETURNING citations, bytes_charged INTO left_cites, charged;
            -- The charge stays while the final state still has a live
            -- citation of the pair whose series reconciles later in this
            -- transaction, so moving a blob's last citation between series
            -- refunds and charges nothing, in either order.
            IF left_cites = 0 AND NOT EXISTS (
                SELECT 1
                  FROM proxiima_core.memory_including_forgotten m
                  JOIN proxiima_core.memory_head h ON h.t = m.t
                 WHERE m.blob_id = stored_blob AND h.owner_id = stored_space
                   AND m.by = stored_writer AND m.forgotten_at IS NULL) THEN
                DELETE FROM proxiima_core.holder_blob
                 WHERE space_id = stored_space AND writer_id = stored_writer AND blob_id = stored_blob;
                old_db := charged;
            END IF;
        END IF;
        PERFORM proxiima_core.holder_count_add(stored_space, stored_writer, -1, -old_db);
        PERFORM proxiima_core.holder_note(stored_space, stored_writer, -1, -old_db, false);
    END IF;
    IF want_space IS NOT NULL THEN
        INSERT INTO proxiima_core.holder_series (handle, space_id, writer_id, blob_id)
        VALUES (series, want_space, want_writer, want_blob);
        IF want_blob IS NOT NULL THEN
            INSERT INTO proxiima_core.holder_blob AS b (space_id, writer_id, blob_id, bytes_charged, citations)
            VALUES (want_space, want_writer, want_blob, proxiima_core.holder_blob_bytes(want_blob), 1)
            ON CONFLICT (space_id, writer_id, blob_id) DO UPDATE
                SET citations = b.citations + 1
            RETURNING xmax = 0, bytes_charged INTO fresh, charged;
            IF fresh THEN
                new_db := charged;
            END IF;
        END IF;
        PERFORM proxiima_core.holder_count_add(want_space, want_writer, 1, new_db);
        PERFORM proxiima_core.holder_note(want_space, want_writer, 1, new_db, false);
    END IF;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.holder_reconcile_series(uuid, boolean) FROM PUBLIC;

-- The trigger of every write that can change what a series counts as. It
-- fires deferred, at commit, so every reconcile sees the transaction's final
-- state. TG_ARGV[0] is 'adds' for an event that can raise holdings and
-- 'settles' for one that cannot, as a forget, an erase or a schema
-- evolution's write; only the first can be refused. An update of the handle
-- reconciles both series. Memory writes need READ COMMITTED: a reconcile
-- must see the caps, counters and memberships that committed while it waited.
CREATE OR REPLACE FUNCTION proxiima_core.holder_reconcile()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
    adds boolean := TG_ARGV[0] = 'adds';
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'a memory write requires a READ COMMITTED transaction'
            USING ERRCODE = 'PX001', CONSTRAINT = 'read_committed_required';
    END IF;
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    PERFORM proxiima_core.holder_reconcile_series(
        CASE TG_OP WHEN 'DELETE' THEN OLD.handle ELSE NEW.handle END, adds);
    IF TG_OP = 'UPDATE' AND OLD.handle IS DISTINCT FROM NEW.handle THEN
        PERFORM proxiima_core.holder_reconcile_series(OLD.handle, adds);
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NULL;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.holder_reconcile() FROM PUBLIC;

-- The check, run once at commit by every write that commits through the
-- engine, after every reconcile of the transaction (the caller has run
-- SET CONSTRAINTS ALL IMMEDIATE): holder_cap_commit_check fires this
-- trigger. It resolves the holder of each space and writer the transaction
-- noted, holds every capped holder it raised in id order, and refuses one
-- when the transaction added something that counts against it, its own
-- changes raised the holder's count, and the holder ends over its cap
-- (`Proxiima.HolderCaps.holderCapRefuses`). It refuses a capped space by the
-- same rule, read from the space's total (`Proxiima.HolderCaps.holderCapRefuses`).
-- A transaction that only forgets or erases, or a schema evolution, is never
-- refused, and a holder or space over a lowered cap, or a holder put over it
-- by a departure, can still shrink.
CREATE OR REPLACE FUNCTION proxiima_core.holder_cap_commit_check()
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    -- No row matches: the statement is what fires the check, as a trigger the
    -- runtime role needs no grant for.
    PERFORM set_config('app.proxiima_holder_commit', 'on', true);
    UPDATE proxiima_core.holder_cap SET memories = memories WHERE false;
    PERFORM set_config('app.proxiima_holder_commit', '', true);
END;
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.holder_cap_check()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
    raised record;
    cap proxiima_core.holder_cap;
    held_memories bigint;
    held_bytes numeric;
BEGIN
    IF COALESCE(current_setting('app.proxiima_holder_spaces', true), '') = '' THEN
        RETURN NULL;
    END IF;
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    PERFORM proxiima_core.holder_lock(ARRAY(SELECT r.holder FROM proxiima_core.holder_raised() r));
    FOR raised IN SELECT * FROM proxiima_core.holder_raised() r WHERE r.added ORDER BY r.holder LOOP
        SELECT * INTO cap FROM proxiima_core.holder_cap WHERE holder_id = raised.holder;
        SELECT h.memories, h.cited_bytes INTO held_memories, held_bytes
          FROM proxiima_core.holder_held(raised.holder) h;
        IF raised.memories > 0 AND held_memories > cap.memories THEN
            RAISE EXCEPTION 'holder holds % live memories, over its cap of %', held_memories, cap.memories
                USING ERRCODE = 'PX001', CONSTRAINT = 'holder_cap_memories';
        END IF;
        IF raised.cited_bytes > 0 AND held_bytes > cap.cited_bytes THEN
            RAISE EXCEPTION 'holder''s memories cite % bytes, over its cap of %', held_bytes, cap.cited_bytes
                USING ERRCODE = 'PX001', CONSTRAINT = 'holder_cap_cited_bytes';
        END IF;
    END LOOP;
    -- A capped space this transaction added to and raised: its total row is
    -- the transaction's own since its counters changed it, so no concurrent
    -- write moves it before the commit (`Proxiima.HolderCaps.holderCapRefuses`).
    -- The refusal names no count and no cap: a writer may not read the
    -- whole space.
    IF EXISTS (
        SELECT 1
          FROM (SELECT n.space_id FROM proxiima_core.holder_notes() n
                 GROUP BY n.space_id
                HAVING bool_or(n.added) AND sum(n.memories) > 0) r
          JOIN proxiima_core.space_cap c ON c.space_id = r.space_id
          JOIN proxiima_core.holder_space_count t ON t.space_id = r.space_id
         WHERE t.memories > c.memories) THEN
        RAISE EXCEPTION 'the space holds the live memories its cap allows'
            USING ERRCODE = 'PX001', CONSTRAINT = 'space_cap_memories';
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NULL;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.holder_cap_check() FROM PUBLIC;

-- An erase's hold, from the first statement of the erase: the cap regime
-- shared and the space's group tree shared, as the erase's commit-time
-- reconciles will take them, so a cap being set or a change of roles waits
-- for the erase, or fails it, before it does anything outside the database.
-- An erase only settles, so its check holds no holder. The locks are taken by
-- a definer trigger fired as `holder_cap_commit_check` fires its own, because
-- the erase's caller may not read the cap table through the policies.
CREATE OR REPLACE FUNCTION proxiima_core.holder_hold(space uuid)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
BEGIN
    PERFORM set_config('app.proxiima_holder_hold', space::text, true);
    UPDATE proxiima_core.holder_cap SET memories = memories WHERE false;
    PERFORM set_config('app.proxiima_holder_hold', '', true);
END;
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.holder_hold_locks()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
    space uuid := current_setting('app.proxiima_holder_hold', true)::uuid;
BEGIN
    PERFORM pg_advisory_xact_lock_shared(proxiima_core.holder_regime_lock_key());
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    IF proxiima_core.holder_counted() THEN
        PERFORM proxiima_core.holder_lock_trees(ARRAY[space]);
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NULL;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.holder_hold_locks() FROM PUBLIC;

-- Size again each counted citation of `blobs`, whose uploads a schema
-- evolution moved, and carry the difference to the counters and the notes, so
-- the counters agree with a recount, which sizes a blob by its uploads now.
-- The evolution calls it in its own transaction, as the table owner.
CREATE OR REPLACE FUNCTION proxiima_core.holder_recharge_blobs(blobs uuid[])
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
    cited record;
    sized numeric;
BEGIN
    PERFORM pg_advisory_xact_lock_shared(proxiima_core.holder_regime_lock_key());
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    IF proxiima_core.holder_counted() THEN
        PERFORM proxiima_core.holder_lock_trees(ARRAY(
            SELECT DISTINCT b.space_id FROM proxiima_core.holder_blob b WHERE b.blob_id = ANY (blobs)));
        PERFORM 1 FROM proxiima_core.holder_space_count
         WHERE space_id IN (SELECT b.space_id FROM proxiima_core.holder_blob b WHERE b.blob_id = ANY (blobs))
         ORDER BY space_id FOR UPDATE;
        FOR cited IN
            SELECT b.space_id, b.writer_id, b.blob_id, b.bytes_charged
              FROM proxiima_core.holder_blob b
             WHERE b.blob_id = ANY (blobs)
             ORDER BY b.space_id, b.writer_id, b.blob_id
               FOR UPDATE
        LOOP
            sized := proxiima_core.holder_blob_bytes(cited.blob_id);
            IF sized <> cited.bytes_charged THEN
                UPDATE proxiima_core.holder_blob SET bytes_charged = sized
                 WHERE space_id = cited.space_id AND writer_id = cited.writer_id AND blob_id = cited.blob_id;
                PERFORM proxiima_core.holder_count_add(cited.space_id, cited.writer_id, 0, sized - cited.bytes_charged);
                PERFORM proxiima_core.holder_note(cited.space_id, cited.writer_id, 0, sized - cited.bytes_charged, false);
            END IF;
        END LOOP;
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.holder_recharge_blobs(uuid[]) FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.memory_head_t_only()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    IF proxiima_core.schema_evolution_mapping_matches('memory', OLD.t, NEW.t, OLD.schema_id, NEW.schema_id, OLD.owner_id)
       AND proxiima_core.schema_evolution_head_permits('memory', OLD.t, NEW.t, OLD.handle, NEW.handle) THEN
        IF NEW.handle IS DISTINCT FROM OLD.handle OR NEW.kind IS DISTINCT FROM OLD.kind
           OR NEW.owner_id IS DISTINCT FROM OLD.owner_id
           OR NEW.authority_generation < OLD.authority_generation
           OR NEW.publication_sequence < OLD.publication_sequence
        THEN
            RAISE EXCEPTION 'schema evolution may not alter memory head identity or reduce generations'
                USING ERRCODE = 'PX002';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.owner_id IS DISTINCT FROM OLD.owner_id THEN
        NEW.authority_generation := OLD.authority_generation + 1;
    END IF;
    IF NEW.handle IS DISTINCT FROM OLD.handle
       OR NEW.kind IS DISTINCT FROM OLD.kind
       OR NEW.schema_id IS DISTINCT FROM OLD.schema_id
       OR (NEW.owner_id IS NOT DISTINCT FROM OLD.owner_id
           AND NEW.authority_generation IS DISTINCT FROM OLD.authority_generation) THEN
        RAISE EXCEPTION 'memory_head is frozen except t, owner_id and authority_generation'
            USING ERRCODE = 'PX002';
    END IF;
    IF NEW.publication_sequence < OLD.publication_sequence THEN
        RAISE EXCEPTION 'memory_head.publication_sequence never decreases'
            USING ERRCODE = 'PX002';
    END IF;
    RETURN NEW;
END;
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.memory_owner_or_append_only()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    IF proxiima_core.schema_evolution_mapping_matches('memory', OLD.t, NEW.t, OLD.schema_id, NEW.schema_id, OLD.owner_id)
       AND proxiima_core.schema_evolution_head_permits('memory', OLD.t, NEW.t, OLD.handle, NEW.handle) THEN
        IF NEW.t IS DISTINCT FROM OLD.t OR NEW.kind IS DISTINCT FROM OLD.kind
           OR NEW.owner_id IS DISTINCT FROM OLD.owner_id OR NEW."by" IS DISTINCT FROM OLD."by"
           OR NEW.via IS DISTINCT FROM OLD.via OR NEW.occurred_at IS DISTINCT FROM OLD.occurred_at
        THEN
            RAISE EXCEPTION 'schema evolution may not alter memory identity, ownership, writer, or occurrence'
                USING ERRCODE = 'PX002';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.handle IS DISTINCT FROM OLD.handle
       OR NEW.t IS DISTINCT FROM OLD.t
       OR NEW.kind IS DISTINCT FROM OLD.kind
       OR NEW."by" IS DISTINCT FROM OLD."by"
       OR NEW.via IS DISTINCT FROM OLD.via
       OR NEW.schema_id IS DISTINCT FROM OLD.schema_id
       OR NEW.source_id IS DISTINCT FROM OLD.source_id
       OR NEW.ingest_key IS DISTINCT FROM OLD.ingest_key
       OR NEW.origins IS DISTINCT FROM OLD.origins OR NEW.refs IS DISTINCT FROM OLD.refs
       OR NEW.goal_refs IS DISTINCT FROM OLD.goal_refs OR NEW.guided_by IS DISTINCT FROM OLD.guided_by
       OR NEW.reads IS DISTINCT FROM OLD.reads
       OR NEW.forked_from IS DISTINCT FROM OLD.forked_from
       OR NEW.occurred_at IS DISTINCT FROM OLD.occurred_at
       OR NEW.sidecar_tables IS DISTINCT FROM OLD.sidecar_tables THEN
        RAISE EXCEPTION 'append-only: % does not accept UPDATE', TG_TABLE_NAME
            USING ERRCODE = 'PX002';
    END IF;
    IF NEW.blob_id IS DISTINCT FROM OLD.blob_id
       AND NOT EXISTS (
               SELECT 1
                 FROM proxiima_core.blob old_blob
                 JOIN proxiima_core.blob new_blob
                   ON new_blob.schema_id = old_blob.schema_id
                  AND new_blob.content_hash = old_blob.content_hash
                WHERE old_blob.blob_id = OLD.blob_id
                  AND new_blob.blob_id = NEW.blob_id
           ) THEN
        RAISE EXCEPTION
            'append-only: %.blob_id may only be repointed at a blob row naming the same '
            'schema_id and content_hash', TG_TABLE_NAME
            USING ERRCODE = 'PX002';
    END IF;
    IF NEW.content_id IS DISTINCT FROM OLD.content_id
       AND NOT EXISTS (
               SELECT 1
                 FROM proxiima_core.content old_content
                 JOIN proxiima_core.content new_content
                   ON new_content.schema_id = old_content.schema_id
                  AND new_content.content_hash = old_content.content_hash
                WHERE old_content.content_id = OLD.content_id
                  AND new_content.content_id = NEW.content_id
           ) THEN
        RAISE EXCEPTION
            'append-only: %.content_id may only be repointed at a content row naming the same '
            'schema_id and content_hash', TG_TABLE_NAME
            USING ERRCODE = 'PX002';
    END IF;
    RETURN NEW;
END;
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.memory_pin_kinds(field text, source proxiima_core.memory_kind)
 RETURNS text[]
 LANGUAGE sql
 IMMUTABLE
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT CASE field
        WHEN 'origins' THEN CASE source
            WHEN 'fact' THEN ARRAY[]::text[]
            WHEN 'abstraction' THEN ARRAY['fact', 'abstraction']
            WHEN 'perspective' THEN ARRAY['abstraction']
        END
        WHEN 'refs' THEN CASE source
            WHEN 'fact' THEN ARRAY['fact', 'abstraction', 'perspective']
            WHEN 'abstraction' THEN ARRAY['fact', 'abstraction', 'perspective']
            WHEN 'perspective' THEN ARRAY['fact', 'abstraction', 'perspective']
        END
        WHEN 'goal_refs' THEN CASE source
            WHEN 'fact' THEN ARRAY['goal']
            WHEN 'abstraction' THEN ARRAY['goal']
            WHEN 'perspective' THEN ARRAY['goal']
        END
        WHEN 'guided_by' THEN CASE source
            WHEN 'fact' THEN ARRAY[]::text[]
            WHEN 'abstraction' THEN ARRAY[]::text[]
            WHEN 'perspective' THEN ARRAY['goal']
        END
        WHEN 'reads' THEN CASE source
            WHEN 'fact' THEN ARRAY['fact', 'abstraction', 'perspective']
            WHEN 'abstraction' THEN ARRAY['fact', 'abstraction', 'perspective']
            WHEN 'perspective' THEN ARRAY['fact', 'abstraction', 'perspective']
        END
        WHEN 'forked_from' THEN CASE source
            WHEN 'fact' THEN ARRAY['fact', 'abstraction', 'perspective']
            WHEN 'abstraction' THEN ARRAY['fact', 'abstraction', 'perspective']
            WHEN 'perspective' THEN ARRAY['fact', 'abstraction', 'perspective']
        END
    END
$function$;

-- `Proxiima.Identity.admissionIdAvailable`.
CREATE OR REPLACE FUNCTION proxiima_core.memory_pin_checks()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
    pin uuid;
    pin_handle uuid;
    pin_targets uuid[] := ARRAY[NEW.t] || NEW.origins || NEW.refs || NEW.goal_refs || NEW.guided_by
                          || NEW.reads;
    memory_pins uuid[] := NEW.origins || NEW.refs || NEW.reads;
    goal_pins uuid[] := NEW.goal_refs || NEW.guided_by;
    grounding_pins uuid[] := NEW.origins || NEW.refs;
    origin_kinds text[] := proxiima_core.memory_pin_kinds('origins', NEW.kind);
    pin_lock_mode text := current_setting('proxiima_core.pin_lock_mode', true);
    pin_lock_count integer;
    kept_origins uuid[] := '{}';
    kept_refs uuid[] := '{}';
    kept_reads uuid[] := '{}';
    kept_forked_from uuid;
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    -- `Proxiima.Goals.changeFactRead`: only the original row, rewritten in
    -- place, keeps a pin it already held, in the field that held it.
    IF TG_OP = 'UPDATE' THEN
        kept_origins := OLD.origins;
        kept_refs := OLD.refs;
        kept_reads := OLD.reads;
        kept_forked_from := OLD.forked_from;
    END IF;
    -- Until decided, the setting counts the target locks this transaction
    -- asked for here. Past 256, one pg_locks read decides the rest of the
    -- transaction; it scans the whole lock table, so a small write never pays
    -- it. 'coarse': memory and goal are both held in SHARE ROW
    -- EXCLUSIVE or stronger, which excludes every writer a target lock waits
    -- for. Anything else is 'fine'.
    IF pin_lock_mode IS DISTINCT FROM 'coarse'
       AND pin_lock_mode IS DISTINCT FROM 'fine'
    THEN
        pin_lock_count := COALESCE(
            substring(pin_lock_mode FROM '^[0-9]{1,6}$')::integer, 0
        ) + cardinality(pin_targets);
        IF pin_lock_count <= 256 THEN
            pin_lock_mode := pin_lock_count::text;
        ELSE
            SELECT CASE WHEN count(DISTINCT l.relation) = 2 THEN 'coarse' ELSE 'fine' END
              INTO pin_lock_mode
              FROM pg_catalog.pg_locks l
             WHERE l.locktype = 'relation'
               AND l.pid = pg_catalog.pg_backend_pid()
               AND l.granted
               AND l.mode IN ('ShareRowExclusiveLock', 'ExclusiveLock', 'AccessExclusiveLock')
               AND l.relation IN ('proxiima_core.memory'::regclass,
                                  'proxiima_core.goal'::regclass);
        END IF;
        PERFORM set_config('proxiima_core.pin_lock_mode', pin_lock_mode, true);
    END IF;
    -- Take the table locks again instead of trusting the setting: held, this
    -- is a local no-op; a setting bound without them acquires them before any
    -- check below reads.
    IF pin_lock_mode = 'coarse' THEN
        LOCK TABLE proxiima_core.memory, proxiima_core.goal
            IN SHARE ROW EXCLUSIVE MODE;
    ELSIF TG_OP = 'INSERT' AND NEW.kind = 'fact' AND pin_targets = ARRAY[NEW.t]
          AND NEW.forked_from IS NULL
    THEN
        -- A new Fact that pins nothing locks only its own `t`. Taken without
        -- waiting, the version lock is held before any lock an owner fence
        -- orders after it, so no wait can close a cycle. Held, no other
        -- transaction holds it: every row at this `t`, Goal or erased
        -- target is committed, and the checks below, each with its own
        -- snapshot, see it (an existing Memory row is refused by
        -- `memory_t_key`). Contended, the ordinary path takes the owner
        -- fences first.
        IF NOT pg_try_advisory_xact_lock(
            hashtextextended('proxiima-forget:' || NEW.t::text, 0)
        ) THEN
            PERFORM proxiima_core.lock_pin_targets(pin_targets);
        END IF;
    ELSE
        PERFORM proxiima_core.lock_pin_targets(pin_targets);
    END IF;

    IF memory_pins <> '{}' THEN
        PERFORM 1
          FROM proxiima_core.memory
         WHERE t = ANY (memory_pins)
         ORDER BY t
         FOR SHARE;
    END IF;
    IF goal_pins <> '{}' THEN
        PERFORM 1
          FROM proxiima_core.goal
         WHERE t = ANY (goal_pins)
         ORDER BY t
         FOR SHARE;
    END IF;

    IF EXISTS (SELECT 1 FROM proxiima_core.goal WHERE t = NEW.t)
       OR EXISTS (SELECT 1 FROM proxiima_core.erased_pin_target WHERE t = NEW.t)
    THEN
        RAISE EXCEPTION 'memory t % is already a Goal or erased target', NEW.t
            USING ERRCODE = 'PX001', CONSTRAINT = 'version_taken';
    END IF;

    IF NEW.kind = 'fact' AND pin_targets = ARRAY[NEW.t] AND NEW.forked_from IS NULL THEN
        PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
        RETURN NEW;
    END IF;

    -- Goal references never provide F/A/P grounding.
    IF NEW.kind <> 'fact'
       AND NOT proxiima_core.pins_have_grounding_support(
             grounding_pins, NULL, NULL
           )
       AND NOT EXISTS (
           SELECT 1 FROM unnest(grounding_pins) p(id)
           JOIN proxiima_core.erased_pin_target e ON e.t=p.id AND e.kind<>'goal'
           WHERE proxiima_core.schema_evolution_existing_pin_permits('memory', NEW.t, p.id)
       )
       AND NOT EXISTS (
           SELECT 1 FROM unnest(grounding_pins) p(id)
           WHERE proxiima_core.import_endpoint_permits(previous_scope, NEW.t, p.id)
       )
    THEN
        RAISE EXCEPTION 'non-fact must pin a memory'
            USING ERRCODE = 'PX001', CONSTRAINT = 'derived_memory_pins_nothing';
    END IF;

    IF pin_targets = ARRAY[NEW.t] AND NEW.forked_from IS NULL THEN
        PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
        RETURN NEW;
    END IF;

    -- Ordinary admissions need live origins. Migration may retain a captured
    -- historical origin, whose witness kind is checked below.
    SELECT p.id INTO pin
      FROM unnest(NEW.origins) AS p(id)
      LEFT JOIN proxiima_core.memory_including_forgotten m ON m.t = p.id
     WHERE m.t IS NULL
       AND NOT proxiima_core.schema_evolution_existing_pin_permits('memory', NEW.t, p.id)
       AND NOT proxiima_core.import_endpoint_permits(previous_scope, NEW.t, p.id)
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'origin pin % does not exist as a Memory', pin
            USING ERRCODE = 'PX001', CONSTRAINT = 'origin_pin_missing';
    END IF;

    -- `refs` carries only Memory targets after the 0004 split.
    SELECT p.id INTO pin
      FROM unnest(NEW.refs) AS p(id)
      LEFT JOIN proxiima_core.memory_including_forgotten m ON m.t = p.id
     WHERE m.t IS NULL
       AND NOT proxiima_core.schema_evolution_existing_pin_permits('memory', NEW.t, p.id)
       AND NOT proxiima_core.import_endpoint_permits(previous_scope, NEW.t, p.id)
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'reference pin % does not exist as a Memory', pin
            USING ERRCODE = 'PX001', CONSTRAINT = 'reference_pin_missing';
    END IF;

    -- `reads` (#677) carries only Memory targets: the memories the host
    -- certified the writing session read. Context, never grounding.
    SELECT p.id INTO pin
      FROM unnest(NEW.reads) AS p(id)
      LEFT JOIN proxiima_core.memory_including_forgotten m ON m.t = p.id
     WHERE m.t IS NULL
       AND p.id <> ALL (kept_reads)
       AND NOT proxiima_core.import_endpoint_permits(previous_scope, NEW.t, p.id)
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'read pin % does not exist as a Memory', pin
            USING ERRCODE = 'PX001', CONSTRAINT = 'read_pin_missing';
    END IF;

    -- `Proxiima.Goals.changeFactRead`: a goal-change Fact is no pin target. A
    -- certified read of one is left out before the row is stored; a declared
    -- origin, reference or fork anchor is refused. Only the original row,
    -- rewritten in place, keeps a pin it already held in the same field.
    IF TG_WHEN = 'BEFORE' THEN
        NEW.reads := ARRAY(
            SELECT p.id
              FROM unnest(NEW.reads) WITH ORDINALITY AS p(id, at)
             WHERE NOT EXISTS (
                 SELECT 1 FROM proxiima_core.memory_including_forgotten m
                  WHERE m.t = p.id AND m.schema_id = 'core/goal-change-v1')
             ORDER BY p.at
        );
    END IF;
    SELECT p.id INTO pin
      FROM (SELECT o.id FROM unnest(NEW.origins) AS o(id) WHERE o.id <> ALL (kept_origins)
            UNION ALL
            SELECT r.id FROM unnest(NEW.refs) AS r(id) WHERE r.id <> ALL (kept_refs)
            UNION ALL
            SELECT r.id FROM unnest(NEW.reads) AS r(id) WHERE r.id <> ALL (kept_reads)
            UNION ALL
            SELECT NEW.forked_from WHERE NEW.forked_from IS DISTINCT FROM kept_forked_from
           ) AS p(id)
      JOIN proxiima_core.memory_including_forgotten m ON m.t = p.id
     WHERE m.schema_id = 'core/goal-change-v1'
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'pin % names a goal-change Fact, which is no pin target', pin
            USING ERRCODE = 'PX001', CONSTRAINT = 'goal_change_pinned';
    END IF;

    -- `goal_refs` carries only Goal targets.
    SELECT p.id INTO pin
      FROM unnest(NEW.goal_refs) AS p(id)
      LEFT JOIN proxiima_core.goal g ON g.t = p.id
     WHERE g.t IS NULL
       AND NOT proxiima_core.schema_evolution_existing_pin_permits('memory', NEW.t, p.id)
       AND NOT proxiima_core.import_endpoint_permits(previous_scope, NEW.t, p.id)
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'goal reference pin % does not exist as a Goal', pin
            USING ERRCODE = 'PX001', CONSTRAINT = 'goal_reference_pin_missing';
    END IF;

    SELECT p.id INTO pin
      FROM unnest(NEW.guided_by) AS p(id)
      LEFT JOIN proxiima_core.goal g ON g.t = p.id
     WHERE g.t IS NULL
       AND NOT proxiima_core.schema_evolution_existing_pin_permits('memory', NEW.t, p.id)
       AND NOT proxiima_core.import_endpoint_permits(previous_scope, NEW.t, p.id)
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'guided_by pin % does not exist as a Goal', pin
            USING ERRCODE = 'PX001', CONSTRAINT = 'guided_by_pin_missing';
    END IF;
    IF NEW.guided_by <> '{}'
       AND cardinality(proxiima_core.memory_pin_kinds('guided_by', NEW.kind)) = 0
    THEN
        RAISE EXCEPTION 'only Perspectives may declare guided_by'
            USING ERRCODE = 'PX001', CONSTRAINT = 'guided_by_not_perspective';
    END IF;
    IF EXISTS (
        SELECT 1
          FROM unnest(NEW.guided_by) AS p(id)
          JOIN proxiima_core.goal g ON g.t = p.id
         WHERE g.owner_id <> NEW.owner_id
    ) THEN
        RAISE EXCEPTION 'guided_by target owner differs from Perspective owner'
            USING ERRCODE = 'PX002';
    END IF;

    SELECT m.handle INTO pin_handle
      FROM proxiima_core.memory_including_forgotten m
      JOIN proxiima_core.closed_handle c ON c.handle = m.handle
     WHERE (m.t = ANY (NEW.origins || NEW.refs)
            AND NOT proxiima_core.schema_evolution_existing_pin_permits('memory', NEW.t, m.t))
        OR (m.t = ANY (NEW.reads) AND m.t <> ALL (kept_reads))
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'closed_handle: no new pin to %', pin_handle
            USING ERRCODE = 'PX001', CONSTRAINT = 'closed_handle';
    END IF;

    -- Origins carry only the kinds `memory_pin_kinds` admits for this row's
    -- kind, live or, under schema evolution, as the erased witness of one.
    IF EXISTS (
        SELECT 1
          FROM unnest(NEW.origins) AS o(id)
         WHERE NOT EXISTS (
                   SELECT 1 FROM proxiima_core.memory_including_forgotten m
                    WHERE m.t = o.id AND m.kind::text = ANY (origin_kinds)
                   UNION ALL
                   SELECT 1 FROM proxiima_core.erased_pin_target e
                    WHERE e.t=o.id AND e.kind::text = ANY (origin_kinds)
                      AND proxiima_core.schema_evolution_existing_pin_permits('memory', NEW.t, o.id)
                   UNION ALL
                   SELECT 1 WHERE proxiima_core.import_endpoint_permits(previous_scope, NEW.t, o.id)
               )
    ) THEN
        RAISE EXCEPTION '% origins must be %', NEW.kind,
            CASE WHEN origin_kinds = '{}' THEN 'absent'
                 ELSE array_to_string(origin_kinds, ' or ') || ' t' END
            USING ERRCODE = 'PX001', CONSTRAINT = 'origin_kind_not_admitted';
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NEW;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.memory_pin_checks() FROM PUBLIC;

-- Owner-RLS functions

CREATE OR REPLACE FUNCTION proxiima_core.owner_group_kind_guard()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
    existing_kind proxiima_core.owner_kind;
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    -- A removed owner is registered as no kind again
    -- (`Proxiima.ErasureExport.removedOwnerOrder`).
    PERFORM proxiima_core.refuse_removed_owners(ARRAY[NEW.owner_id]);
    -- Personal registration is the first-seen path of every write. A
    -- registered id changes nothing and takes no lock, so a write of a known
    -- owner adds none. A first registration takes the id's membership tree
    -- lock, which an erase holds from its admission read to its commit, so a
    -- person registered while an erase runs commits after it
    -- (`Proxiima.SchemaEvolution.eraseFenceOrder`).
    IF NEW.kind = 'personal' THEN
        IF NOT EXISTS (SELECT 1 FROM proxiima_core.owners WHERE owner_id = NEW.owner_id) THEN
            PERFORM proxiima_core.lock_group_tree(NEW.owner_id);
        END IF;
        PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
        RETURN NEW;
    END IF;
    IF NEW.kind = 'group' THEN
        PERFORM proxiima_core.lock_group_tree(NEW.owner_id);
    END IF;
    PERFORM pg_advisory_xact_lock(
        hashtextextended('proxiima-owner-kind:' || NEW.owner_id::text, 0));
    SELECT kind INTO existing_kind
      FROM proxiima_core.owners
     WHERE owner_id = NEW.owner_id;
    IF FOUND THEN
        -- Registration is idempotent.  The owners immutability trigger owns
        -- UPDATE rejection; INSERT ... ON CONFLICT DO NOTHING must be able
        -- to propose either kind without changing an existing registration.
        PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
        RETURN NEW;
    END IF;
    IF NEW.kind = 'group' AND EXISTS (
        SELECT 1 FROM proxiima_core.group_memberships WHERE member_user_id = NEW.owner_id
    ) THEN
        RAISE EXCEPTION 'owner % cannot become a group while it has person memberships', NEW.owner_id
            USING ERRCODE = 'PX001', CONSTRAINT = 'owner_has_person_memberships';
    END IF;
    IF NEW.kind = 'personal' AND EXISTS (
        SELECT 1 FROM proxiima_core.group_edges WHERE child_group_id = NEW.owner_id
    ) THEN
        RAISE EXCEPTION 'owner % cannot become a person while it is a group member', NEW.owner_id
            USING ERRCODE = 'PX002';
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.owner_group_kind_guard() FROM PUBLIC;

-- Resolve one declared memory key from its catalog FK, independently of
-- owner mode. Ambiguous keys are refused before generating a policy.
CREATE OR REPLACE FUNCTION proxiima_core.owner_rls_memory_key(caller text, target_schema text, target_table text)
RETURNS text LANGUAGE plpgsql SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    rel_oid oid := format('%I.%I',target_schema,target_table)::regclass;
    memory_key text;
    memory_keys integer;
    memory_on_key boolean;
BEGIN
            SELECT child_att.attname, count(*) OVER (),
                   COALESCE(con.conkey[1] = pk.conkey[1], false)
              INTO memory_key, memory_keys, memory_on_key
              FROM pg_constraint AS con
              JOIN pg_attribute AS child_att ON child_att.attrelid = con.conrelid AND child_att.attnum = con.conkey[1]
              LEFT JOIN pg_constraint AS pk ON pk.conrelid = con.conrelid AND pk.contype = 'p'
             WHERE con.conrelid = rel_oid AND con.contype = 'f'
               AND con.confrelid = 'proxiima_core.memory'::regclass
               AND array_length(con.conkey, 1) = 1
             ORDER BY COALESCE(con.conkey[1] = pk.conkey[1], false) DESC, con.oid
             LIMIT 1;
            IF memory_key IS NOT NULL AND NOT memory_on_key
               AND (memory_keys > 1 OR (memory_key <> 't' AND EXISTS (
                    SELECT 1 FROM pg_attribute
                     WHERE attrelid = rel_oid AND attname = 't' AND attnum > 0 AND NOT attisdropped)))
            THEN
                RAISE EXCEPTION '%: %.% has % foreign key(s) to proxiima_core.memory, none on its leading primary-key column, beside a t column or each other; its memory is ambiguous',
                    caller, target_schema, target_table, memory_keys
                    USING ERRCODE = 'PX002';
            END IF;
    RETURN COALESCE(memory_key,'t');
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.owner_rls_memory_key(text,text,text) FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.owner_rls_apply_class(caller text, class_label text, target_schema text, target_table text, class proxiima_core.owner_rls_class, owner_column text)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    read_expr text;
    write_expr text;
BEGIN
    SELECT predicates.read_expr, predicates.write_expr
      INTO read_expr, write_expr
      FROM proxiima_core.owner_rls_class_predicates(
          caller, class_label, target_schema, target_table, class, owner_column
      ) AS predicates;
    PERFORM proxiima_core.owner_rls_apply_policies(target_schema, target_table, read_expr, write_expr);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.owner_rls_apply_class(caller text, class_label text, target_schema text, target_table text, class proxiima_core.owner_rls_class, owner_column text) FROM PUBLIC;

-- Apply a class to a table outside proxiima_core and record it, so a recorded
-- table always has the policies of its record. The only writer of
-- owner_rls_table.
CREATE OR REPLACE FUNCTION proxiima_core.owner_rls_install_class(caller text, class_label text, target_schema text, target_table text, class proxiima_core.owner_rls_class, owner_column text)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM proxiima_core.owner_rls_apply_class(
        caller, class_label, target_schema, target_table, class, owner_column);
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    INSERT INTO proxiima_core.owner_rls_table (schema_name, table_name, class, owner_column)
    VALUES (target_schema, target_table, class, owner_column)
    ON CONFLICT (schema_name, table_name) DO UPDATE
        SET class = EXCLUDED.class, owner_column = EXCLUDED.owner_column;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.owner_rls_install_class(caller text, class_label text, target_schema text, target_table text, class proxiima_core.owner_rls_class, owner_column text) FROM PUBLIC;

-- The three owner policies of a relation as the catalog holds them, in one
-- deterministic text: the only rendering that owner_rls_apply_policies records
-- and boot compares.
CREATE OR REPLACE FUNCTION proxiima_core.owner_rls_policy_text(rel oid)
 RETURNS text
 LANGUAGE sql STABLE
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT COALESCE(jsonb_agg(jsonb_build_object(
               'name', p.polname,
               'command', p.polcmd,
               'permissive', p.polpermissive,
               'roles', (SELECT COALESCE(jsonb_agg(CASE WHEN r.oid = 0 THEN 'public' ELSE pg_get_userbyid(r.oid) END
                                                   ORDER BY r.ord), '[]'::jsonb)
                           FROM unnest(p.polroles) WITH ORDINALITY AS r(oid, ord)),
               'using', pg_get_expr(p.polqual, p.polrelid),
               'check', pg_get_expr(p.polwithcheck, p.polrelid)
           ) ORDER BY p.polname), '[]'::jsonb)::text
      FROM pg_policy AS p
     WHERE p.polrelid = rel
       AND p.polname IN ('proxiima_owner_read', 'proxiima_owner_write', 'proxiima_platform')
$function$;
REVOKE ALL ON FUNCTION proxiima_core.owner_rls_policy_text(rel oid) FROM PUBLIC;

-- The three owner-RLS policies of one table from its read and write
-- predicates, with ENABLE and FORCE: the one place they are created.
DROP FUNCTION IF EXISTS proxiima_core.owner_rls_apply_policies(text, text, text, text);
CREATE OR REPLACE FUNCTION proxiima_core.owner_rls_apply_policies(
    target_schema text, target_table text, read_expr text, write_expr text, check_expr text DEFAULT NULL)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    rel regclass := format('%I.%I', target_schema, target_table)::regclass;
    rel_owner name;
    secured boolean;
    statements text[];
    ddl text;
    fingerprint text;
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    SELECT pg_get_userbyid(relowner), relrowsecurity AND relforcerowsecurity
      INTO rel_owner, secured FROM pg_class WHERE oid = rel;

    -- PostgreSQL deparses expressions differently from the input SQL. Keep
    -- the input fingerprint on the policy and the boot record in catalog form.
    statements := ARRAY[
        format('CREATE POLICY proxiima_owner_read ON %I.%I FOR SELECT TO PUBLIC USING (%s)', target_schema, target_table, read_expr),
        format('CREATE POLICY proxiima_owner_write ON %I.%I FOR ALL TO PUBLIC USING (%s) WITH CHECK (%s)', target_schema, target_table, write_expr, COALESCE(check_expr, write_expr)),
        format('CREATE POLICY proxiima_platform ON %I.%I FOR ALL TO %I USING (current_setting(''app.proxiima_scope'', true) = ''platform'') WITH CHECK (current_setting(''app.proxiima_scope'', true) = ''platform'')', target_schema, target_table, rel_owner)
    ];
    fingerprint := encode(sha256(convert_to(to_json(statements)::text, 'UTF8')), 'hex');

    PERFORM set_config('app.proxiima_scope', 'platform', true);
    IF secured AND EXISTS (
        SELECT 1 FROM pg_policy p
        JOIN proxiima_core.owner_rls_installed i
          ON i.schema_name = target_schema AND i.table_name = target_table
        WHERE p.polrelid = rel AND p.polname = 'proxiima_platform'
          AND obj_description(p.oid, 'pg_policy') = fingerprint
          AND i.policies = proxiima_core.owner_rls_policy_text(rel)
    ) THEN
        PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
        RETURN;
    END IF;

    EXECUTE format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY', rel);
    EXECUTE format('ALTER TABLE %s FORCE ROW LEVEL SECURITY', rel);
    EXECUTE format('DROP POLICY IF EXISTS proxiima_owner_read ON %s', rel);
    EXECUTE format('DROP POLICY IF EXISTS proxiima_owner_write ON %s', rel);
    EXECUTE format('DROP POLICY IF EXISTS proxiima_platform ON %s', rel);
    FOREACH ddl IN ARRAY statements LOOP
        EXECUTE ddl;
    END LOOP;
    EXECUTE format('COMMENT ON POLICY proxiima_platform ON %s IS %L', rel, fingerprint);

    INSERT INTO proxiima_core.owner_rls_installed (schema_name, table_name, policies)
    VALUES (target_schema, target_table, proxiima_core.owner_rls_policy_text(rel))
    ON CONFLICT (schema_name, table_name) DO UPDATE SET policies = EXCLUDED.policies;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.owner_rls_apply_policies(target_schema text, target_table text, read_expr text, write_expr text, check_expr text) FROM PUBLIC;

-- `Proxiima.Goals.motivationDeclaration`.
CREATE OR REPLACE FUNCTION proxiima_core.sync_goal_motivation_index()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    DELETE FROM proxiima_core.goal_motivation_index WHERE goal_t = NEW.t;
    INSERT INTO proxiima_core.goal_motivation_index (goal_t, perspective_t, owner_id)
    SELECT NEW.t, p.id, NEW.owner_id
      FROM unnest(NEW.motivated_by) AS p(id);
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.sync_goal_motivation_index() FROM PUBLIC;

-- The search row of a Goal version: its title and text under the database's own
-- configuration, joined as `projection.rs` joins a memory's fields. A forgotten
-- version has none, and a restore writes it again.
CREATE OR REPLACE FUNCTION proxiima_core.sync_goal_projection()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    IF NEW.forgotten_at IS NOT NULL THEN
        DELETE FROM proxiima_core.goal_projection WHERE memory_id = NEW.t;
    ELSE
        INSERT INTO proxiima_core.goal_projection (memory_id, schema_id, owner_id, search_tsv)
        VALUES (NEW.t, NEW.schema_id, NEW.owner_id,
                proxiima_core.lexical_tsv(proxiima_core.lexical_config(),
                    proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(NEW.title, ''), NULLIF(NEW.text, '')])))
        ON CONFLICT (memory_id) DO UPDATE
           SET schema_id = EXCLUDED.schema_id, search_tsv = EXCLUDED.search_tsv,
               lexical_language = EXCLUDED.lexical_language;
    END IF;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.sync_goal_projection() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.is_reader_policy(p pg_catalog.pg_policy, reader regrole)
 RETURNS boolean
 LANGUAGE sql STABLE
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT p.polcmd = 'r' AND p.polpermissive AND p.polroles = ARRAY[reader::oid]
       AND pg_get_expr(p.polqual, p.polrelid) IS NOT DISTINCT FROM 'true'
       AND p.polwithcheck IS NULL
$function$;
REVOKE ALL ON FUNCTION proxiima_core.is_reader_policy(pg_catalog.pg_policy, regrole) FROM PUBLIC;

-- Goal and search readers each need a single unconditional SELECT policy.
CREATE OR REPLACE FUNCTION proxiima_core.install_reader_policy(rel regclass, policy_name name, reader regrole)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
BEGIN
    IF EXISTS (
        SELECT 1 FROM pg_policy p WHERE polrelid = rel AND polname = policy_name
           AND proxiima_core.is_reader_policy(p, reader)
    ) THEN
        RETURN;
    END IF;
    EXECUTE format('DROP POLICY IF EXISTS %I ON %s', policy_name, rel);
    EXECUTE format('CREATE POLICY %I ON %s FOR SELECT TO %s USING (true)', policy_name, rel, reader);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.install_reader_policy(regclass, name, regrole) FROM PUBLIC;

-- Goal visibility has an isolated read-only definer authority. It cannot
-- write a table, inherit platform authority, or be assumed by the runtime.
GRANT USAGE, CREATE ON SCHEMA proxiima_core TO proxiima_goal_reader;
GRANT SELECT ON proxiima_core.memory, proxiima_core.memory_head,
    proxiima_core.goal, proxiima_core.goal_head,
    proxiima_core.goal_access_grant, proxiima_core.goal_memory_publication,
    proxiima_core.goal_work_binding, proxiima_core.group_role_projection TO proxiima_goal_reader;
DO $goal_reader_policies$
DECLARE table_name text;
BEGIN
    FOREACH table_name IN ARRAY ARRAY['memory', 'memory_head', 'goal', 'goal_head',
        'goal_access_grant', 'goal_memory_publication', 'goal_work_binding',
        'group_role_projection'] LOOP
        PERFORM proxiima_core.install_reader_policy(format('proxiima_core.%I', table_name)::regclass,
            'proxiima_goal_reader', 'proxiima_goal_reader');
    END LOOP;
END
$goal_reader_policies$;
DO $save_goal_role$ BEGIN PERFORM set_config('app.goal_installer_role', current_user, true); END $save_goal_role$;
SET LOCAL ROLE proxiima_goal_reader;

-- Whom a grant reaches when it names the person of this read or a group of
-- theirs, and what of it: a person gets all that the grant gives, a member no
-- more than the role lets through. A NULL ceiling lowers nothing. It runs with
-- the caller's rights and has no settings of its own, so that PostgreSQL
-- writes it into each query that joins it and can start from one Goal.
CREATE OR REPLACE FUNCTION proxiima_core.goal_grant_subjects()
RETURNS TABLE(subject_id uuid,
              read_ceiling proxiima_core.memory_ceiling, write_ceiling proxiima_core.memory_ceiling,
              goal_access proxiima_core.goal_access, administers boolean, manage boolean,
              reads_goal boolean)
LANGUAGE sql STABLE
AS $function$
    SELECT holder.person, NULL::proxiima_core.memory_ceiling, NULL::proxiima_core.memory_ceiling,
           NULL::proxiima_core.goal_access, true, true, true
      FROM (SELECT NULLIF(pg_catalog.current_setting('app.goal_subject', true), '')::uuid AS person) holder
     WHERE holder.person IS NOT NULL
    UNION ALL
    SELECT m.group_id, m.read_ceiling, m.write_ceiling,
           m.goal_access, m.administers, m.manage, m.goal_access >= 'reads'
      FROM (SELECT NULLIF(pg_catalog.current_setting('app.goal_subject', true), '')::uuid AS person) holder
      JOIN proxiima_core.group_role_projection m ON m.member_user_id = holder.person
     WHERE holder.person IS NOT NULL
$function$;
REVOKE ALL ON FUNCTION proxiima_core.goal_grant_subjects() FROM PUBLIC;

-- `Causa.Grant.gives_iff` and `Causa.drop_ends_grant`.
-- `Proxiima.GoalCollaboration.grantInForce`: filter expiry at statement time here and join the current epoch at use.
-- On an invited group route `Proxiima.OwnerAuthority.GoalAccess.canRead` uses the member's own Goal access.
-- Without a Goal subject no Goal route exists: this, goal_memory_read_routes and
-- the two admission checks read no table then. A malformed subject fails its
-- cast, in every scope.
CREATE OR REPLACE FUNCTION proxiima_core.goal_grants_held()
RETURNS TABLE(goal_handle uuid, subject_id uuid, controller_generation bigint,
              read_ceiling proxiima_core.memory_ceiling, write_ceiling proxiima_core.memory_ceiling,
              goal_access proxiima_core.goal_access, administers boolean, manage boolean,
              reads_goal boolean)
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
    SELECT a.goal_handle, a.subject_id, a.controller_generation,
           LEAST(a.read_ceiling, s.read_ceiling), LEAST(a.write_ceiling, s.write_ceiling),
           LEAST(a.goal_access, s.goal_access), a.administers AND s.administers,
           a.manage AND s.manage, s.reads_goal
      FROM proxiima_core.goal_grant_subjects() s
      JOIN proxiima_core.goal_access_grant a ON a.subject_id = s.subject_id
     WHERE NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
       AND (a.expires_at IS NULL OR a.expires_at > statement_timestamp())
$function$;
REVOKE ALL ON FUNCTION proxiima_core.goal_grants_held() FROM PUBLIC;

-- `Proxiima.GoalCollaboration.audienceReadTarget` and `Proxiima.GoalCollaboration.boundWorkStateAdmitted`.
-- `Causa.goal_publication_read_admitted` and `Causa.goal_work_read_admitted`.
-- The projection starts with the subject index.
-- The result contains no unpublished current-head identity or ancestor payload.
-- A forgotten Goal opens no route, in no scope, as a forgotten memory has none.
CREATE OR REPLACE FUNCTION proxiima_core.goal_memory_read_routes()
RETURNS TABLE(memory_t uuid, memory_handle uuid, owner_id uuid, goal_handle uuid, controller_owner uuid)
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
    WITH audience_routes AS (
        SELECT a.goal_handle, a.read_ceiling, h.owner_id, h.authority_generation
          FROM proxiima_core.goal_grants_held() a
          JOIN proxiima_core.goal_head h ON h.handle = a.goal_handle
           AND h.authority_generation = a.controller_generation
         WHERE current_setting('app.proxiima_scope', true) = 'owner'
           AND h.forgotten_at IS NULL
        UNION ALL
        SELECT h.handle,
               CASE
                   WHEN h.owner_id = ANY(COALESCE(NULLIF(current_setting('app.read_perspective', true), '')::uuid[], '{}')) THEN 'perspective'
                   WHEN h.owner_id = ANY(COALESCE(NULLIF(current_setting('app.read_abstraction', true), '')::uuid[], '{}')) THEN 'abstraction'
                   ELSE 'fact'
               END::proxiima_core.memory_ceiling,
               h.owner_id, h.authority_generation
          FROM proxiima_core.goal_head h
         WHERE current_setting('app.proxiima_scope', true) = 'owner'
           AND h.forgotten_at IS NULL
           AND NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
           AND h.owner_id = ANY(COALESCE(NULLIF(current_setting('app.owner', true), '')::uuid[], '{}'))
    ), audience AS (
        SELECT goal_handle, max(read_ceiling) AS read_ceiling, owner_id, authority_generation
          FROM audience_routes
         GROUP BY goal_handle, owner_id, authority_generation
    ), published AS (
        SELECT m.t, m.handle, m.owner_id, a.goal_handle, a.owner_id
          FROM audience a
          JOIN proxiima_core.goal_memory_publication p ON p.goal_handle = a.goal_handle
           AND p.controller_generation = a.authority_generation
          JOIN proxiima_core.live_memory m ON m.t = p.memory_t AND m.owner_id = p.source_owner
          JOIN proxiima_core.memory_head mh ON mh.handle = m.handle
           AND mh.owner_id = m.owner_id AND mh.authority_generation = p.source_generation
         WHERE a.read_ceiling >= m.kind::text::proxiima_core.memory_ceiling
    ), working AS (
        SELECT m.t, m.handle, m.owner_id, a.goal_handle, a.owner_id
          FROM audience a
          JOIN proxiima_core.goal_work_binding w ON w.goal_handle = a.goal_handle
           AND w.controller_generation = a.authority_generation AND w.source_owner = a.owner_id
          JOIN proxiima_core.memory_head mh ON mh.handle = w.memory_handle
           AND mh.owner_id = w.source_owner AND mh.authority_generation = w.source_generation
          JOIN proxiima_core.live_memory m ON m.handle = mh.handle AND m.owner_id = mh.owner_id
         WHERE a.read_ceiling >= m.kind::text::proxiima_core.memory_ceiling
    )
    SELECT * FROM published WHERE NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
    UNION SELECT * FROM working WHERE NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
$function$;
REVOKE ALL ON FUNCTION proxiima_core.goal_memory_read_routes() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.goal_visible_memory_ids()
RETURNS TABLE(memory_t uuid, memory_handle uuid, owner_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
    SELECT DISTINCT route.memory_t, route.memory_handle, route.owner_id
      FROM proxiima_core.goal_memory_read_routes() route
$function$;
REVOKE ALL ON FUNCTION proxiima_core.goal_visible_memory_ids() FROM PUBLIC;

-- Select the latest visible version per series using `Proxiima.GoalCollaboration.preferOwnerHead`.
CREATE OR REPLACE FUNCTION proxiima_core.goal_visible_memory_heads()
RETURNS TABLE(memory_t uuid, memory_handle uuid, owner_id uuid)
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
    WITH visible AS (
        SELECT DISTINCT ON (v.memory_handle) v.memory_t,v.memory_handle,v.owner_id
          FROM proxiima_core.goal_visible_memory_ids() v
         ORDER BY v.memory_handle,v.memory_t DESC
    )
    SELECT v.memory_t,v.memory_handle,v.owner_id
      FROM visible v
     WHERE NOT EXISTS (
         SELECT 1 FROM proxiima_core.memory_head h
          JOIN proxiima_core.live_memory m ON m.t=h.t AND m.handle=h.handle
         WHERE h.handle=v.memory_handle AND h.t>v.memory_t
           AND h.owner_id=ANY(CASE h.kind
               WHEN 'fact' THEN COALESCE(NULLIF(current_setting('app.owner',true),'')::uuid[],'{}')
               WHEN 'abstraction' THEN COALESCE(NULLIF(current_setting('app.read_abstraction',true),'')::uuid[],'{}')
               WHEN 'perspective' THEN COALESCE(NULLIF(current_setting('app.read_perspective',true),'')::uuid[],'{}') END)
     )
$function$;
REVOKE ALL ON FUNCTION proxiima_core.goal_visible_memory_heads() FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.goal_memory_read_admitted(candidate_t uuid)
RETURNS boolean
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
    SELECT NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
       AND EXISTS (SELECT 1 FROM proxiima_core.goal_visible_memory_ids() visible
                    WHERE visible.memory_t = candidate_t)
$function$;
REVOKE ALL ON FUNCTION proxiima_core.goal_memory_read_admitted(uuid) FROM PUBLIC;

-- `Causa.goal_read_admitted` supplies the audience route alongside ordinary owner reads.
-- The row policies ask it for each Goal they do not admit otherwise, so it
-- reads the grants of that one Goal, not all that the person holds.
CREATE OR REPLACE FUNCTION proxiima_core.goal_read_admitted(candidate_t uuid)
RETURNS boolean
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
    SELECT NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL AND EXISTS (
        SELECT 1 FROM proxiima_core.goal g
          JOIN proxiima_core.goal_head h ON h.handle = g.handle
          JOIN proxiima_core.goal_access_grant a ON a.goal_handle = h.handle
           AND a.controller_generation = h.authority_generation
          JOIN proxiima_core.goal_grant_subjects() s ON s.subject_id = a.subject_id
         WHERE current_setting('app.proxiima_scope', true) = 'owner'
           AND g.t = candidate_t
           AND g.forgotten_at IS NULL
           AND s.reads_goal
           AND (a.expires_at IS NULL OR a.expires_at > statement_timestamp())
    )
$function$;
REVOKE ALL ON FUNCTION proxiima_core.goal_read_admitted(uuid) FROM PUBLIC;

-- `Proxiima.Goals.closable`: whether a Goal series the caller reads has a
-- child whose current head is open, children the caller cannot read
-- included, as the closing writes' child guard reads them. It answers one
-- bool and names no child; for a series the caller does not read (owner
-- route or Goal route, as the `goal_head` row policy admits it) it answers
-- false, so it says nothing about a Goal the caller cannot see.
CREATE OR REPLACE FUNCTION proxiima_core.goal_children_open(parent uuid)
RETURNS boolean
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
    SELECT EXISTS (
        SELECT 1 FROM proxiima_core.goal_head p
          JOIN proxiima_core.goal c ON c.parent_handle = p.handle AND c.owner_id = p.owner_id
          JOIN proxiima_core.goal_head ch ON ch.handle = c.handle AND ch.t = c.t
         WHERE p.handle = parent
           AND p.forgotten_at IS NULL
           AND c.state = ANY (ARRAY['Active', 'InProgress', 'Paused']::proxiima_core.goal_state[])
           AND (p.owner_id = ANY (COALESCE(NULLIF(current_setting('app.read_goal', true), '')::uuid[], '{}'::uuid[]))
                OR proxiima_core.goal_read_admitted(p.t))
    )
$function$;
REVOKE ALL ON FUNCTION proxiima_core.goal_children_open(uuid) FROM PUBLIC;

-- The memories that name any of `targets` in a pin column and that the caller
-- may read. Under row-level security the caller itself cannot use the pin
-- indexes for this, because the array operators are not leakproof. This role
-- reads every memory, so the conditions of the read policy on `memory` are
-- repeated here, `Proxiima.Goals.changeFactRead` among them: a direct call must
-- not show an id that the policy hides. Hidden memories that name a target are
-- read and then rejected, so the duration grows with their number, while the
-- answer does not show them. For many targets PostgreSQL expects a large part
-- of the store to match and would read the whole table, so sequential scans are
-- off.
CREATE OR REPLACE FUNCTION proxiima_core.memories_naming(targets uuid[])
RETURNS SETOF uuid
LANGUAGE sql STABLE SECURITY DEFINER
SET search_path TO 'pg_catalog', 'pg_temp'
SET enable_seqscan TO off
AS $function$
    SELECT m.t
      FROM proxiima_core.live_memory m
     WHERE ((m.origins && $1::uuid[] OR m.refs && $1::uuid[] OR m.reads && $1::uuid[]
             OR m.forked_from=ANY($1::uuid[]))
         OR (m.goal_refs && $1::uuid[] OR m.guided_by && $1::uuid[]))
       AND ((m.owner_id = ANY((SELECT COALESCE(NULLIF(current_setting('app.owner', true), '')::uuid[], '{}'))::uuid[])
             AND m.owner_id = ANY(CASE m.kind
                 WHEN 'fact' THEN (SELECT COALESCE(NULLIF(current_setting('app.owner', true), '')::uuid[], '{}'))
                 WHEN 'abstraction' THEN (SELECT COALESCE(NULLIF(current_setting('app.read_abstraction', true), '')::uuid[], '{}'))
                 WHEN 'perspective' THEN (SELECT COALESCE(NULLIF(current_setting('app.read_perspective', true), '')::uuid[], '{}')) END))
         OR m.t IN (SELECT visible.memory_t FROM proxiima_core.goal_visible_memory_ids() visible))
       AND (m.schema_id <> 'core/goal-change-v1'
         OR m.owner_id = ANY((SELECT COALESCE(NULLIF(current_setting('app.read_goal', true), '')::uuid[], '{}'))::uuid[]))
$function$;
REVOKE ALL ON FUNCTION proxiima_core.memories_naming(uuid[]) FROM PUBLIC;

GRANT EXECUTE ON FUNCTION proxiima_core.goal_grants_held(),
    proxiima_core.goal_memory_read_routes(),
    proxiima_core.goal_visible_memory_ids(), proxiima_core.goal_visible_memory_heads(),
    proxiima_core.goal_memory_read_admitted(uuid),
    proxiima_core.goal_read_admitted(uuid),
    proxiima_core.goal_children_open(uuid) TO proxiima_search;
-- The role's database-local default privileges supply the runtime EXECUTE
-- grant, as for proxiima_search. No platform function becomes callable.
DO $grant_goal_installer$
BEGIN
    EXECUTE format('GRANT EXECUTE ON FUNCTION proxiima_core.goal_grants_held(), proxiima_core.goal_memory_read_routes(), proxiima_core.goal_visible_memory_ids(), proxiima_core.goal_visible_memory_heads(), proxiima_core.goal_memory_read_admitted(uuid), proxiima_core.goal_read_admitted(uuid), proxiima_core.goal_children_open(uuid) TO %I', current_setting('app.goal_installer_role'));
END
$grant_goal_installer$;
DO $restore_goal_role$ BEGIN EXECUTE format('SET LOCAL ROLE %I', current_setting('app.goal_installer_role')); END $restore_goal_role$;
REVOKE CREATE ON SCHEMA proxiima_core FROM proxiima_goal_reader;

-- The same reading for a person the caller names. The platform transactions
-- that act for a person bind them as a parameter; the runtime role cannot
-- call this, so it cannot ask about anyone but the person its scope is bound
-- to. One body: this binds the person and calls goal_grants_held().
CREATE OR REPLACE FUNCTION proxiima_core.goal_grants_of(p_person uuid)
RETURNS TABLE(goal_handle uuid, subject_id uuid, controller_generation bigint,
              read_ceiling proxiima_core.memory_ceiling, write_ceiling proxiima_core.memory_ceiling,
              goal_access proxiima_core.goal_access, administers boolean, manage boolean,
              reads_goal boolean)
LANGUAGE plpgsql SECURITY DEFINER
SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_subject text := current_setting('app.goal_subject', true);
BEGIN
    PERFORM set_config('app.goal_subject', p_person::text, true);
    RETURN QUERY SELECT * FROM proxiima_core.goal_grants_held();
    PERFORM set_config('app.goal_subject', COALESCE(previous_subject, ''), true);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.goal_grants_of(uuid) FROM PUBLIC;

-- The owner policies of the embedding queue (embedding_jobs and
-- vector_index_debt), one call each. A row is admitted by its entity: a memory
-- at that memory's kind, as owner_rls_class_predicates admits the other
-- memory-keyed tables, or a Goal of the row's owner; a read also by a
-- Goal-published memory. Written inline, these EXISTS subqueries and their
-- parents' own policies planned as SubPlans into every queue statement, the
-- platform drain's included, whose estimated cost then crossed the JIT
-- thresholds on every poll. A call is one qual.
CREATE OR REPLACE FUNCTION proxiima_core.owner_rls_queue_entity_readable(row_owner uuid, row_entity uuid)
 RETURNS boolean
 LANGUAGE plpgsql
 STABLE COST 10
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    fact_owners uuid[] := COALESCE(NULLIF(current_setting('app.owner', true), '')::uuid[], '{}');
    goal_owners uuid[] := COALESCE(NULLIF(current_setting('app.read_goal', true), '')::uuid[], '{}');
BEGIN
    IF row_owner IS NULL OR row_entity IS NULL THEN
        RETURN false;
    END IF;
    RETURN (row_owner = ANY(fact_owners) AND EXISTS (
               SELECT 1 FROM proxiima_core.memory_including_forgotten AS parent
                WHERE parent.t = row_entity
                  AND parent.owner_id = ANY(CASE parent.kind::text
                      WHEN 'fact' THEN fact_owners
                      WHEN 'abstraction' THEN COALESCE(NULLIF(current_setting('app.read_abstraction', true), '')::uuid[], '{}')
                      WHEN 'perspective' THEN COALESCE(NULLIF(current_setting('app.read_perspective', true), '')::uuid[], '{}')
                  END)))
        OR (row_owner = ANY(goal_owners) AND EXISTS (
               SELECT 1 FROM proxiima_core.goal AS parent
                WHERE parent.t = row_entity AND parent.owner_id = row_owner))
        -- goal_memory_read_admitted admits nothing without a Goal subject.
        OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL AND EXISTS (
               SELECT 1 FROM proxiima_core.memory_including_forgotten AS parent
                WHERE parent.t = row_entity AND parent.owner_id = row_owner
                  AND proxiima_core.goal_memory_read_admitted(parent.t)));
END
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.owner_rls_queue_entity_writable(row_owner uuid, row_entity uuid)
 RETURNS boolean
 LANGUAGE plpgsql
 STABLE COST 10
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    fact_owners uuid[] := COALESCE(NULLIF(current_setting('app.write_owner', true), '')::uuid[], '{}');
    goal_owners uuid[] := COALESCE(NULLIF(current_setting('app.work_goal', true), '')::uuid[], '{}');
BEGIN
    IF row_owner IS NULL OR row_entity IS NULL THEN
        RETURN false;
    END IF;
    RETURN (row_owner = ANY(fact_owners) AND EXISTS (
               SELECT 1 FROM proxiima_core.memory_including_forgotten AS parent
                WHERE parent.t = row_entity
                  AND parent.owner_id = ANY(CASE parent.kind::text
                      WHEN 'fact' THEN fact_owners
                      WHEN 'abstraction' THEN COALESCE(NULLIF(current_setting('app.write_abstraction', true), '')::uuid[], '{}')
                      WHEN 'perspective' THEN COALESCE(NULLIF(current_setting('app.write_perspective', true), '')::uuid[], '{}')
                  END)))
        OR (row_owner = ANY(goal_owners) AND EXISTS (
               SELECT 1 FROM proxiima_core.goal AS parent
                WHERE parent.t = row_entity AND parent.owner_id = row_owner));
END
$function$;

-- The host's follows rule for a pg_sidecar!(owner: follows) table: the
-- owner_id class predicate AND the memory_owner class predicate. The
-- owner predicate includes current-owner-aligned exact Goal publication reads. The memory half reads through the row's memory under that
-- memory's own policies, so a forgotten memory hides the row from owner
-- scopes and the lifecycle scope still reaches it; the owner_id half lets the
-- planner use an owner_id index. Follows keeps owner_id equal to the
-- memory's owner, so the AND admits exactly the rows memory_owner admits.
CREATE OR REPLACE FUNCTION proxiima_core.owner_rls_follows_predicates(caller text, target_schema text, target_table text)
 RETURNS TABLE(read_expr text, write_expr text)
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    by_owner record;
    by_memory record;
BEGIN
    SELECT * INTO by_owner
      FROM proxiima_core.owner_rls_class_predicates(
          caller, 'a Follows table', target_schema, target_table, 'owner_id', 'owner_id');
    SELECT * INTO by_memory
      FROM proxiima_core.owner_rls_class_predicates(
          caller, 'a Follows table', target_schema, target_table, 'memory_owner', 'owner_id');
    read_expr := format('(%s) AND (%s)', by_owner.read_expr, by_memory.read_expr);
    write_expr := format('(%s) AND (%s)', by_owner.write_expr, by_memory.write_expr);
    RETURN NEXT;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.owner_rls_follows_predicates(caller text, target_schema text, target_table text) FROM PUBLIC;

-- Install the follows rule on one existing spiice table. The table must
-- carry a uuid owner_id column: freeze requires it of every Follows sidecar.
CREATE OR REPLACE FUNCTION proxiima_core.owner_rls_apply_follows(caller text, target_schema text, target_table text)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    read_expr text;
    write_expr text;
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_attribute AS a
          JOIN pg_class AS c ON c.oid = a.attrelid
          JOIN pg_namespace AS n ON n.oid = c.relnamespace
         WHERE n.nspname = target_schema AND c.relname = target_table AND c.relkind IN ('r', 'p')
           AND a.attname = 'owner_id' AND a.atttypid = 'uuid'::regtype
           AND NOT a.attisdropped AND a.attnum > 0
    ) THEN
        RAISE EXCEPTION '%: Follows table %.% has no uuid owner_id column', caller, target_schema, target_table
            USING ERRCODE = 'PX002';
    END IF;
    SELECT predicates.read_expr, predicates.write_expr
      INTO read_expr, write_expr
      FROM proxiima_core.owner_rls_follows_predicates(caller, target_schema, target_table) AS predicates;
    PERFORM proxiima_core.owner_rls_apply_policies(target_schema, target_table, read_expr, write_expr);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.owner_rls_apply_follows(caller text, target_schema text, target_table text) FROM PUBLIC;

-- Candidate policies are limited to derived projections, the local vector index
-- and the core sidecars the substring candidate function reads through their
-- trigram indexes.
CREATE OR REPLACE FUNCTION proxiima_core.is_search_candidate_relation(relation_id oid)
 RETURNS boolean
 LANGUAGE sql STABLE
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT EXISTS (
        SELECT 1 FROM pg_class relation JOIN pg_namespace namespace ON namespace.oid = relation.relnamespace
         WHERE relation.oid = relation_id AND relation.relkind IN ('r', 'p')
           AND ((namespace.nspname = 'proxiima_core' AND relation.relname IN (
                    'embeddings', 'embedding_heads', 'goal_projection',
                    'agent_derivation_v1', 'agent_note_v1', 'decision_v1', 'interpretation_v1', 'upload_v1', 'utterance_v1'))
             OR (EXISTS (
                 SELECT 1 FROM pg_attribute a WHERE a.attrelid = relation_id AND a.attname = 'search_tsv'
                   AND a.atttypid = 'tsvector'::regtype AND a.attnum > 0 AND NOT a.attisdropped
             ) AND EXISTS (
                 SELECT 1 FROM pg_constraint fk
                   JOIN pg_attribute child ON child.attrelid = relation_id AND child.attname = 'memory_id'
                   JOIN pg_attribute parent ON parent.attrelid = fk.confrelid AND parent.attname = 't'
                  WHERE fk.conrelid = relation_id AND fk.contype = 'f'
                    AND fk.confrelid = 'proxiima_core.memory'::regclass
                    AND fk.conkey = ARRAY[child.attnum] AND fk.confkey = ARRAY[parent.attnum]
                    AND child.atttypid = 'uuid'::regtype AND NOT child.attisdropped
             )))
    )
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.owner_rls_census_table(target_schema text, target_table text)
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    relation record;
    candidate_policy pg_policy%ROWTYPE;
    expected_policies integer := 3;
BEGIN
    SELECT c.oid, n.nspname AS schema_name, c.relname, c.relowner,
           c.relrowsecurity, c.relforcerowsecurity
      INTO relation
      FROM pg_class AS c JOIN pg_namespace AS n ON n.oid = c.relnamespace
     WHERE n.nspname = target_schema AND c.relname = target_table AND c.relkind IN ('r', 'p');
    IF NOT relation.relrowsecurity OR NOT relation.relforcerowsecurity THEN
        RAISE EXCEPTION 'table %.% lacks ENABLE/FORCE RLS', relation.schema_name, relation.relname
            USING ERRCODE = 'PX002';
    END IF;
    SELECT * INTO candidate_policy FROM pg_policy
     WHERE polrelid = relation.oid AND polname = 'proxiima_search_candidates';
    IF FOUND THEN
        IF NOT proxiima_core.is_search_candidate_relation(relation.oid)
           OR NOT proxiima_core.is_reader_policy(candidate_policy, 'proxiima_search')
        THEN
            RAISE EXCEPTION 'table %.% has an invalid search candidate policy', relation.schema_name, relation.relname
                USING ERRCODE = 'PX002';
        END IF;
        expected_policies := expected_policies + 1;
    END IF;
    SELECT * INTO candidate_policy FROM pg_policy
     WHERE polrelid = relation.oid AND polname = 'proxiima_goal_reader';
    IF FOUND THEN
        IF relation.schema_name <> 'proxiima_core'
           OR relation.relname <> ALL(ARRAY['memory', 'memory_head', 'goal', 'goal_head',
               'goal_access_grant', 'goal_memory_publication', 'goal_work_binding', 'group_role_projection'])
           OR NOT proxiima_core.is_reader_policy(candidate_policy, 'proxiima_goal_reader')
        THEN
            RAISE EXCEPTION 'table %.% has an invalid Goal reader policy', relation.schema_name, relation.relname
                USING ERRCODE = 'PX002';
        END IF;
        expected_policies := expected_policies + 1;
    END IF;
    IF (SELECT count(*) FROM pg_policy WHERE polrelid = relation.oid) <> expected_policies THEN
        IF expected_policies = 3 THEN
            RAISE EXCEPTION 'table %.% does not have exactly three RLS policies', relation.schema_name, relation.relname
                USING ERRCODE = 'PX002';
        ELSE
            RAISE EXCEPTION 'table %.% has unexpected RLS policies', relation.schema_name, relation.relname
                USING ERRCODE = 'PX002';
        END IF;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_policy WHERE polrelid = relation.oid AND polname = 'proxiima_platform' AND polroles = ARRAY[relation.relowner] AND polcmd = '*') THEN
        RAISE EXCEPTION 'table %.% platform policy is not owner-role limited', relation.schema_name, relation.relname
            USING ERRCODE = 'PX002';
    END IF;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.owner_rls_census_table(target_schema text, target_table text) FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.owner_rls_find_parent_fk(target_schema text, target_table text)
 RETURNS jsonb
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    fk record;
BEGIN
    SELECT child_att.attname AS child_column,
           parent_ns.nspname AS parent_schema,
           parent.relname AS parent_table,
           parent_att.attname AS parent_column,
           COALESCE(con.conkey[1] = pk.conkey[1], false) AS on_key,
           count(*) OVER () AS candidates
      INTO fk
      FROM pg_constraint AS con
      JOIN pg_class AS child ON child.oid = con.conrelid
      JOIN pg_namespace AS child_ns ON child_ns.oid = child.relnamespace
      JOIN pg_attribute AS child_att ON child_att.attrelid = con.conrelid AND child_att.attnum = con.conkey[1]
      JOIN pg_class AS parent ON parent.oid = con.confrelid
      JOIN pg_namespace AS parent_ns ON parent_ns.oid = parent.relnamespace
      JOIN pg_attribute AS parent_att ON parent_att.attrelid = parent.oid AND parent_att.attnum = con.confkey[1]
      LEFT JOIN pg_constraint AS pk ON pk.conrelid = con.conrelid AND pk.contype = 'p'
     WHERE child_ns.nspname = target_schema AND child.relname = target_table
       AND child.relkind IN ('r', 'p') AND con.contype = 'f'
       AND array_length(con.conkey, 1) = 1 AND array_length(con.confkey, 1) = 1
       AND con.confrelid <> con.conrelid
       AND parent_ns.nspname IN ('proxiima_core', target_schema)
       -- An FK to a partitioned parent adds one row per referenced
       -- partition, each a clone of this table's own parent-level FK;
       -- one a partition inherits from its partitioned table stays.
       AND NOT EXISTS (SELECT 1 FROM pg_constraint AS clone_of
                        WHERE clone_of.oid = con.conparentid AND clone_of.conrelid = con.conrelid)
     ORDER BY COALESCE(con.conkey[1] = pk.conkey[1], false) DESC,
              (parent_ns.nspname = 'proxiima_core' AND parent.relname IN ('memory', 'goal')) DESC,
              con.oid
     LIMIT 1;
    IF fk IS NULL THEN
        RETURN NULL;
    END IF;
    RETURN to_jsonb(fk);
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.owner_rls_find_parent_fk(target_schema text, target_table text) FROM PUBLIC;

CREATE OR REPLACE FUNCTION proxiima_core.owner_rls_parent_fk(caller text, target_schema text, target_table text)
 RETURNS jsonb
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog'
AS $function$
DECLARE
    fk jsonb := proxiima_core.owner_rls_find_parent_fk(target_schema, target_table);
BEGIN
    IF fk IS NULL THEN
        RAISE EXCEPTION 'owner RLS classification missing for %.%: no single-column FK to proxiima_core or %',
            target_schema, target_table, target_schema
            USING ERRCODE = 'PX002';
    END IF;
    IF NOT (fk ->> 'on_key')::boolean AND (fk ->> 'candidates')::integer > 1 THEN
        RAISE EXCEPTION '%: %.% has % candidate parent FKs and none on its leading primary-key column; its owner is ambiguous',
            caller, target_schema, target_table, fk ->> 'candidates'
            USING ERRCODE = 'PX002';
    END IF;
    RETURN fk;
END
$function$;
REVOKE ALL ON FUNCTION proxiima_core.owner_rls_parent_fk(caller text, target_schema text, target_table text) FROM PUBLIC;

-- Pin functions

CREATE OR REPLACE FUNCTION proxiima_core.pins_have_grounding_support(pins uuid[], cooling uuid, cooling_kind proxiima_core.memory_kind)
 RETURNS boolean
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'proxiima_core', 'pg_temp'
AS $function$
DECLARE
    previous_scope text := current_setting('app.proxiima_scope', true);
    supported boolean;
BEGIN
    PERFORM set_config('app.proxiima_scope', 'platform', true);
    SELECT EXISTS (
        SELECT 1
          FROM unnest(pins) AS p(id)
         WHERE CASE
                 -- The memory being forgotten still grounds (#488 S13).
                 WHEN cooling IS NOT NULL AND p.id = cooling THEN
                   true
                 ELSE
                   -- Any memory row grounds, forgotten or not.
                   EXISTS (
                        SELECT 1 FROM proxiima_core.memory_including_forgotten h
                         WHERE h.t = p.id
                   )
               END
    ) INTO supported;
    PERFORM set_config('app.proxiima_scope', COALESCE(previous_scope, ''), true);
    RETURN supported;
END;
$function$;
REVOKE ALL ON FUNCTION proxiima_core.pins_have_grounding_support(pins uuid[], cooling uuid, cooling_kind proxiima_core.memory_kind) FROM PUBLIC;

-- Store identity functions

CREATE OR REPLACE FUNCTION proxiima_core.enforce_store_identity_immutable()
RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'write-once: the store number cannot be changed or removed'
        USING ERRCODE = 'PX002';
END;
$$;

-- One SELECT without FROM, of immutable operators only, so that the planner
-- inlines it. A statement asks this of every match it reads, and a function it
-- cannot inline starts an executor for each.
CREATE OR REPLACE FUNCTION proxiima_core.memory_created_at(id uuid)
RETURNS timestamptz LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $$
    SELECT pg_catalog.timezone('UTC', TIMESTAMP '1970-01-01 00:00:00'
        + ((
            (get_byte(uuid_send(id), 0)::bigint << 40) |
            (get_byte(uuid_send(id), 1)::bigint << 32) |
            (get_byte(uuid_send(id), 2)::bigint << 24) |
            (get_byte(uuid_send(id), 3)::bigint << 16) |
            (get_byte(uuid_send(id), 4)::bigint << 8) |
            get_byte(uuid_send(id), 5)::bigint
        ) / 1000) * INTERVAL '1 second'
        + ((
            (get_byte(uuid_send(id), 0)::bigint << 40) |
            (get_byte(uuid_send(id), 1)::bigint << 32) |
            (get_byte(uuid_send(id), 2)::bigint << 24) |
            (get_byte(uuid_send(id), 3)::bigint << 16) |
            (get_byte(uuid_send(id), 4)::bigint << 8) |
            get_byte(uuid_send(id), 5)::bigint
        ) % 1000) * INTERVAL '1 millisecond')
$$;

-- `Proxiima.Identity.publicationCounterUpdate`.
CREATE OR REPLACE FUNCTION proxiima_core.publication_counter_forward_only() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NEW.handle IS DISTINCT FROM OLD.handle THEN
        RAISE EXCEPTION 'publication_counter.handle is frozen'
            USING ERRCODE = 'PX002';
    END IF;
    IF NEW.sequence < OLD.sequence THEN
        RAISE EXCEPTION 'publication_counter.sequence never decreases'
            USING ERRCODE = 'PX002';
    END IF;
    RETURN NEW;
END;
$$;

-- Aggregates

CREATE OR REPLACE AGGREGATE proxiima_core.tsquery_or_agg(tsquery) (
    SFUNC = tsquery_or,
    STYPE = tsquery,
    COMBINEFUNC = tsquery_or,
    PARALLEL = safe
);

-- Memory read/write policies both require their base owner set before kind checks.
-- Candidates use that union; ordinary memory RLS remains the per-kind authority.
CREATE OR REPLACE FUNCTION proxiima_core.search_owner_ids()
 RETURNS uuid[]
 LANGUAGE sql STABLE
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT CASE WHEN current_setting('app.proxiima_scope', true) = 'owner'
           THEN ARRAY(SELECT DISTINCT owner_id
                        FROM unnest(
                            COALESCE(NULLIF(current_setting('app.owner', true), '')::uuid[], '{}')
                         || COALESCE(NULLIF(current_setting('app.write_owner', true), '')::uuid[], '{}')
                        ) AS scoped(owner_id))
           ELSE '{}'::uuid[] END
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.assert_search_scope(requested_owners uuid[])
 RETURNS void
 LANGUAGE plpgsql STABLE
 SET search_path TO 'pg_catalog'
AS $function$
BEGIN
    IF current_setting('app.proxiima_scope', true) IS DISTINCT FROM 'owner'
       OR NULLIF(current_setting('app.owner', true), '') IS NULL
       OR requested_owners IS NULL
       OR array_position(requested_owners, NULL) IS NOT NULL
       OR NOT requested_owners <@ (proxiima_core.search_owner_ids()
           || ARRAY(SELECT DISTINCT visible.owner_id FROM proxiima_core.goal_visible_memory_ids() visible
                     WHERE NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL))
    THEN
        RAISE EXCEPTION 'search requires an authenticated owner scope'
            USING ERRCODE = 'PX001', CONSTRAINT = 'search_scope_not_authorized';
    END IF;
END
$function$;

-- The owners a search of Goals may name: those whose Goals the scope reads, and
-- with a Goal subject those of the Goals shared with it. The row policies of
-- `goal` and `goal_head` decide about each Goal.
CREATE OR REPLACE FUNCTION proxiima_core.goal_search_owner_ids()
 RETURNS uuid[]
 LANGUAGE sql STABLE
 SET search_path TO 'pg_catalog'
AS $function$
    SELECT CASE WHEN current_setting('app.proxiima_scope', true) = 'owner'
           THEN COALESCE(NULLIF(current_setting('app.read_goal', true), '')::uuid[], '{}')
             || ARRAY(SELECT DISTINCT h.owner_id FROM proxiima_core.goal_grants_held() held
                        JOIN proxiima_core.goal_head h ON h.handle = held.goal_handle)
           ELSE '{}'::uuid[] END
$function$;

CREATE OR REPLACE FUNCTION proxiima_core.assert_goal_search_scope(requested_owners uuid[])
 RETURNS void
 LANGUAGE plpgsql STABLE
 SET search_path TO 'pg_catalog'
AS $function$
BEGIN
    IF current_setting('app.proxiima_scope', true) IS DISTINCT FROM 'owner'
       OR requested_owners IS NULL
       OR array_position(requested_owners, NULL) IS NOT NULL
       OR NOT requested_owners <@ proxiima_core.goal_search_owner_ids()
    THEN
        RAISE EXCEPTION 'search requires an authenticated owner scope'
            USING ERRCODE = 'PX001', CONSTRAINT = 'search_scope_not_authorized';
    END IF;
END
$function$;

-- Generated candidate functions: search_candidates.rs and vector_index.rs.
DO $install_candidate$
DECLARE original_role name := current_user;
BEGIN
GRANT USAGE, CREATE ON SCHEMA proxiima_core TO proxiima_search;
GRANT SELECT ON proxiima_core.agent_derivation_v1, proxiima_core.agent_note_v1, proxiima_core.decision_v1, proxiima_core.interpretation_v1, proxiima_core.lexical_default, proxiima_core.lexical_languages, proxiima_core.memory, proxiima_core.memory_head, proxiima_core.projection, proxiima_core.upload_v1, proxiima_core.utterance_v1 TO proxiima_search;
PERFORM proxiima_core.install_reader_policy('proxiima_core.projection', 'proxiima_search_candidates', 'proxiima_search');
SET LOCAL ROLE proxiima_search;
EXECUTE $generated_function$DROP FUNCTION IF EXISTS proxiima_core.search_lexical_candidates(text, bigint, text[], timestamp with time zone, timestamp with time zone, uuid, uuid[], text[], boolean, boolean, boolean, text, boolean);
CREATE OR REPLACE FUNCTION proxiima_core.search_lexical_candidates(query_text text, candidate_limit bigint, requested_tags text[], since_time timestamptz, until_time timestamptz, before_id uuid, requested_owners uuid[], requested_schemas text[], rescue boolean, recency boolean, heads_only boolean, requested_kind text, tag_all boolean, observed_since timestamptz DEFAULT NULL, observed_until timestamptz DEFAULT NULL)
RETURNS TABLE(t uuid, schema_id text, lexical_score real)
LANGUAGE plpgsql STABLE SECURITY DEFINER
SET search_path TO pg_catalog, pg_temp
AS $candidate_function$
BEGIN
PERFORM proxiima_core.assert_search_scope(requested_owners);
IF candidate_limit IS NULL OR candidate_limit < 1 OR candidate_limit > 1000 THEN
RAISE EXCEPTION 'candidate limit must be between 1 and 1000' USING ERRCODE = 'PX002';
END IF;
DECLARE
    analyzed text := proxiima_core.lexical_query_text(proxiima_core.lexical_config(), proxiima_core.lexical_scrub(query_text));
    exact_tsq tsquery := COALESCE(
                        (SELECT proxiima_core.tsquery_or_agg(websearch_to_tsquery(l.config, analyzed) ORDER BY l.config)
                           FROM proxiima_core.lexical_languages l),
                        websearch_to_tsquery(proxiima_core.lexical_config(), analyzed)
                    );
    rescue_tsq tsquery;
    word_tsqs tsquery[];
    exact_count bigint := 0;
    do_rescue boolean := COALESCE(rescue, false);
    do_recency boolean := COALESCE(recency, false);
    stage_limit bigint;
    stage_seen bigint;
    stage_count bigint;
    out_t uuid[];
    out_schema text[];
    out_score real[];
    rec record;
BEGIN
IF do_recency AND do_rescue THEN
    rescue_tsq := COALESCE(
                        (SELECT proxiima_core.tsquery_or_agg(NULLIF(replace(plainto_tsquery(l.config, analyzed)::text, ' & ', ' | '), '')::tsquery ORDER BY l.config)
                           FROM proxiima_core.lexical_languages l),
                        NULLIF(replace(plainto_tsquery(proxiima_core.lexical_config(), analyzed)::text, ' & ', ' | '), '')::tsquery
                    );
    IF rescue_tsq IS NOT NULL AND tsquerysend(rescue_tsq) IS DISTINCT FROM tsquerysend(exact_tsq) THEN
        stage_limit := candidate_limit;
    stage_seen := 0;
    out_t := ARRAY[]::uuid[];
    out_schema := ARRAY[]::text[];
    out_score := ARRAY[]::real[];
    FOR rec IN EXECUTE 'WITH lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, $1) AS tsq
               FROM proxiima_core.lexical_languages l
         ), top_proj AS MATERIALIZED ( SELECT page.t, page.schema_id, page.lexical_score
               FROM (SELECT DISTINCT unnest($7::uuid[]) AS owner_id) owners
              CROSS JOIN (SELECT DISTINCT unnest($8::text[]) AS schema_id) schemas
              CROSS JOIN LATERAL (
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    CASE WHEN p.search_tsv @@ $15::tsquery
                         THEN 0.50 + LEAST(COALESCE(ts_rank_cd(p.search_tsv, lt.tsq, 32), 0.0), 1.0) * 0.50
                         ELSE 0.0 END, CASE WHEN $16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery
                    THEN 0.25 + LEAST(COALESCE(ts_rank(p.search_tsv, $16::tsquery, 33), 0.0) * 100.0, 1.0) * 0.20
                    ELSE 0.0 END,
                    0.0
                )::real AS lexical_score
           FROM proxiima_core.projection p, lang_tsq lt WHERE p.owner_id = ANY(ARRAY[owners.owner_id]) AND p.schema_id = ANY(ARRAY[schemas.schema_id])
            AND lt.config = p.lexical_language
            AND (p.search_tsv @@ $15::tsquery OR ($16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery))
             AND (p.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM proxiima_core.live_memory m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))) ORDER BY p.owner_id, p.schema_id, p.memory_id DESC LIMIT LEAST($2::bigint * 4, 4000)) page ORDER BY page.t DESC LIMIT LEAST($2::bigint * 4, 4000))
         SELECT tp.t, tp.schema_id, tp.lexical_score, (admitted.ok IS NOT NULL) AS admitted
           FROM top_proj tp
           LEFT JOIN LATERAL (SELECT 1 AS ok FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = tp.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle)) LIMIT 1) admitted ON true
          ORDER BY tp.t DESC' USING analyzed, stage_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until, exact_tsq, rescue_tsq, word_tsqs LOOP
        stage_seen := stage_seen + 1;
        IF rec.admitted THEN
            out_t := array_append(out_t, rec.t);
            out_schema := array_append(out_schema, rec.schema_id);
            out_score := array_append(out_score, rec.lexical_score);
            EXIT WHEN cardinality(out_t) >= stage_limit;
        END IF;
    END LOOP;
    IF cardinality(out_t) >= stage_limit OR stage_seen < LEAST(stage_limit * 4, 4000) THEN
        RETURN QUERY SELECT u.t, u.schema_id, u.lexical_score
                       FROM unnest(out_t, out_schema, out_score) WITH ORDINALITY AS u(t, schema_id, lexical_score, ord)
                      ORDER BY u.ord;
        stage_count := cardinality(out_t);
    ELSE
        RETURN QUERY EXECUTE 'WITH lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, $1) AS tsq
               FROM proxiima_core.lexical_languages l
         ) SELECT page.t, page.schema_id, page.lexical_score
               FROM (SELECT DISTINCT unnest($7::uuid[]) AS owner_id) owners
              CROSS JOIN (SELECT DISTINCT unnest($8::text[]) AS schema_id) schemas
              CROSS JOIN LATERAL (
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    CASE WHEN p.search_tsv @@ $15::tsquery
                         THEN 0.50 + LEAST(COALESCE(ts_rank_cd(p.search_tsv, lt.tsq, 32), 0.0), 1.0) * 0.50
                         ELSE 0.0 END, CASE WHEN $16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery
                    THEN 0.25 + LEAST(COALESCE(ts_rank(p.search_tsv, $16::tsquery, 33), 0.0) * 100.0, 1.0) * 0.20
                    ELSE 0.0 END,
                    0.0
                )::real AS lexical_score
           FROM proxiima_core.projection p, lang_tsq lt WHERE p.owner_id = ANY(ARRAY[owners.owner_id]) AND p.schema_id = ANY(ARRAY[schemas.schema_id])
            AND lt.config = p.lexical_language
            AND (p.search_tsv @@ $15::tsquery OR ($16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery))
             AND (p.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM proxiima_core.live_memory m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))) AND EXISTS (SELECT 1 FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = p.memory_id AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle))) ORDER BY p.owner_id, p.schema_id, p.memory_id DESC LIMIT $2::bigint) page ORDER BY page.t DESC LIMIT $2::bigint' USING analyzed, stage_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until, exact_tsq, rescue_tsq, word_tsqs;
        GET DIAGNOSTICS stage_count = ROW_COUNT;
    END IF;
        RETURN;
    END IF;
END IF;
IF exact_tsq IS NOT NULL AND exact_tsq <> ''::tsquery THEN
    stage_limit := candidate_limit;
    stage_seen := 0;
    out_t := ARRAY[]::uuid[];
    out_schema := ARRAY[]::text[];
    out_score := ARRAY[]::real[];
    FOR rec IN EXECUTE CASE WHEN do_recency THEN 'WITH lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, $1) AS tsq
               FROM proxiima_core.lexical_languages l
         ), top_proj AS MATERIALIZED ( SELECT page.t, page.schema_id, page.lexical_score
               FROM (SELECT DISTINCT unnest($7::uuid[]) AS owner_id) owners
              CROSS JOIN (SELECT DISTINCT unnest($8::text[]) AS schema_id) schemas
              CROSS JOIN LATERAL (
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    0.50 + LEAST(COALESCE(ts_rank_cd(p.search_tsv, lt.tsq, 32), 0.0), 1.0) * 0.50,
                    0.0
                )::real AS lexical_score
           FROM proxiima_core.projection p, lang_tsq lt WHERE p.owner_id = ANY(ARRAY[owners.owner_id]) AND p.schema_id = ANY(ARRAY[schemas.schema_id])
            AND lt.config = p.lexical_language
            AND (p.search_tsv @@ $15::tsquery)
             AND (p.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM proxiima_core.live_memory m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))) ORDER BY p.owner_id, p.schema_id, p.memory_id DESC LIMIT LEAST($2::bigint * 4, 4000)) page ORDER BY page.t DESC LIMIT LEAST($2::bigint * 4, 4000))
         SELECT tp.t, tp.schema_id, tp.lexical_score, (admitted.ok IS NOT NULL) AS admitted
           FROM top_proj tp
           LEFT JOIN LATERAL (SELECT 1 AS ok FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = tp.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle)) LIMIT 1) admitted ON true
          ORDER BY tp.t DESC' ELSE 'WITH lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, $1) AS tsq
               FROM proxiima_core.lexical_languages l
         ), top_proj AS MATERIALIZED (
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    0.50 + LEAST(COALESCE(ts_rank_cd(p.search_tsv, lt.tsq, 32), 0.0), 1.0) * 0.50,
                    0.0
                )::real AS lexical_score
           FROM proxiima_core.projection p, lang_tsq lt WHERE p.owner_id = ANY($7::uuid[]) AND p.schema_id = ANY($8::text[])
            AND lt.config = p.lexical_language
            AND (p.search_tsv @@ $15::tsquery)
             AND (p.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM proxiima_core.live_memory m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))) ORDER BY lexical_score DESC, p.memory_id DESC LIMIT LEAST($2::bigint * 4, 4000))
         SELECT tp.t, tp.schema_id, tp.lexical_score, (admitted.ok IS NOT NULL) AS admitted
           FROM top_proj tp
           LEFT JOIN LATERAL (SELECT 1 AS ok FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = tp.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle)) LIMIT 1) admitted ON true
          ORDER BY tp.lexical_score DESC, tp.t DESC' END USING analyzed, stage_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until, exact_tsq, rescue_tsq, word_tsqs LOOP
        stage_seen := stage_seen + 1;
        IF rec.admitted THEN
            out_t := array_append(out_t, rec.t);
            out_schema := array_append(out_schema, rec.schema_id);
            out_score := array_append(out_score, rec.lexical_score);
            EXIT WHEN cardinality(out_t) >= stage_limit;
        END IF;
    END LOOP;
    IF cardinality(out_t) >= stage_limit OR stage_seen < LEAST(stage_limit * 4, 4000) THEN
        RETURN QUERY SELECT u.t, u.schema_id, u.lexical_score
                       FROM unnest(out_t, out_schema, out_score) WITH ORDINALITY AS u(t, schema_id, lexical_score, ord)
                      ORDER BY u.ord;
        stage_count := cardinality(out_t);
    ELSE
        RETURN QUERY EXECUTE CASE WHEN do_recency THEN 'WITH lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, $1) AS tsq
               FROM proxiima_core.lexical_languages l
         ) SELECT page.t, page.schema_id, page.lexical_score
               FROM (SELECT DISTINCT unnest($7::uuid[]) AS owner_id) owners
              CROSS JOIN (SELECT DISTINCT unnest($8::text[]) AS schema_id) schemas
              CROSS JOIN LATERAL (
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    0.50 + LEAST(COALESCE(ts_rank_cd(p.search_tsv, lt.tsq, 32), 0.0), 1.0) * 0.50,
                    0.0
                )::real AS lexical_score
           FROM proxiima_core.projection p, lang_tsq lt WHERE p.owner_id = ANY(ARRAY[owners.owner_id]) AND p.schema_id = ANY(ARRAY[schemas.schema_id])
            AND lt.config = p.lexical_language
            AND (p.search_tsv @@ $15::tsquery)
             AND (p.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM proxiima_core.live_memory m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))) AND EXISTS (SELECT 1 FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = p.memory_id AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle))) ORDER BY p.owner_id, p.schema_id, p.memory_id DESC LIMIT $2::bigint) page ORDER BY page.t DESC LIMIT $2::bigint' ELSE 'WITH lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, $1) AS tsq
               FROM proxiima_core.lexical_languages l
         )
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    0.50 + LEAST(COALESCE(ts_rank_cd(p.search_tsv, lt.tsq, 32), 0.0), 1.0) * 0.50,
                    0.0
                )::real AS lexical_score
           FROM proxiima_core.projection p, lang_tsq lt WHERE p.owner_id = ANY($7::uuid[]) AND p.schema_id = ANY($8::text[])
            AND lt.config = p.lexical_language
            AND (p.search_tsv @@ $15::tsquery)
             AND (p.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM proxiima_core.live_memory m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))) AND EXISTS (SELECT 1 FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = p.memory_id AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle)))
          ORDER BY lexical_score DESC, p.memory_id DESC
          LIMIT $2' END USING analyzed, stage_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until, exact_tsq, rescue_tsq, word_tsqs;
        GET DIAGNOSTICS stage_count = ROW_COUNT;
    END IF;
    exact_count := stage_count;
END IF;
IF do_recency OR NOT do_rescue OR exact_count >= candidate_limit THEN
    RETURN;
END IF;
rescue_tsq := COALESCE(
                        (SELECT proxiima_core.tsquery_or_agg(NULLIF(replace(plainto_tsquery(l.config, analyzed)::text, ' & ', ' | '), '')::tsquery ORDER BY l.config)
                           FROM proxiima_core.lexical_languages l),
                        NULLIF(replace(plainto_tsquery(proxiima_core.lexical_config(), analyzed)::text, ' & ', ' | '), '')::tsquery
                    );
IF rescue_tsq IS NULL OR tsquerysend(rescue_tsq) IS NOT DISTINCT FROM tsquerysend(exact_tsq) THEN
    RETURN;
END IF;
word_tsqs := ARRAY(SELECT word.tsq
                             FROM (SELECT COALESCE(
                        (SELECT proxiima_core.tsquery_or_agg(NULLIF(replace(plainto_tsquery(l.config, split.word)::text, ' & ', ' | '), '')::tsquery ORDER BY l.config)
                           FROM proxiima_core.lexical_languages l),
                        NULLIF(replace(plainto_tsquery(proxiima_core.lexical_config(), split.word)::text, ' & ', ' | '), '')::tsquery
                    ) AS tsq, split.place
                                     FROM regexp_split_to_table(analyzed, '\s+')
                                          WITH ORDINALITY AS split(word, place)) word
                            WHERE word.tsq IS NOT NULL
                            GROUP BY word.tsq, tsquerysend(word.tsq)
                            ORDER BY min(word.place)
                            LIMIT 32);
stage_limit := candidate_limit - exact_count;
    stage_seen := 0;
    out_t := ARRAY[]::uuid[];
    out_schema := ARRAY[]::text[];
    out_score := ARRAY[]::real[];
    FOR rec IN EXECUTE 'WITH matched AS MATERIALIZED (SELECT p.memory_id, p.schema_id, NULL::real AS exact_score,
                (0::bigint + CASE WHEN p.search_tsv @@ ($17::tsquery[])[1] THEN 1 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[2] THEN 2 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[3] THEN 4 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[4] THEN 8 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[5] THEN 16 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[6] THEN 32 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[7] THEN 64 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[8] THEN 128 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[9] THEN 256 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[10] THEN 512 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[11] THEN 1024 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[12] THEN 2048 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[13] THEN 4096 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[14] THEN 8192 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[15] THEN 16384 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[16] THEN 32768 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[17] THEN 65536 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[18] THEN 131072 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[19] THEN 262144 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[20] THEN 524288 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[21] THEN 1048576 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[22] THEN 2097152 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[23] THEN 4194304 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[24] THEN 8388608 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[25] THEN 16777216 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[26] THEN 33554432 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[27] THEN 67108864 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[28] THEN 134217728 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[29] THEN 268435456 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[30] THEN 536870912 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[31] THEN 1073741824 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[32] THEN 2147483648 ELSE 0 END) AS words,
                (p.owner_id = ANY((SELECT COALESCE(NULLIF(current_setting(''app.read_abstraction'', true), '''')::uuid[], ''{}''))::uuid[])
                 AND p.owner_id = ANY((SELECT COALESCE(NULLIF(current_setting(''app.read_perspective'', true), '''')::uuid[], ''{}''))::uuid[])) AS counted
           FROM proxiima_core.projection p WHERE p.owner_id = ANY($7::uuid[]) AND p.schema_id = ANY($8::text[])
            AND ($16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery AND NOT COALESCE(p.search_tsv @@ $15::tsquery, false))
             AND (p.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM proxiima_core.live_memory m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t)))))), word_sets AS MATERIALIZED (
             SELECT words, count(*) FILTER (WHERE counted AND exact_score IS NULL) AS rows
               FROM matched GROUP BY words
         ), word_weights AS MATERIALIZED (
             SELECT place, ln(1 + GREATEST(max(held) OVER (), 1)::float8 / GREATEST(held, 1)) AS weight
               FROM (SELECT place,
                            sum(rows) FILTER (WHERE words & (1::bigint << place) <> 0) AS held
                       FROM word_sets CROSS JOIN generate_series(0, cardinality($17::tsquery[]) - 1) AS place
                      GROUP BY place) counted
         ), word_shares AS MATERIALIZED (
             SELECT words, sum(weight) / (SELECT sum(weight) FROM word_weights) AS share
               FROM word_sets JOIN word_weights ON words & (1::bigint << place) <> 0
              GROUP BY words
         ), top_proj AS MATERIALIZED (
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    p.exact_score,
                    CASE WHEN p.words IS NOT NULL
                         THEN 0.25 + CASE WHEN p.exact_score IS NULL
                                             THEN COALESCE(s.share, 0.0)
                                             ELSE 1.0 END * 0.20 END,
                    0.0
                )::real AS lexical_score
           FROM matched p
           LEFT JOIN word_shares s ON s.words = p.words
          WHERE true ORDER BY lexical_score DESC, p.memory_id DESC LIMIT LEAST($2::bigint * 4, 4000))
         SELECT tp.t, tp.schema_id, tp.lexical_score, (admitted.ok IS NOT NULL) AS admitted
           FROM top_proj tp
           LEFT JOIN LATERAL (SELECT 1 AS ok FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = tp.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle)) LIMIT 1) admitted ON true
          ORDER BY tp.lexical_score DESC, tp.t DESC' USING analyzed, stage_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until, exact_tsq, rescue_tsq, word_tsqs LOOP
        stage_seen := stage_seen + 1;
        IF rec.admitted THEN
            out_t := array_append(out_t, rec.t);
            out_schema := array_append(out_schema, rec.schema_id);
            out_score := array_append(out_score, rec.lexical_score);
            EXIT WHEN cardinality(out_t) >= stage_limit;
        END IF;
    END LOOP;
    IF cardinality(out_t) >= stage_limit OR stage_seen < LEAST(stage_limit * 4, 4000) THEN
        RETURN QUERY SELECT u.t, u.schema_id, u.lexical_score
                       FROM unnest(out_t, out_schema, out_score) WITH ORDINALITY AS u(t, schema_id, lexical_score, ord)
                      ORDER BY u.ord;
        stage_count := cardinality(out_t);
    ELSE
        RETURN QUERY EXECUTE 'WITH matched AS MATERIALIZED (SELECT p.memory_id, p.schema_id, NULL::real AS exact_score,
                (0::bigint + CASE WHEN p.search_tsv @@ ($17::tsquery[])[1] THEN 1 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[2] THEN 2 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[3] THEN 4 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[4] THEN 8 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[5] THEN 16 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[6] THEN 32 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[7] THEN 64 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[8] THEN 128 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[9] THEN 256 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[10] THEN 512 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[11] THEN 1024 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[12] THEN 2048 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[13] THEN 4096 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[14] THEN 8192 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[15] THEN 16384 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[16] THEN 32768 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[17] THEN 65536 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[18] THEN 131072 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[19] THEN 262144 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[20] THEN 524288 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[21] THEN 1048576 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[22] THEN 2097152 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[23] THEN 4194304 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[24] THEN 8388608 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[25] THEN 16777216 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[26] THEN 33554432 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[27] THEN 67108864 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[28] THEN 134217728 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[29] THEN 268435456 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[30] THEN 536870912 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[31] THEN 1073741824 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[32] THEN 2147483648 ELSE 0 END) AS words,
                (p.owner_id = ANY((SELECT COALESCE(NULLIF(current_setting(''app.read_abstraction'', true), '''')::uuid[], ''{}''))::uuid[])
                 AND p.owner_id = ANY((SELECT COALESCE(NULLIF(current_setting(''app.read_perspective'', true), '''')::uuid[], ''{}''))::uuid[])) AS counted
           FROM proxiima_core.projection p WHERE p.owner_id = ANY($7::uuid[]) AND p.schema_id = ANY($8::text[])
            AND ($16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery AND NOT COALESCE(p.search_tsv @@ $15::tsquery, false))
             AND (p.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM proxiima_core.live_memory m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t)))))), word_sets AS MATERIALIZED (
             SELECT words, count(*) FILTER (WHERE counted AND exact_score IS NULL) AS rows
               FROM matched GROUP BY words
         ), word_weights AS MATERIALIZED (
             SELECT place, ln(1 + GREATEST(max(held) OVER (), 1)::float8 / GREATEST(held, 1)) AS weight
               FROM (SELECT place,
                            sum(rows) FILTER (WHERE words & (1::bigint << place) <> 0) AS held
                       FROM word_sets CROSS JOIN generate_series(0, cardinality($17::tsquery[]) - 1) AS place
                      GROUP BY place) counted
         ), word_shares AS MATERIALIZED (
             SELECT words, sum(weight) / (SELECT sum(weight) FROM word_weights) AS share
               FROM word_sets JOIN word_weights ON words & (1::bigint << place) <> 0
              GROUP BY words
         )
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    p.exact_score,
                    CASE WHEN p.words IS NOT NULL
                         THEN 0.25 + CASE WHEN p.exact_score IS NULL
                                             THEN COALESCE(s.share, 0.0)
                                             ELSE 1.0 END * 0.20 END,
                    0.0
                )::real AS lexical_score
           FROM matched p
           LEFT JOIN word_shares s ON s.words = p.words
          WHERE true AND EXISTS (SELECT 1 FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = p.memory_id AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle)))
          ORDER BY lexical_score DESC, p.memory_id DESC
          LIMIT $2' USING analyzed, stage_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until, exact_tsq, rescue_tsq, word_tsqs;
        GET DIAGNOSTICS stage_count = ROW_COUNT;
    END IF;
END;
END
$candidate_function$;$generated_function$;
REVOKE ALL ON FUNCTION proxiima_core.search_lexical_candidates(text, bigint, text[], timestamp with time zone, timestamp with time zone, uuid, uuid[], text[], boolean, boolean, boolean, text, boolean, timestamp with time zone, timestamp with time zone) FROM PUBLIC;
EXECUTE format('SET LOCAL ROLE %I', original_role);
REVOKE CREATE ON SCHEMA proxiima_core FROM proxiima_search;
END
$install_candidate$;

DO $install_candidate$
DECLARE original_role name := current_user;
BEGIN
GRANT USAGE, CREATE ON SCHEMA proxiima_core TO proxiima_search;
GRANT SELECT ON proxiima_core.agent_derivation_v1, proxiima_core.agent_note_v1, proxiima_core.decision_v1, proxiima_core.interpretation_v1, proxiima_core.lexical_default, proxiima_core.lexical_languages, proxiima_core.memory, proxiima_core.memory_head, proxiima_core.projection, proxiima_core.upload_v1, proxiima_core.utterance_v1 TO proxiima_search;
PERFORM proxiima_core.install_reader_policy('proxiima_core.projection', 'proxiima_search_candidates', 'proxiima_search');
PERFORM proxiima_core.install_reader_policy('proxiima_core.agent_derivation_v1', 'proxiima_search_candidates', 'proxiima_search');
PERFORM proxiima_core.install_reader_policy('proxiima_core.agent_note_v1', 'proxiima_search_candidates', 'proxiima_search');
PERFORM proxiima_core.install_reader_policy('proxiima_core.decision_v1', 'proxiima_search_candidates', 'proxiima_search');
PERFORM proxiima_core.install_reader_policy('proxiima_core.interpretation_v1', 'proxiima_search_candidates', 'proxiima_search');
PERFORM proxiima_core.install_reader_policy('proxiima_core.upload_v1', 'proxiima_search_candidates', 'proxiima_search');
PERFORM proxiima_core.install_reader_policy('proxiima_core.utterance_v1', 'proxiima_search_candidates', 'proxiima_search');
SET LOCAL ROLE proxiima_search;
EXECUTE $generated_function$DROP FUNCTION IF EXISTS proxiima_core.search_substring_candidates(text, bigint, text[], timestamp with time zone, timestamp with time zone, uuid, uuid[], text[], boolean, boolean, boolean, text, boolean);
CREATE OR REPLACE FUNCTION proxiima_core.search_substring_candidates(query_text text, candidate_limit bigint, requested_tags text[], since_time timestamptz, until_time timestamptz, before_id uuid, requested_owners uuid[], requested_schemas text[], rescue boolean, recency boolean, heads_only boolean, requested_kind text, tag_all boolean, observed_since timestamptz DEFAULT NULL, observed_until timestamptz DEFAULT NULL)
RETURNS TABLE(t uuid, lexical_score real)
LANGUAGE plpgsql SECURITY DEFINER
SET search_path TO pg_catalog, pg_temp
AS $candidate_function$
BEGIN
PERFORM proxiima_core.assert_search_scope(requested_owners);
IF candidate_limit IS NULL OR candidate_limit < 1 OR candidate_limit > 1000 THEN
RAISE EXCEPTION 'candidate limit must be between 1 and 1000' USING ERRCODE = 'PX002';
END IF;
DECLARE legs text[] := ARRAY[]::text[];
BEGIN
IF requested_schemas && ARRAY['core/agent-derivation-v1']::text[] THEN legs := legs || '(SELECT * FROM (
         WITH eligible_memory AS MATERIALIZED (
             SELECT source.t, source.handle, source.kind, source.owner_id, source.schema_id,
                    source.occurred_at
               FROM proxiima_core.live_memory source
              WHERE source.owner_id = ANY($7::uuid[])
                AND source.schema_id = ANY($8::text[])
                AND source.schema_id = ANY(ARRAY[''core/agent-derivation-v1'']::text[])
         )
         SELECT m.t AS t,
                0.25::real AS lexical_score
           FROM eligible_memory m
           JOIN proxiima_core.agent_derivation_v1 c
             ON c.t = m.t
            AND (lower(proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(c.title, ''''), NULLIF(c.body, ''''), proxiima_core.lexical_text_array(c.tags)])) LIKE $1 ESCAPE ''\'')
             AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN c.tags @> $3::text[] ELSE c.tags && $3::text[] END)
          WHERE EXISTS (SELECT 1 FROM eligible_memory)
             AND EXISTS (SELECT 1 FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = m.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle AND authorized_head.schema_id = ANY(ARRAY[''core/agent-derivation-v1'']::text[]))))
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) <= $5)
            AND ($6::uuid IS NULL OR m.t < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0 OR (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
         ) leg)'::text; END IF;
IF requested_schemas && ARRAY['core/agent-note-v1']::text[] THEN legs := legs || '(SELECT * FROM (
         WITH eligible_memory AS MATERIALIZED (
             SELECT source.t, source.handle, source.kind, source.owner_id, source.schema_id,
                    source.occurred_at
               FROM proxiima_core.live_memory source
              WHERE source.owner_id = ANY($7::uuid[])
                AND source.schema_id = ANY($8::text[])
                AND source.schema_id = ANY(ARRAY[''core/agent-note-v1'']::text[])
         )
         SELECT m.t AS t,
                0.25::real AS lexical_score
           FROM eligible_memory m
           JOIN proxiima_core.agent_note_v1 c
             ON c.t = m.t
            AND (lower(proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(c.title, ''''), NULLIF(c.body, ''''), proxiima_core.lexical_text_array(c.tags)])) LIKE $1 ESCAPE ''\'')
             AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN c.tags @> $3::text[] ELSE c.tags && $3::text[] END)
          WHERE EXISTS (SELECT 1 FROM eligible_memory)
             AND EXISTS (SELECT 1 FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = m.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle AND authorized_head.schema_id = ANY(ARRAY[''core/agent-note-v1'']::text[]))))
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) <= $5)
            AND ($6::uuid IS NULL OR m.t < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0 OR (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
         ) leg)'::text; END IF;
IF requested_schemas && ARRAY['core/decision-v1']::text[] THEN legs := legs || '(SELECT * FROM (
         WITH eligible_memory AS MATERIALIZED (
             SELECT source.t, source.handle, source.kind, source.owner_id, source.schema_id,
                    source.occurred_at
               FROM proxiima_core.live_memory source
              WHERE source.owner_id = ANY($7::uuid[])
                AND source.schema_id = ANY($8::text[])
                AND source.schema_id = ANY(ARRAY[''core/decision-v1'']::text[])
         )
         SELECT m.t AS t,
                0.25::real AS lexical_score
           FROM eligible_memory m
           JOIN proxiima_core.decision_v1 c
             ON c.t = m.t
            AND (lower(proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(c.statement, ''''), NULLIF(c.given_text, '''')])) LIKE $1 ESCAPE ''\'')
             AND $3::text[] IS NULL
          WHERE EXISTS (SELECT 1 FROM eligible_memory)
             AND EXISTS (SELECT 1 FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = m.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle AND authorized_head.schema_id = ANY(ARRAY[''core/decision-v1'']::text[]))))
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) <= $5)
            AND ($6::uuid IS NULL OR m.t < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0 OR (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
         ) leg)'::text; END IF;
IF requested_schemas && ARRAY['core/interpretation-v1']::text[] THEN legs := legs || '(SELECT * FROM (
         WITH eligible_memory AS MATERIALIZED (
             SELECT source.t, source.handle, source.kind, source.owner_id, source.schema_id,
                    source.occurred_at
               FROM proxiima_core.live_memory source
              WHERE source.owner_id = ANY($7::uuid[])
                AND source.schema_id = ANY($8::text[])
                AND source.schema_id = ANY(ARRAY[''core/interpretation-v1'']::text[])
         )
         SELECT m.t AS t,
                0.25::real AS lexical_score
           FROM eligible_memory m
           JOIN proxiima_core.interpretation_v1 c
             ON c.t = m.t
            AND (lower(proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(c.claim, '''')])) LIKE $1 ESCAPE ''\'')
             AND $3::text[] IS NULL
          WHERE EXISTS (SELECT 1 FROM eligible_memory)
             AND EXISTS (SELECT 1 FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = m.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle AND authorized_head.schema_id = ANY(ARRAY[''core/interpretation-v1'']::text[]))))
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) <= $5)
            AND ($6::uuid IS NULL OR m.t < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0 OR (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
         ) leg)'::text; END IF;
IF requested_schemas && ARRAY['core/upload-v1']::text[] THEN legs := legs || '(SELECT * FROM (
         WITH eligible_memory AS MATERIALIZED (
             SELECT source.t, source.handle, source.kind, source.owner_id, source.schema_id,
                    source.occurred_at
               FROM proxiima_core.live_memory source
              WHERE source.owner_id = ANY($7::uuid[])
                AND source.schema_id = ANY($8::text[])
                AND source.schema_id = ANY(ARRAY[''core/upload-v1'']::text[])
         )
         SELECT m.t AS t,
                0.25::real AS lexical_score
           FROM eligible_memory m
           JOIN proxiima_core.upload_v1 c
             ON c.t = m.t
            AND (lower(proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(c.filename, '''')])) LIKE $1 ESCAPE ''\'')
             AND $3::text[] IS NULL
          WHERE EXISTS (SELECT 1 FROM eligible_memory)
             AND EXISTS (SELECT 1 FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = m.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle AND authorized_head.schema_id = ANY(ARRAY[''core/upload-v1'']::text[]))))
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) <= $5)
            AND ($6::uuid IS NULL OR m.t < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0 OR (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
         ) leg)'::text; END IF;
IF requested_schemas && ARRAY['core/utterance-v1']::text[] THEN legs := legs || '(SELECT * FROM (
         WITH eligible_memory AS MATERIALIZED (
             SELECT source.t, source.handle, source.kind, source.owner_id, source.schema_id,
                    source.occurred_at
               FROM proxiima_core.live_memory source
              WHERE source.owner_id = ANY($7::uuid[])
                AND source.schema_id = ANY($8::text[])
                AND source.schema_id = ANY(ARRAY[''core/utterance-v1'']::text[])
         )
         SELECT m.t AS t,
                0.25::real AS lexical_score
           FROM eligible_memory m
           JOIN proxiima_core.utterance_v1 c
             ON c.t = m.t
            AND (lower(proxiima_core.lexical_join(VARIADIC ARRAY[NULLIF(c.text, '''')])) LIKE $1 ESCAPE ''\'')
             AND $3::text[] IS NULL
          WHERE EXISTS (SELECT 1 FROM eligible_memory)
             AND EXISTS (SELECT 1 FROM proxiima_core.live_memory authorized_memory WHERE authorized_memory.t = m.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.memory_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle AND authorized_head.schema_id = ANY(ARRAY[''core/utterance-v1'']::text[]))))
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) <= $5)
            AND ($6::uuid IS NULL OR m.t < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0 OR (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))
         ) leg)'::text; END IF;
IF cardinality(legs) = 0 THEN RETURN; END IF;
RETURN QUERY EXECUTE 'SELECT s.t, s.lexical_score FROM (' || array_to_string(legs, ' UNION ALL ') || ') s' || CASE WHEN recency THEN ' ORDER BY s.t DESC' ELSE ' ORDER BY s.lexical_score DESC, s.t DESC' END || ' LIMIT $2' USING query_text, candidate_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until;
END;
END
$candidate_function$;$generated_function$;
REVOKE ALL ON FUNCTION proxiima_core.search_substring_candidates(text, bigint, text[], timestamp with time zone, timestamp with time zone, uuid, uuid[], text[], boolean, boolean, boolean, text, boolean, timestamp with time zone, timestamp with time zone) FROM PUBLIC;
EXECUTE format('SET LOCAL ROLE %I', original_role);
REVOKE CREATE ON SCHEMA proxiima_core FROM proxiima_search;
END
$install_candidate$;
DO $install_candidate$
DECLARE original_role name := current_user;
BEGIN
GRANT USAGE, CREATE ON SCHEMA proxiima_core TO proxiima_search;
GRANT SELECT ON proxiima_core.goal, proxiima_core.goal_head, proxiima_core.goal_projection, proxiima_core.lexical_default, proxiima_core.lexical_languages TO proxiima_search;
PERFORM proxiima_core.install_reader_policy('proxiima_core.goal_projection', 'proxiima_search_candidates', 'proxiima_search');
SET LOCAL ROLE proxiima_search;
EXECUTE $generated_function$DROP FUNCTION IF EXISTS proxiima_core.goal_lexical_candidates(text, bigint, text[], timestamp with time zone, timestamp with time zone, uuid, uuid[], text[], boolean, boolean, boolean, text, boolean);
CREATE OR REPLACE FUNCTION proxiima_core.goal_lexical_candidates(query_text text, candidate_limit bigint, requested_tags text[], since_time timestamptz, until_time timestamptz, before_id uuid, requested_owners uuid[], requested_schemas text[], rescue boolean, recency boolean, heads_only boolean, requested_kind text, tag_all boolean, observed_since timestamptz DEFAULT NULL, observed_until timestamptz DEFAULT NULL)
RETURNS TABLE(t uuid, schema_id text, lexical_score real)
LANGUAGE plpgsql STABLE SECURITY DEFINER
SET search_path TO pg_catalog, pg_temp
AS $candidate_function$
BEGIN
PERFORM proxiima_core.assert_goal_search_scope(requested_owners);
IF candidate_limit IS NULL OR candidate_limit < 1 OR candidate_limit > 1000 THEN
RAISE EXCEPTION 'candidate limit must be between 1 and 1000' USING ERRCODE = 'PX002';
END IF;
DECLARE
    analyzed text := proxiima_core.lexical_query_text(proxiima_core.lexical_config(), proxiima_core.lexical_scrub(query_text));
    exact_tsq tsquery := COALESCE(
                        (SELECT proxiima_core.tsquery_or_agg(websearch_to_tsquery(l.config, analyzed) ORDER BY l.config)
                           FROM proxiima_core.lexical_languages l),
                        websearch_to_tsquery(proxiima_core.lexical_config(), analyzed)
                    );
    rescue_tsq tsquery;
    word_tsqs tsquery[];
    exact_count bigint := 0;
    do_rescue boolean := COALESCE(rescue, false);
    do_recency boolean := COALESCE(recency, false);
    stage_limit bigint;
    stage_seen bigint;
    stage_count bigint;
    out_t uuid[];
    out_schema text[];
    out_score real[];
    rec record;
BEGIN
IF do_recency AND do_rescue THEN
    rescue_tsq := COALESCE(
                        (SELECT proxiima_core.tsquery_or_agg(NULLIF(replace(plainto_tsquery(l.config, analyzed)::text, ' & ', ' | '), '')::tsquery ORDER BY l.config)
                           FROM proxiima_core.lexical_languages l),
                        NULLIF(replace(plainto_tsquery(proxiima_core.lexical_config(), analyzed)::text, ' & ', ' | '), '')::tsquery
                    );
    IF rescue_tsq IS NOT NULL AND tsquerysend(rescue_tsq) IS DISTINCT FROM tsquerysend(exact_tsq) THEN
        stage_limit := candidate_limit;
    stage_seen := 0;
    out_t := ARRAY[]::uuid[];
    out_schema := ARRAY[]::text[];
    out_score := ARRAY[]::real[];
    FOR rec IN EXECUTE 'WITH lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, $1) AS tsq
               FROM proxiima_core.lexical_languages l
         ), top_proj AS MATERIALIZED ( SELECT page.t, page.schema_id, page.lexical_score
               FROM (SELECT DISTINCT unnest($7::uuid[]) AS owner_id) owners
              CROSS JOIN (SELECT DISTINCT unnest($8::text[]) AS schema_id) schemas
              CROSS JOIN LATERAL (
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    CASE WHEN p.search_tsv @@ $15::tsquery
                         THEN 0.50 + LEAST(COALESCE(ts_rank_cd(p.search_tsv, lt.tsq, 32), 0.0), 1.0) * 0.50
                         ELSE 0.0 END, CASE WHEN $16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery
                    THEN 0.25 + LEAST(COALESCE(ts_rank(p.search_tsv, $16::tsquery, 33), 0.0) * 100.0, 1.0) * 0.20
                    ELSE 0.0 END,
                    0.0
                )::real AS lexical_score
           FROM proxiima_core.goal_projection p, lang_tsq lt WHERE p.owner_id = ANY(ARRAY[owners.owner_id]) AND p.schema_id = ANY(ARRAY[schemas.schema_id])
            AND lt.config = p.lexical_language
            AND (p.search_tsv @@ $15::tsquery OR ($16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery))
             AND (p.owner_id = ANY((SELECT proxiima_core.goal_search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))) ORDER BY p.owner_id, p.schema_id, p.memory_id DESC LIMIT LEAST($2::bigint * 4, 4000)) page ORDER BY page.t DESC LIMIT LEAST($2::bigint * 4, 4000))
         SELECT tp.t, tp.schema_id, tp.lexical_score, (admitted.ok IS NOT NULL) AS admitted
           FROM top_proj tp
           LEFT JOIN LATERAL (SELECT 1 AS ok FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) authorized_memory WHERE authorized_memory.t = tp.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.goal_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle)) LIMIT 1) admitted ON true
          ORDER BY tp.t DESC' USING analyzed, stage_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until, exact_tsq, rescue_tsq, word_tsqs LOOP
        stage_seen := stage_seen + 1;
        IF rec.admitted THEN
            out_t := array_append(out_t, rec.t);
            out_schema := array_append(out_schema, rec.schema_id);
            out_score := array_append(out_score, rec.lexical_score);
            EXIT WHEN cardinality(out_t) >= stage_limit;
        END IF;
    END LOOP;
    IF cardinality(out_t) >= stage_limit OR stage_seen < LEAST(stage_limit * 4, 4000) THEN
        RETURN QUERY SELECT u.t, u.schema_id, u.lexical_score
                       FROM unnest(out_t, out_schema, out_score) WITH ORDINALITY AS u(t, schema_id, lexical_score, ord)
                      ORDER BY u.ord;
        stage_count := cardinality(out_t);
    ELSE
        RETURN QUERY EXECUTE 'WITH lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, $1) AS tsq
               FROM proxiima_core.lexical_languages l
         ) SELECT page.t, page.schema_id, page.lexical_score
               FROM (SELECT DISTINCT unnest($7::uuid[]) AS owner_id) owners
              CROSS JOIN (SELECT DISTINCT unnest($8::text[]) AS schema_id) schemas
              CROSS JOIN LATERAL (
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    CASE WHEN p.search_tsv @@ $15::tsquery
                         THEN 0.50 + LEAST(COALESCE(ts_rank_cd(p.search_tsv, lt.tsq, 32), 0.0), 1.0) * 0.50
                         ELSE 0.0 END, CASE WHEN $16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery
                    THEN 0.25 + LEAST(COALESCE(ts_rank(p.search_tsv, $16::tsquery, 33), 0.0) * 100.0, 1.0) * 0.20
                    ELSE 0.0 END,
                    0.0
                )::real AS lexical_score
           FROM proxiima_core.goal_projection p, lang_tsq lt WHERE p.owner_id = ANY(ARRAY[owners.owner_id]) AND p.schema_id = ANY(ARRAY[schemas.schema_id])
            AND lt.config = p.lexical_language
            AND (p.search_tsv @@ $15::tsquery OR ($16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery))
             AND (p.owner_id = ANY((SELECT proxiima_core.goal_search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))) AND EXISTS (SELECT 1 FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) authorized_memory WHERE authorized_memory.t = p.memory_id AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.goal_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle))) ORDER BY p.owner_id, p.schema_id, p.memory_id DESC LIMIT $2::bigint) page ORDER BY page.t DESC LIMIT $2::bigint' USING analyzed, stage_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until, exact_tsq, rescue_tsq, word_tsqs;
        GET DIAGNOSTICS stage_count = ROW_COUNT;
    END IF;
        RETURN;
    END IF;
END IF;
IF exact_tsq IS NOT NULL AND exact_tsq <> ''::tsquery THEN
    stage_limit := candidate_limit;
    stage_seen := 0;
    out_t := ARRAY[]::uuid[];
    out_schema := ARRAY[]::text[];
    out_score := ARRAY[]::real[];
    FOR rec IN EXECUTE CASE WHEN do_recency THEN 'WITH lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, $1) AS tsq
               FROM proxiima_core.lexical_languages l
         ), top_proj AS MATERIALIZED ( SELECT page.t, page.schema_id, page.lexical_score
               FROM (SELECT DISTINCT unnest($7::uuid[]) AS owner_id) owners
              CROSS JOIN (SELECT DISTINCT unnest($8::text[]) AS schema_id) schemas
              CROSS JOIN LATERAL (
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    0.50 + LEAST(COALESCE(ts_rank_cd(p.search_tsv, lt.tsq, 32), 0.0), 1.0) * 0.50,
                    0.0
                )::real AS lexical_score
           FROM proxiima_core.goal_projection p, lang_tsq lt WHERE p.owner_id = ANY(ARRAY[owners.owner_id]) AND p.schema_id = ANY(ARRAY[schemas.schema_id])
            AND lt.config = p.lexical_language
            AND (p.search_tsv @@ $15::tsquery)
             AND (p.owner_id = ANY((SELECT proxiima_core.goal_search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))) ORDER BY p.owner_id, p.schema_id, p.memory_id DESC LIMIT LEAST($2::bigint * 4, 4000)) page ORDER BY page.t DESC LIMIT LEAST($2::bigint * 4, 4000))
         SELECT tp.t, tp.schema_id, tp.lexical_score, (admitted.ok IS NOT NULL) AS admitted
           FROM top_proj tp
           LEFT JOIN LATERAL (SELECT 1 AS ok FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) authorized_memory WHERE authorized_memory.t = tp.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.goal_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle)) LIMIT 1) admitted ON true
          ORDER BY tp.t DESC' ELSE 'WITH lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, $1) AS tsq
               FROM proxiima_core.lexical_languages l
         ), top_proj AS MATERIALIZED (
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    0.50 + LEAST(COALESCE(ts_rank_cd(p.search_tsv, lt.tsq, 32), 0.0), 1.0) * 0.50,
                    0.0
                )::real AS lexical_score
           FROM proxiima_core.goal_projection p, lang_tsq lt WHERE p.owner_id = ANY($7::uuid[]) AND p.schema_id = ANY($8::text[])
            AND lt.config = p.lexical_language
            AND (p.search_tsv @@ $15::tsquery)
             AND (p.owner_id = ANY((SELECT proxiima_core.goal_search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))) ORDER BY lexical_score DESC, p.memory_id DESC LIMIT LEAST($2::bigint * 4, 4000))
         SELECT tp.t, tp.schema_id, tp.lexical_score, (admitted.ok IS NOT NULL) AS admitted
           FROM top_proj tp
           LEFT JOIN LATERAL (SELECT 1 AS ok FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) authorized_memory WHERE authorized_memory.t = tp.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.goal_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle)) LIMIT 1) admitted ON true
          ORDER BY tp.lexical_score DESC, tp.t DESC' END USING analyzed, stage_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until, exact_tsq, rescue_tsq, word_tsqs LOOP
        stage_seen := stage_seen + 1;
        IF rec.admitted THEN
            out_t := array_append(out_t, rec.t);
            out_schema := array_append(out_schema, rec.schema_id);
            out_score := array_append(out_score, rec.lexical_score);
            EXIT WHEN cardinality(out_t) >= stage_limit;
        END IF;
    END LOOP;
    IF cardinality(out_t) >= stage_limit OR stage_seen < LEAST(stage_limit * 4, 4000) THEN
        RETURN QUERY SELECT u.t, u.schema_id, u.lexical_score
                       FROM unnest(out_t, out_schema, out_score) WITH ORDINALITY AS u(t, schema_id, lexical_score, ord)
                      ORDER BY u.ord;
        stage_count := cardinality(out_t);
    ELSE
        RETURN QUERY EXECUTE CASE WHEN do_recency THEN 'WITH lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, $1) AS tsq
               FROM proxiima_core.lexical_languages l
         ) SELECT page.t, page.schema_id, page.lexical_score
               FROM (SELECT DISTINCT unnest($7::uuid[]) AS owner_id) owners
              CROSS JOIN (SELECT DISTINCT unnest($8::text[]) AS schema_id) schemas
              CROSS JOIN LATERAL (
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    0.50 + LEAST(COALESCE(ts_rank_cd(p.search_tsv, lt.tsq, 32), 0.0), 1.0) * 0.50,
                    0.0
                )::real AS lexical_score
           FROM proxiima_core.goal_projection p, lang_tsq lt WHERE p.owner_id = ANY(ARRAY[owners.owner_id]) AND p.schema_id = ANY(ARRAY[schemas.schema_id])
            AND lt.config = p.lexical_language
            AND (p.search_tsv @@ $15::tsquery)
             AND (p.owner_id = ANY((SELECT proxiima_core.goal_search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))) AND EXISTS (SELECT 1 FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) authorized_memory WHERE authorized_memory.t = p.memory_id AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.goal_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle))) ORDER BY p.owner_id, p.schema_id, p.memory_id DESC LIMIT $2::bigint) page ORDER BY page.t DESC LIMIT $2::bigint' ELSE 'WITH lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, $1) AS tsq
               FROM proxiima_core.lexical_languages l
         )
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    0.50 + LEAST(COALESCE(ts_rank_cd(p.search_tsv, lt.tsq, 32), 0.0), 1.0) * 0.50,
                    0.0
                )::real AS lexical_score
           FROM proxiima_core.goal_projection p, lang_tsq lt WHERE p.owner_id = ANY($7::uuid[]) AND p.schema_id = ANY($8::text[])
            AND lt.config = p.lexical_language
            AND (p.search_tsv @@ $15::tsquery)
             AND (p.owner_id = ANY((SELECT proxiima_core.goal_search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))))) AND EXISTS (SELECT 1 FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) authorized_memory WHERE authorized_memory.t = p.memory_id AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.goal_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle)))
          ORDER BY lexical_score DESC, p.memory_id DESC
          LIMIT $2' END USING analyzed, stage_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until, exact_tsq, rescue_tsq, word_tsqs;
        GET DIAGNOSTICS stage_count = ROW_COUNT;
    END IF;
    exact_count := stage_count;
END IF;
IF do_recency OR NOT do_rescue OR exact_count >= candidate_limit THEN
    RETURN;
END IF;
rescue_tsq := COALESCE(
                        (SELECT proxiima_core.tsquery_or_agg(NULLIF(replace(plainto_tsquery(l.config, analyzed)::text, ' & ', ' | '), '')::tsquery ORDER BY l.config)
                           FROM proxiima_core.lexical_languages l),
                        NULLIF(replace(plainto_tsquery(proxiima_core.lexical_config(), analyzed)::text, ' & ', ' | '), '')::tsquery
                    );
IF rescue_tsq IS NULL OR tsquerysend(rescue_tsq) IS NOT DISTINCT FROM tsquerysend(exact_tsq) THEN
    RETURN;
END IF;
word_tsqs := ARRAY(SELECT word.tsq
                             FROM (SELECT COALESCE(
                        (SELECT proxiima_core.tsquery_or_agg(NULLIF(replace(plainto_tsquery(l.config, split.word)::text, ' & ', ' | '), '')::tsquery ORDER BY l.config)
                           FROM proxiima_core.lexical_languages l),
                        NULLIF(replace(plainto_tsquery(proxiima_core.lexical_config(), split.word)::text, ' & ', ' | '), '')::tsquery
                    ) AS tsq, split.place
                                     FROM regexp_split_to_table(analyzed, '\s+')
                                          WITH ORDINALITY AS split(word, place)) word
                            WHERE word.tsq IS NOT NULL
                            GROUP BY word.tsq, tsquerysend(word.tsq)
                            ORDER BY min(word.place)
                            LIMIT 32);
stage_limit := candidate_limit - exact_count;
    stage_seen := 0;
    out_t := ARRAY[]::uuid[];
    out_schema := ARRAY[]::text[];
    out_score := ARRAY[]::real[];
    FOR rec IN EXECUTE 'WITH matched AS MATERIALIZED (SELECT p.memory_id, p.schema_id, NULL::real AS exact_score,
                (0::bigint + CASE WHEN p.search_tsv @@ ($17::tsquery[])[1] THEN 1 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[2] THEN 2 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[3] THEN 4 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[4] THEN 8 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[5] THEN 16 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[6] THEN 32 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[7] THEN 64 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[8] THEN 128 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[9] THEN 256 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[10] THEN 512 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[11] THEN 1024 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[12] THEN 2048 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[13] THEN 4096 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[14] THEN 8192 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[15] THEN 16384 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[16] THEN 32768 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[17] THEN 65536 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[18] THEN 131072 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[19] THEN 262144 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[20] THEN 524288 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[21] THEN 1048576 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[22] THEN 2097152 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[23] THEN 4194304 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[24] THEN 8388608 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[25] THEN 16777216 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[26] THEN 33554432 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[27] THEN 67108864 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[28] THEN 134217728 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[29] THEN 268435456 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[30] THEN 536870912 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[31] THEN 1073741824 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[32] THEN 2147483648 ELSE 0 END) AS words,
                (p.owner_id = ANY((SELECT COALESCE(NULLIF(current_setting(''app.read_goal'', true), '''')::uuid[], ''{}''))::uuid[])) AS counted
           FROM proxiima_core.goal_projection p WHERE p.owner_id = ANY($7::uuid[]) AND p.schema_id = ANY($8::text[])
            AND ($16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery AND NOT COALESCE(p.search_tsv @@ $15::tsquery, false))
             AND (p.owner_id = ANY((SELECT proxiima_core.goal_search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t)))))), word_sets AS MATERIALIZED (
             SELECT words, count(*) FILTER (WHERE counted AND exact_score IS NULL) AS rows
               FROM matched GROUP BY words
         ), word_weights AS MATERIALIZED (
             SELECT place, ln(1 + GREATEST(max(held) OVER (), 1)::float8 / GREATEST(held, 1)) AS weight
               FROM (SELECT place,
                            sum(rows) FILTER (WHERE words & (1::bigint << place) <> 0) AS held
                       FROM word_sets CROSS JOIN generate_series(0, cardinality($17::tsquery[]) - 1) AS place
                      GROUP BY place) counted
         ), word_shares AS MATERIALIZED (
             SELECT words, sum(weight) / (SELECT sum(weight) FROM word_weights) AS share
               FROM word_sets JOIN word_weights ON words & (1::bigint << place) <> 0
              GROUP BY words
         ), top_proj AS MATERIALIZED (
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    p.exact_score,
                    CASE WHEN p.words IS NOT NULL
                         THEN 0.25 + CASE WHEN p.exact_score IS NULL
                                             THEN COALESCE(s.share, 0.0)
                                             ELSE 1.0 END * 0.20 END,
                    0.0
                )::real AS lexical_score
           FROM matched p
           LEFT JOIN word_shares s ON s.words = p.words
          WHERE true ORDER BY lexical_score DESC, p.memory_id DESC LIMIT LEAST($2::bigint * 4, 4000))
         SELECT tp.t, tp.schema_id, tp.lexical_score, (admitted.ok IS NOT NULL) AS admitted
           FROM top_proj tp
           LEFT JOIN LATERAL (SELECT 1 AS ok FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) authorized_memory WHERE authorized_memory.t = tp.t AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.goal_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle)) LIMIT 1) admitted ON true
          ORDER BY tp.lexical_score DESC, tp.t DESC' USING analyzed, stage_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until, exact_tsq, rescue_tsq, word_tsqs LOOP
        stage_seen := stage_seen + 1;
        IF rec.admitted THEN
            out_t := array_append(out_t, rec.t);
            out_schema := array_append(out_schema, rec.schema_id);
            out_score := array_append(out_score, rec.lexical_score);
            EXIT WHEN cardinality(out_t) >= stage_limit;
        END IF;
    END LOOP;
    IF cardinality(out_t) >= stage_limit OR stage_seen < LEAST(stage_limit * 4, 4000) THEN
        RETURN QUERY SELECT u.t, u.schema_id, u.lexical_score
                       FROM unnest(out_t, out_schema, out_score) WITH ORDINALITY AS u(t, schema_id, lexical_score, ord)
                      ORDER BY u.ord;
        stage_count := cardinality(out_t);
    ELSE
        RETURN QUERY EXECUTE 'WITH matched AS MATERIALIZED (SELECT p.memory_id, p.schema_id, NULL::real AS exact_score,
                (0::bigint + CASE WHEN p.search_tsv @@ ($17::tsquery[])[1] THEN 1 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[2] THEN 2 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[3] THEN 4 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[4] THEN 8 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[5] THEN 16 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[6] THEN 32 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[7] THEN 64 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[8] THEN 128 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[9] THEN 256 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[10] THEN 512 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[11] THEN 1024 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[12] THEN 2048 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[13] THEN 4096 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[14] THEN 8192 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[15] THEN 16384 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[16] THEN 32768 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[17] THEN 65536 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[18] THEN 131072 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[19] THEN 262144 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[20] THEN 524288 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[21] THEN 1048576 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[22] THEN 2097152 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[23] THEN 4194304 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[24] THEN 8388608 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[25] THEN 16777216 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[26] THEN 33554432 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[27] THEN 67108864 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[28] THEN 134217728 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[29] THEN 268435456 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[30] THEN 536870912 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[31] THEN 1073741824 ELSE 0 END + CASE WHEN p.search_tsv @@ ($17::tsquery[])[32] THEN 2147483648 ELSE 0 END) AS words,
                (p.owner_id = ANY((SELECT COALESCE(NULLIF(current_setting(''app.read_goal'', true), '''')::uuid[], ''{}''))::uuid[])) AS counted
           FROM proxiima_core.goal_projection p WHERE p.owner_id = ANY($7::uuid[]) AND p.schema_id = ANY($8::text[])
            AND ($16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery AND NOT COALESCE(p.search_tsv @@ $15::tsquery, false))
             AND (p.owner_id = ANY((SELECT proxiima_core.goal_search_owner_ids())::uuid[])
                   OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($3::text[] IS NULL OR CASE WHEN $12::boolean THEN p.tag @> $3::text[] ELSE p.tag && $3::text[] END)
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) m WHERE m.t = p.memory_id AND (($13 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) >= $13)
                    AND ($14 IS NULL OR COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t)) <= $14) AND (m.schema_id <> ''core/utterance-v1'' OR m.occurred_at <> proxiima_core.memory_created_at(m.t)))))), word_sets AS MATERIALIZED (
             SELECT words, count(*) FILTER (WHERE counted AND exact_score IS NULL) AS rows
               FROM matched GROUP BY words
         ), word_weights AS MATERIALIZED (
             SELECT place, ln(1 + GREATEST(max(held) OVER (), 1)::float8 / GREATEST(held, 1)) AS weight
               FROM (SELECT place,
                            sum(rows) FILTER (WHERE words & (1::bigint << place) <> 0) AS held
                       FROM word_sets CROSS JOIN generate_series(0, cardinality($17::tsquery[]) - 1) AS place
                      GROUP BY place) counted
         ), word_shares AS MATERIALIZED (
             SELECT words, sum(weight) / (SELECT sum(weight) FROM word_weights) AS share
               FROM word_sets JOIN word_weights ON words & (1::bigint << place) <> 0
              GROUP BY words
         )
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    p.exact_score,
                    CASE WHEN p.words IS NOT NULL
                         THEN 0.25 + CASE WHEN p.exact_score IS NULL
                                             THEN COALESCE(s.share, 0.0)
                                             ELSE 1.0 END * 0.20 END,
                    0.0
                )::real AS lexical_score
           FROM matched p
           LEFT JOIN word_shares s ON s.words = p.words
          WHERE true AND EXISTS (SELECT 1 FROM (SELECT t, handle, NULL::proxiima_core.memory_kind AS kind, owner_id, schema_id, NULL::timestamptz AS occurred_at, "by", via FROM proxiima_core.live_goal) authorized_memory WHERE authorized_memory.t = p.memory_id AND (authorized_memory.schema_id <> ''core/decision-v1'' OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) AND (authorized_memory.owner_id = ANY($7::uuid[]) OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) AND ($11::text IS NULL OR authorized_memory.kind::text = $11) AND (NOT $10::boolean OR (NULLIF(current_setting(''app.goal_subject'', true), '''') IS NOT NULL AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) OR EXISTS (SELECT 1 FROM proxiima_core.goal_head authorized_head WHERE authorized_head.owner_id = authorized_memory.owner_id AND authorized_head.t = authorized_memory.t AND authorized_head.handle = authorized_memory.handle)))
          ORDER BY lexical_score DESC, p.memory_id DESC
          LIMIT $2' USING analyzed, stage_limit, requested_tags, since_time, until_time, before_id, requested_owners, requested_schemas, rescue, heads_only, requested_kind, tag_all, observed_since, observed_until, exact_tsq, rescue_tsq, word_tsqs;
        GET DIAGNOSTICS stage_count = ROW_COUNT;
    END IF;
END;
END
$candidate_function$;$generated_function$;
REVOKE ALL ON FUNCTION proxiima_core.goal_lexical_candidates(text, bigint, text[], timestamp with time zone, timestamp with time zone, uuid, uuid[], text[], boolean, boolean, boolean, text, boolean, timestamp with time zone, timestamp with time zone) FROM PUBLIC;
EXECUTE format('SET LOCAL ROLE %I', original_role);
REVOKE CREATE ON SCHEMA proxiima_core FROM proxiima_search;
END
$install_candidate$;
