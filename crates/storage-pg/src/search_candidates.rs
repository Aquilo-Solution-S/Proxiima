//! Fixed, contract-derived candidate functions carried by migrations.
//!
//! A function accepts search values and narrowing filters, never SQL or a
//! relation name. Its private execution role can scan the derived projection;
//! ordinary memory RLS authorizes every id before the function returns it.

use proxiima_core::spiice::SpiiceContract;
use proxiima_core::{PgIdent, SqlText, StorageError, verbs::query::SearchOrder};

use crate::projection::Artifact;
use crate::verbs::query::{
    LexicalCandidates, RankedCandidates, Searched, StagedCandidates, SubstringCandidates,
};

/// Beside core's own projection table in core's schema, so its functions have
/// names of their own.
const GOAL_PROJECTION_TABLE: &str = proxiima_core::spiice::GOAL_PROJECTION.table;

/// The fixed `PostgreSQL` identity arguments of both candidate functions.
pub const ARGUMENT_TYPES: &str = "text, bigint, text[], timestamp with time zone, timestamp with time zone, uuid, uuid[], text[], boolean, boolean, boolean, text, boolean, timestamp with time zone, timestamp with time zone";

/// `since_time` and `until_time` bound when a row was stored, `observed_since`
/// and `observed_until` when it happened.
const PARAMETERS: &str = "query_text text, candidate_limit bigint, requested_tags text[], since_time timestamptz, until_time timestamptz, before_id uuid, requested_owners uuid[], requested_schemas text[], rescue boolean, recency boolean, heads_only boolean, requested_kind text, tag_all boolean, observed_since timestamptz DEFAULT NULL, observed_until timestamptz DEFAULT NULL";

/// The arguments before a call could ask when a row happened. The installation
/// drops that function, or a shorter call would be ambiguous.
const RETIRED_ARGUMENT_TYPES: &str = "text, bigint, text[], timestamp with time zone, timestamp with time zone, uuid, uuid[], text[], boolean, boolean, boolean, text, boolean";

/// One generated function and the exact SQL body installed for it.
///
/// The body is produced alongside the installation artifact so catalog
/// validation does not need to parse generated SQL or maintain a second
/// definition source.
#[derive(Debug, Clone)]
pub(crate) struct CandidateDefinition {
    pub(crate) signature: SqlText,
    pub(crate) body: SqlText,
    pub(crate) kind: CandidateKind,
    pub(crate) artifact: Artifact,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum CandidateKind {
    Lexical,
    Substring,
}

impl CandidateKind {
    pub(crate) fn result_columns(self) -> &'static str {
        match self {
            Self::Lexical => "t uuid, schema_id text, lexical_score real",
            Self::Substring => "t uuid, lexical_score real",
        }
    }

    /// The function's volatility: its `CREATE FUNCTION` keyword and the
    /// `pg_proc.provolatile` code that keyword stores. Every statement of a
    /// `STABLE` function reads its caller's snapshot, so under `READ
    /// COMMITTED` a commit between two lexical stages cannot add, drop or move
    /// a row between them.
    pub(crate) fn volatility(self) -> (&'static str, &'static str) {
        match self {
            Self::Lexical => (" STABLE", "s"),
            Self::Substring => ("", "v"),
        }
    }
}

/// Qualified function name derived from a projection's schema.
///
/// # Errors
/// Refuses a projection table that is not a qualified `PostgreSQL` identifier.
pub fn function_name(table: &str, substring: bool) -> Result<PgIdent, StorageError> {
    PgIdent::table(table)?;
    let (schema, _) = table.split_once('.').ok_or_else(|| {
        StorageError::Internal("candidate projection must be schema-qualified".into())
    })?;
    let name = match (substring, table) {
        (true, _) => "search_substring_candidates",
        (false, GOAL_PROJECTION_TABLE) => "goal_lexical_candidates",
        (false, _) => "search_lexical_candidates",
    };
    PgIdent::table(&format!("{schema}.{name}"))
}

/// The statement that calls the candidate function for `table`.
///
/// # Errors
/// As [`function_name`].
pub(crate) fn call_sql(table: &str, substring: bool) -> Result<SqlText, StorageError> {
    let name = function_name(table, substring)?;
    let mut sql = SqlText::new("SELECT ");
    sql.push(if substring {
        "t, lexical_score"
    } else {
        "t, schema_id, lexical_score"
    });
    sql.push(" FROM ").push_ident(&name).push("(");
    for (index, argument) in ARGUMENT_TYPES.split(", ").enumerate() {
        if index > 0 {
            sql.push(", ");
        }
        let cast = match argument {
            "timestamp with time zone" => "timestamptz",
            other => other,
        };
        sql.push("$")
            .push_u64(index as u64 + 1)
            .push("::")
            .push(cast);
    }
    sql.push(")");
    Ok(sql)
}

/// One set-based call invoking the lexical candidate function once per active
/// `(owner_id, before_id)` pair via `LATERAL`, giving each owner its own
/// independent candidate window in a single SQL round-trip so one owner's
/// below-floor rows can never starve another grouped owner.
///
/// Bind order: `$1` query, `$2` per-owner candidate limit, `$3` tags,
/// `$4` since, `$5` until, `$6` per-owner `before_id` cursors (`uuid[]`),
/// `$7` active `owner_id`s (`uuid[]`), `$8` schema ids, `$9` rescue,
/// `$10` recency, `$11` `heads_only`, `$12` kind, `$13` `tag_all`, `$14`
/// observed since, `$15` observed until.
///
/// # Errors
/// As [`function_name`].
pub(crate) fn per_owner_call_sql(table: &str) -> Result<SqlText, StorageError> {
    let name = function_name(table, false)?;
    let mut sql = SqlText::new(
        "SELECT u.owner_id, c.t, proxiima_core.memory_created_at(c.t) AS created_at, \
         c.schema_id, c.lexical_score \
         FROM unnest($7::uuid[], $6::uuid[]) AS u(owner_id, before_id) \
         CROSS JOIN LATERAL ",
    );
    sql.push_ident(&name).push(
        "($1::text, $2::bigint, $3::text[], $4::timestamptz, $5::timestamptz, \
         u.before_id, ARRAY[u.owner_id], $8::text[], $9::boolean, $10::boolean, \
         $11::boolean, $12::text, $13::boolean, $14::timestamptz, $15::timestamptz) AS c",
    );
    Ok(sql)
}

/// The `(owner_id, schema_id)` pairs among `$5` and `$6` whose substring leg
/// can find something: the owner holds a live memory of the schema and, when
/// `ranked_unknown`, no ranked lexical candidate answers for it, whatever the
/// recency cursor. One statement for every pair.
///
/// A schema the owner holds nothing in is the usual case, and asking costs one
/// index probe instead of a text search and a scan. A Goal's reader is not
/// asked: row security would test every memory of the other owner in turn.
///
/// Bind order: `$1` query, `$2` tags, `$3` since, `$4` until, `$5`
/// `owner_id`s (`uuid[]`), `$6` `schema_id`s (`text[]`), `$7` rescue, `$8`
/// `heads_only`, `$9` kind, `$10` `tag_all`, `$11` observed since, `$12`
/// observed until.
///
/// # Errors
/// As [`function_name`].
pub(crate) fn substring_owed_sql(
    table: &str,
    ranked_unknown: bool,
) -> Result<SqlText, StorageError> {
    let name = function_name(table, false)?;
    let mut sql = SqlText::new(
        "SELECT held.owner_id, held.schema_id \
         FROM unnest($5::uuid[], $6::text[]) AS pair(owner_id, schema_id) \
         CROSS JOIN LATERAL (\
             SELECT pair.owner_id, pair.schema_id \
              WHERE NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL \
             UNION ALL \
             (SELECT m.owner_id, m.schema_id FROM proxiima_core.live_memory m \
               WHERE m.owner_id = pair.owner_id AND m.schema_id = pair.schema_id LIMIT 1) \
             LIMIT 1) AS held",
    );
    if ranked_unknown {
        sql.push(" WHERE NOT EXISTS (SELECT 1 FROM ")
            .push_ident(&name)
            .push(
                "($1::text, 1::bigint, $2::text[], $3::timestamptz, $4::timestamptz, \
                 NULL::uuid, ARRAY[held.owner_id], ARRAY[held.schema_id], $7::boolean, \
                 true, $8::boolean, $9::text, $10::boolean, $11::timestamptz, \
                 $12::timestamptz))",
            );
    }
    Ok(sql)
}

/// Generate the lexical and declared substring functions for one spiice.
///
/// Migration files carry these artifacts. Serving boot only verifies them;
/// this function never accesses a database or installs objects at runtime.
///
/// # Errors
/// Refuses invalid declared identifiers or inconsistent search projections.
pub fn candidate_artifacts(
    contract: &'static SpiiceContract,
) -> Result<Vec<Artifact>, StorageError> {
    let Some(spec) = contract.projection.spec() else {
        return Ok(Vec::new());
    };
    let projections = proxiima_core::verbs::schema::contract_search_projections(&[contract])
        .map_err(|error| StorageError::Internal(error.to_string()))?;
    candidate_artifacts_for_projection(spec.table, spec.overfetch_k, &projections)
}

/// The candidate function over the Goals of every spiice, which core installs.
///
/// # Errors
/// As [`candidate_artifacts`].
pub fn goal_candidate_artifacts() -> Result<Vec<Artifact>, StorageError> {
    let projections =
        proxiima_core::verbs::schema::goal_search_projections(&[&proxiima_core::SPIICE_0]);
    let Some(head) = projections.first() else {
        return Ok(Vec::new());
    };
    candidate_artifacts_for_projection(&head.projection_table, head.overfetch_k, &projections)
}

/// Generate current candidate definitions for catalog application and checks.
pub(crate) fn candidate_definitions(
    contract: &'static SpiiceContract,
) -> Result<Vec<CandidateDefinition>, StorageError> {
    let Some(spec) = contract.projection.spec() else {
        return Ok(Vec::new());
    };
    let projections = proxiima_core::verbs::schema::contract_search_projections(&[contract])
        .map_err(|error| StorageError::Internal(error.to_string()))?;
    candidate_definitions_for_projection(spec.table, spec.overfetch_k, &projections)
}

/// Candidate artifacts for one synthetic projection used by database fixtures.
///
/// # Errors
/// Refuses invalid identifiers or incomplete fixture metadata.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub fn candidate_artifacts_for_tests(
    projections: &[proxiima_core::verbs::schema::MemorySearchProjection],
) -> Result<Vec<Artifact>, StorageError> {
    let Some(head) = projections.first() else {
        return Ok(Vec::new());
    };
    candidate_artifacts_for_projection(&head.projection_table, head.overfetch_k, projections)
}

fn candidate_artifacts_for_projection(
    table: &str,
    cap: u32,
    projections: &[proxiima_core::verbs::schema::MemorySearchProjection],
) -> Result<Vec<Artifact>, StorageError> {
    Ok(
        candidate_definitions_for_projection(table, cap, projections)?
            .into_iter()
            .map(|definition| definition.artifact)
            .collect(),
    )
}

#[allow(
    clippy::too_many_lines,
    reason = "the statement text is the length of the function"
)]
fn candidate_definitions_for_projection(
    table: &str,
    cap: u32,
    projections: &[proxiima_core::verbs::schema::MemorySearchProjection],
) -> Result<Vec<CandidateDefinition>, StorageError> {
    let mut definitions = Vec::new();
    let Some(searched) = projections
        .first()
        .map(|projection| Searched::declared(projection.kind))
    else {
        return Ok(definitions);
    };
    for substring in [false, true] {
        let (template, candidate_tables) = if substring {
            let Some(template) = crate::verbs::query::projection_substring_candidates(projections)?
            else {
                continue;
            };
            // The candidate role reads the core sidecars through their
            // trigram indexes, which row security would otherwise keep out of
            // reach. A spiice's sidecar has no such index (see `SubstringArm`)
            // and stays under owner row security.
            let mut tables = vec![table.to_owned()];
            tables.extend(
                template
                    .legs
                    .iter()
                    .filter(|leg| leg.table.starts_with("proxiima_core."))
                    .map(|leg| leg.table.clone()),
            );
            (substring_execution(&template)?, tables)
        } else {
            let Some(template) = crate::verbs::query::projection_ranked_candidates(projections)?
            else {
                continue;
            };
            (execution(&template), vec![table.to_owned()])
        };
        let name = function_name(table, substring)?;
        let kind = if substring {
            CandidateKind::Substring
        } else {
            CandidateKind::Lexical
        };
        let returns = kind.result_columns();
        let mut cap_sql = SqlText::new("");
        cap_sql.push_u64(u64::from(cap));
        let cap = cap_sql;
        // The name and all body identifiers are checked by the renderer.
        let mut body = SqlText::new(
            "\nBEGIN\n\
                 PERFORM ",
        );
        body.push(searched.assert_scope()).push(
            "(requested_owners);\n\
                 IF candidate_limit IS NULL OR candidate_limit < 1 OR candidate_limit > ",
        );
        body.push_text(&cap)
            .push(
                " THEN\n\
                     RAISE EXCEPTION 'candidate limit must be between 1 and ",
            )
            .push_text(&cap)
            .push(
                "' USING ERRCODE = 'PX002';\n\
                 END IF;\n\
                 ",
            )
            .push_text(&template)
            .push(
                "\n\
             END\n",
            );
        let mut function_ddl = SqlText::new("DROP FUNCTION IF EXISTS ");
        function_ddl
            .push_ident(&name)
            .push("(")
            .push(RETIRED_ARGUMENT_TYPES)
            .push(");\nCREATE OR REPLACE FUNCTION ")
            .push_ident(&name)
            .push("(")
            .push(PARAMETERS)
            .push(
                ")\n\
             RETURNS TABLE(",
            )
            .push(returns)
            .push(")\nLANGUAGE plpgsql")
            .push(kind.volatility().0)
            .push(
                " SECURITY DEFINER\n\
             SET search_path TO pg_catalog, pg_temp\n\
             AS $candidate_function$",
            )
            .push_text(&body)
            .push("$candidate_function$;");
        let mut signature = SqlText::new("");
        signature
            .push_ident(&name)
            .push("(")
            .push(ARGUMENT_TYPES)
            .push(")");
        let mut read_tables = vec![
            searched.version_table(),
            searched.heads(),
            "proxiima_core.lexical_languages",
            "proxiima_core.lexical_default",
            table,
        ];
        read_tables.extend(
            projections
                .iter()
                .map(|projection| projection.sidecar_table.as_str()),
        );
        read_tables.sort_unstable();
        read_tables.dedup();
        let schema = table
            .split_once('.')
            .ok_or_else(|| StorageError::Internal("unqualified projection".into()))?
            .0;
        let installed = installation_sql(
            schema,
            &function_ddl,
            &signature,
            &read_tables,
            &candidate_tables
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        )?;
        let mut drop_function = SqlText::new("DROP FUNCTION IF EXISTS ");
        drop_function
            .push_ident(&name)
            .push("(")
            .push(ARGUMENT_TYPES)
            .push(");");
        // A spiice may already have run its table migration. Its indexes
        // belong to the projection table and survive function replacement.
        let forward = if matches!(kind, CandidateKind::Lexical) && schema != "proxiima_core" {
            let mut sql = crate::projection::install_access_paths(table)?;
            sql.push("\n").push_text(&installed);
            sql
        } else {
            installed
        };
        let artifact = Artifact {
            forward,
            inverse: drop_function,
        };
        definitions.push(CandidateDefinition {
            signature,
            body,
            kind,
            artifact,
        });
    }
    Ok(definitions)
}

/// The `USING` clause of one candidate statement: `$1` the query, `$2` the
/// limit, `$3`..`$14` the request's filters in parameter order, then `extra`.
fn using(query: &'static str, limit: &'static str, extra: &'static str) -> SqlText {
    let mut sql = using_list(query, limit, extra);
    sql.push(";");
    sql
}

/// [`using`] without its statement's closing semicolon.
fn using_list(query: &'static str, limit: &'static str, extra: &'static str) -> SqlText {
    SqlText::fill(
        "USING {query}, {limit}, requested_tags, since_time, until_time, before_id, \
         requested_owners, requested_schemas, rescue, heads_only, requested_kind, \
         tag_all, observed_since, observed_until{extra}",
        &[
            ("{query}", &SqlText::new(query)),
            ("{limit}", &SqlText::new(limit)),
            ("{extra}", &SqlText::new(extra)),
        ],
    )
}

/// EXECUTE plans each search using its actual values. A generic plan cannot
/// hide the tag/text condition behind optional-filter switches.
fn execution(candidates: &LexicalCandidates) -> SqlText {
    match candidates {
        LexicalCandidates::SinglePass(query) => single_pass_execution(query),
        LexicalCandidates::Staged(stages) => staged_execution(stages),
    }
}

fn single_pass_execution(query: &RankedCandidates) -> SqlText {
    let mut sql = SqlText::new("RETURN QUERY EXECUTE CASE WHEN recency THEN ");
    sql.push_sql_literal(&query.statement(SearchOrder::Recency))
        .push(" ELSE ")
        .push_sql_literal(&query.statement(SearchOrder::Relevance))
        .push(" END ")
        .push_text(&using("query_text", "candidate_limit", ""));
    sql
}

/// The staged lexical search: the query analyzed once, then only the
/// statements the request needs.
///
/// In relevance order each exact match ranks above each rescue match, so the
/// exact stage runs first and the rescue stage runs only for the rows left
/// in the window, over the rows the exact query does not match. A rescue
/// query that adds no row to the exact one (a single word, or only stop
/// words) runs no rescue stage; equality compares `tsquerysend(...)` because
/// `PostgreSQL`'s `tsquery` `=` ignores prefix (`:*`) and weight modifiers.
/// Recency order interleaves the two kinds, so one statement over both serves
/// it. Each stage runs as [`stage_execution`] runs it, for `stage_limit` rows.
fn staged_execution(stages: &StagedCandidates) -> SqlText {
    let by_recency = |recency: SqlText, relevance: SqlText| {
        SqlText::fill(
            "CASE WHEN do_recency THEN {recency} ELSE {relevance} END",
            &[("{recency}", &recency), ("{relevance}", &relevance)],
        )
    };
    let merged = stage_execution(
        &literal(&stages.merged.probe(SearchOrder::Recency)),
        &literal(&stages.merged.full().statement(SearchOrder::Recency)),
    );
    let exact = stage_execution(
        &by_recency(
            literal(&stages.exact.probe(SearchOrder::Recency)),
            literal(&stages.exact.probe(SearchOrder::Relevance)),
        ),
        &by_recency(
            literal(&stages.exact.full().statement(SearchOrder::Recency)),
            literal(&stages.exact.full().statement(SearchOrder::Relevance)),
        ),
    );
    let rescue = stage_execution(
        &literal(&stages.rescue.probe(SearchOrder::Relevance)),
        &literal(&stages.rescue.full().statement(SearchOrder::Relevance)),
    );
    SqlText::fill(
        "DECLARE
    analyzed text := {analyzed};
    exact_tsq tsquery := {exact_tsq};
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
    rescue_tsq := {rescue_tsq};
    IF rescue_tsq IS NOT NULL AND tsquerysend(rescue_tsq) IS DISTINCT FROM tsquerysend(exact_tsq) THEN
        stage_limit := candidate_limit;
{merged}
        RETURN;
    END IF;
END IF;
IF exact_tsq IS NOT NULL AND exact_tsq <> ''::tsquery THEN
    stage_limit := candidate_limit;
{exact}
    exact_count := stage_count;
END IF;
IF do_recency OR NOT do_rescue OR exact_count >= candidate_limit THEN
    RETURN;
END IF;
rescue_tsq := {rescue_tsq};
IF rescue_tsq IS NULL OR tsquerysend(rescue_tsq) IS NOT DISTINCT FROM tsquerysend(exact_tsq) THEN
    RETURN;
END IF;
word_tsqs := {word_tsqs};
stage_limit := candidate_limit - exact_count;
{rescue}
END;",
        &[
            ("{analyzed}", &stages.analyzed_sql("query_text")),
            ("{exact_tsq}", &stages.exact_tsquery_sql("analyzed")),
            ("{rescue_tsq}", &stages.rescue_tsquery_sql("analyzed")),
            ("{word_tsqs}", &stages.rescue_words_sql("analyzed")),
            ("{merged}", &merged),
            ("{exact}", &exact),
            ("{rescue}", &rescue),
        ],
    )
}

/// One stage of [`staged_execution`]: the first `stage_limit` authorized rows
/// of `full` in `order`, counted into `stage_count`.
///
/// The stage walks its probe, which ranks a bounded prefix of the rows `full`
/// matches before any authorization, in the same order, and keeps the
/// authorized ones. When those fill the window, or the probe returned fewer
/// rows than its budget and so every matching row, they are exactly the rows
/// `full` returns. Otherwise rows beyond the probe may belong in the window,
/// and the stage runs `full`.
fn stage_execution(probe: &SqlText, full: &SqlText) -> SqlText {
    let bound = ", exact_tsq, rescue_tsq, word_tsqs";
    SqlText::fill(
        "    stage_seen := 0;
    out_t := ARRAY[]::uuid[];
    out_schema := ARRAY[]::text[];
    out_score := ARRAY[]::real[];
    FOR rec IN EXECUTE {probe} {using_list} LOOP
        stage_seen := stage_seen + 1;
        IF rec.admitted THEN
            out_t := array_append(out_t, rec.t);
            out_schema := array_append(out_schema, rec.schema_id);
            out_score := array_append(out_score, rec.lexical_score);
            EXIT WHEN cardinality(out_t) >= stage_limit;
        END IF;
    END LOOP;
    IF cardinality(out_t) >= stage_limit OR stage_seen < {probe_limit} THEN
        RETURN QUERY SELECT u.t, u.schema_id, u.lexical_score
                       FROM unnest(out_t, out_schema, out_score) WITH ORDINALITY AS u(t, schema_id, lexical_score, ord)
                      ORDER BY u.ord;
        stage_count := cardinality(out_t);
    ELSE
        RETURN QUERY EXECUTE {full} {using}
        GET DIAGNOSTICS stage_count = ROW_COUNT;
    END IF;",
        &[
            ("{probe}", probe),
            ("{using_list}", &using_list("analyzed", "stage_limit", bound)),
            (
                "{probe_limit}",
                &crate::verbs::query::probe_limit_sql("stage_limit"),
            ),
            ("{full}", full),
            ("{using}", &using("analyzed", "stage_limit", bound)),
        ],
    )
}

/// A statement as the quoted text an `EXECUTE` runs.
fn literal(statement: &SqlText) -> SqlText {
    let mut sql = SqlText::new("");
    sql.push_sql_literal(statement);
    sql
}

/// The substring arm plans one statement per request over only the legs whose
/// schemas the request names: each leg is `m.schema_id = ANY($8)` and
/// `= ANY(<its own schemas>)`, so a leg the request does not name matches no
/// row, and planning it (about 2 ms of row-security expansion) buys nothing.
fn substring_execution(candidates: &SubstringCandidates) -> Result<SqlText, StorageError> {
    let (open, between, close) = SubstringCandidates::frame();
    let mut sql = SqlText::new(
        "DECLARE legs text[] := ARRAY[]::text[];
BEGIN
",
    );
    for (index, leg) in candidates.legs.iter().enumerate() {
        if index > 0 {
            sql.push("\n");
        }
        sql.push("IF requested_schemas && ARRAY[");
        for (n, schema) in leg.schemas.iter().enumerate() {
            if n > 0 {
                sql.push(", ");
            }
            sql.push_literal(schema)?;
        }
        let mut wrapped = SqlText::new("(");
        wrapped.push_text(&leg.sql).push(")");
        sql.push("]::text[] THEN legs := legs || ")
            .push_sql_literal(&wrapped)
            .push("::text; END IF;");
    }
    sql.push(
        "
IF cardinality(legs) = 0 THEN RETURN; END IF;
RETURN QUERY EXECUTE ",
    )
    .push_sql_literal(&SqlText::new(open))
    .push(" || array_to_string(legs, ")
    .push_sql_literal(&SqlText::new(between))
    .push(") || ")
    .push_sql_literal(&SqlText::new(close))
    .push(" || CASE WHEN recency THEN ' ORDER BY ")
    .push(SubstringCandidates::order_sql(SearchOrder::Recency))
    .push("' ELSE ' ORDER BY ")
    .push(SubstringCandidates::order_sql(SearchOrder::Relevance))
    .push("' END || ' LIMIT $2' ")
    .push_text(&using("query_text", "candidate_limit", ""))
    .push("\nEND;");
    Ok(sql)
}

/// Install only generated functions while assuming the non-inheritable owner.
/// CREATE is temporary; subsequent definition passes use the same path.
pub(crate) fn installation_sql(
    schema: &str,
    function_ddl: &SqlText,
    signature: &SqlText,
    read_tables: &[&str],
    candidate_tables: &[&str],
) -> Result<SqlText, StorageError> {
    let schema = PgIdent::name(schema)?;
    let mut grants = SqlText::new("");
    for (index, table) in read_tables.iter().enumerate() {
        if index > 0 {
            grants.push(", ");
        }
        grants.push_ident(&PgIdent::table(table)?);
    }
    let mut policies = SqlText::new("");
    for (index, table) in candidate_tables.iter().enumerate() {
        let table = PgIdent::table(table)?;
        if index > 0 {
            policies.push("\n");
        }
        // The candidate table is contract-derived.
        policies
            .push("PERFORM proxiima_core.install_reader_policy(")
            .push_literal(table.as_str())?
            .push(", 'proxiima_search_candidates', 'proxiima_search');");
    }
    let mut sql = SqlText::new(
        "DO $install_candidate$\n\
         DECLARE original_role name := current_user;\n\
         BEGIN\n\
             GRANT USAGE, CREATE ON SCHEMA ",
    );
    sql.push_ident(&schema)
        .push(
            " TO proxiima_search;\n\
             GRANT SELECT ON ",
        )
        .push_text(&grants)
        .push(
            " TO proxiima_search;\n\
             ",
        )
        .push_text(&policies)
        .push(
            "\n\
             SET LOCAL ROLE proxiima_search;\n\
             EXECUTE $generated_function$",
        )
        .push_text(function_ddl)
        .push(
            "$generated_function$;\n\
             REVOKE ALL ON FUNCTION ",
        )
        .push_text(signature)
        .push(
            " FROM PUBLIC;\n\
             EXECUTE format('SET LOCAL ROLE %I', original_role);\n\
             REVOKE CREATE ON SCHEMA ",
        )
        .push_ident(&schema)
        .push(
            " FROM proxiima_search;\n\
         END\n\
         $install_candidate$;",
        );
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::call_sql;

    /// The call text is the statement the plan pins were written against: the
    /// checked function name is the only part that is not a literal.
    #[test]
    fn the_call_names_the_checked_candidate_function() {
        assert_eq!(
            call_sql("proxiima_fixture.note_projection", false)
                .unwrap()
                .as_str(),
            "SELECT t, schema_id, lexical_score FROM proxiima_fixture.search_lexical_candidates($1::text, $2::bigint, $3::text[], $4::timestamptz, $5::timestamptz, $6::uuid, $7::uuid[], $8::text[], $9::boolean, $10::boolean, $11::boolean, $12::text, $13::boolean, $14::timestamptz, $15::timestamptz)"
        );
        assert_eq!(
            call_sql("proxiima_fixture.note_projection", true)
                .unwrap()
                .as_str(),
            "SELECT t, lexical_score FROM proxiima_fixture.search_substring_candidates($1::text, $2::bigint, $3::text[], $4::timestamptz, $5::timestamptz, $6::uuid, $7::uuid[], $8::text[], $9::boolean, $10::boolean, $11::boolean, $12::text, $13::boolean, $14::timestamptz, $15::timestamptz)"
        );
        assert!(call_sql("unqualified", false).is_err());
        assert!(call_sql("a.b; DROP TABLE x", false).is_err());
        assert!(
            super::per_owner_call_sql("proxiima_fixture.note_projection")
                .unwrap()
                .as_str()
                .contains("CROSS JOIN LATERAL proxiima_fixture.search_lexical_candidates(")
        );
        assert!(
            super::substring_owed_sql("proxiima_fixture.note_projection", true)
                .unwrap()
                .as_str()
                .contains(
                    "WHERE NOT EXISTS (SELECT 1 FROM proxiima_fixture.search_lexical_candidates("
                )
        );
        assert!(super::per_owner_call_sql("unqualified").is_err());
        assert!(super::substring_owed_sql("a.b; DROP TABLE x", true).is_err());
    }

    /// The presence probe asks in recency order: any one row answers whether
    /// a candidate exists, and recency stops at the first instead of scoring
    /// every match. Rescue still widens it: a recency call with rescue runs
    /// the statement over both kinds of match.
    #[test]
    fn the_presence_probe_asks_in_recency_order() {
        let sql = super::substring_owed_sql("proxiima_fixture.note_projection", true).unwrap();
        assert!(
            sql.as_str()
                .contains("ARRAY[held.schema_id], $7::boolean, true, $8::boolean"),
            "{}",
            sql.as_str()
        );
    }

    fn core_note() -> proxiima_core::verbs::schema::MemorySearchProjection {
        proxiima_core::SpiiceRegistry::new()
            .freeze_or_panic_for_tests()
            .search_projections()
            .iter()
            .find(|projection| projection.schema_id.as_str() == "core/agent-note-v1")
            .expect("core/agent-note-v1 is a search surface")
            .clone()
    }

    fn core_stages() -> crate::verbs::query::StagedCandidates {
        match crate::verbs::query::projection_ranked_candidates(&[core_note()]) {
            Ok(Some(crate::verbs::query::LexicalCandidates::Staged(stages))) => *stages,
            _ => panic!("core's note projection stages its lexical search"),
        }
    }

    /// A per-row surface analyzes the query once per registered configuration
    /// per statement, never once per matching row, and only where a statement
    /// ranks exact matches: the rescue stage binds its tsquery.
    #[test]
    fn the_language_tsqueries_are_computed_once_per_statement() {
        use proxiima_core::verbs::query::SearchOrder;

        let stages = core_stages();
        let single_pass =
            crate::verbs::query::ranked_candidate_sql_for_tests(&[core_note()], false)
                .expect("single pass");
        let artifacts = super::candidate_artifacts(&proxiima_core::SPIICE_0).expect("artifacts");
        let ranks_exact = [
            stages.exact.full().body,
            stages.exact.probe(SearchOrder::Relevance),
            stages.exact.probe(SearchOrder::Recency),
            stages.merged.full().body,
            stages.merged.probe(SearchOrder::Recency),
            single_pass,
        ];
        let rescue_only = [
            stages.rescue.full().body,
            stages.rescue.probe(SearchOrder::Relevance),
        ];
        for sql in ranks_exact.iter().chain(&rescue_only).chain(
            artifacts
                .iter()
                .map(|artifact| &artifact.forward)
                .collect::<Vec<_>>(),
        ) {
            assert!(
                !sql.as_str()
                    .contains("websearch_to_tsquery(p.lexical_language"),
                "{}",
                sql.as_str()
            );
        }
        for sql in &ranks_exact {
            let sql = sql.as_str();
            assert!(
                sql.contains("lang_tsq AS MATERIALIZED")
                    && sql.contains("AND lt.config = p.lexical_language")
                    && sql.contains("ts_rank_cd(p.search_tsv, lt.tsq"),
                "{sql}"
            );
        }
        for sql in &rescue_only {
            assert!(!sql.as_str().contains("lang_tsq"), "{}", sql.as_str());
        }
        // A pinned surface has one configuration: it ranks on the exact
        // tsquery itself.
        let pinned = proxiima_core::verbs::schema::MemorySearchProjection {
            language: proxiima_core::spiice::LanguagePolicy::Pinned("simple"),
            ..core_note()
        };
        let Ok(Some(crate::verbs::query::LexicalCandidates::Staged(pinned))) =
            crate::verbs::query::projection_ranked_candidates(&[pinned])
        else {
            panic!("a pinned note projection stages too");
        };
        assert!(!pinned.exact.full().body.as_str().contains("lang_tsq"));
    }

    /// A stage that selects one arm's matches scores them on that arm without
    /// testing the match again; the statement over both still tests each.
    #[test]
    fn a_single_arm_stage_scores_without_retesting_its_match() {
        let stages = core_stages();
        let exact = stages.exact.full().body;
        let rescue = stages.rescue.full().body;
        let merged = stages
            .merged
            .full()
            .statement(proxiima_core::verbs::query::SearchOrder::Recency);
        assert!(
            !exact.as_str().contains("CASE WHEN p.search_tsv @@"),
            "{}",
            exact.as_str()
        );
        assert!(
            !rescue.as_str().contains("CASE WHEN $16"),
            "{}",
            rescue.as_str()
        );
        // Its words are looked up one by one; the whole query is not.
        assert_eq!(rescue.as_str().matches("@@ $16::tsquery").count(), 1);
        assert!(
            merged
                .as_str()
                .contains("CASE WHEN p.search_tsv @@ $15::tsquery")
                && merged.as_str().contains(
                    "CASE WHEN $16::tsquery IS NOT NULL AND p.search_tsv @@ $16::tsquery"
                ),
            "{}",
            merged.as_str()
        );
    }

    /// A probe ranks a bounded prefix of the projection's matches before any
    /// authorization, then checks each one's with the full statement's own
    /// condition, in the same order.
    #[test]
    fn a_probe_ranks_the_projection_before_authorizing() {
        use proxiima_core::verbs::query::SearchOrder;

        let stages = core_stages();
        for (probe, order) in [
            (
                stages.exact.probe(SearchOrder::Relevance),
                "ORDER BY lexical_score DESC, p.memory_id DESC",
            ),
            (
                stages.exact.probe(SearchOrder::Recency),
                "ORDER BY p.owner_id, p.schema_id, p.memory_id DESC",
            ),
            (
                stages.rescue.probe(SearchOrder::Relevance),
                "ORDER BY lexical_score DESC, p.memory_id DESC",
            ),
            (
                stages.merged.probe(SearchOrder::Recency),
                "ORDER BY p.owner_id, p.schema_id, p.memory_id DESC",
            ),
        ] {
            let probe = probe.as_str();
            let (ranked, authorized) = probe
                .split_once("FROM top_proj tp")
                .expect("the probe reads its ranked prefix");
            assert!(!ranked.contains("authorized_memory"), "{probe}");
            assert!(
                ranked.contains(order) && ranked.contains("LIMIT LEAST($2::bigint * 4, 4000)"),
                "{probe}"
            );
            let outer = if order.contains("lexical_score") {
                "ORDER BY tp.lexical_score DESC, tp.t DESC"
            } else {
                "ORDER BY tp.t DESC"
            };
            assert!(authorized.trim_end().ends_with(outer), "{probe}");
            assert!(
                authorized.contains(
                    "LEFT JOIN LATERAL (SELECT 1 AS ok FROM proxiima_core.live_memory \
                     authorized_memory WHERE authorized_memory.t = tp.t AND"
                ),
                "{probe}"
            );
        }
        // The full statement authorizes with the same condition, on `p`.
        let full = stages.exact.full().body;
        let probe = stages.exact.probe(SearchOrder::Relevance);
        let condition = |sql: &str, memory_id: &str| {
            let start = sql
                .find(&format!("authorized_memory.t = {memory_id}"))
                .expect("an authorization");
            let end = sql[start..]
                .find("authorized_head.handle = authorized_memory.handle")
                .expect("its head check")
                + start;
            sql[start..end].replace(memory_id, "{t}")
        };
        assert_eq!(
            condition(full.as_str(), "p.memory_id"),
            condition(probe.as_str(), "tp.t")
        );
    }

    /// The lexical function stages only when its exact band's rendered floor
    /// lies above everything its rescue band renders; at a shared edge or an
    /// overlap it runs the single pass, which interleaves the two kinds.
    #[test]
    fn only_disjoint_bands_stage_the_lexical_search() {
        use crate::verbs::query::{LexicalCandidates, projection_ranked_candidates};

        let note = proxiima_core::SpiiceRegistry::new()
            .freeze_or_panic_for_tests()
            .search_projections()
            .iter()
            .find(|projection| projection.schema_id.as_str() == "core/agent-note-v1")
            .expect("core/agent-note-v1 is a search surface")
            .clone();
        let shipped = note.render_bands.expect("core declares render bands");
        let staged = |exact_floor: f32, rescue_ceiling: f32| {
            let mut bands = shipped;
            bands.exact.floor = exact_floor;
            bands.rescue.ceiling = rescue_ceiling;
            let mut projection = note.clone();
            projection.render_bands = Some(bands);
            match projection_ranked_candidates(&[projection]).expect("candidates") {
                Some(LexicalCandidates::Staged(_)) => true,
                Some(LexicalCandidates::SinglePass(_)) => false,
                None => panic!("the note projection has a ranked arm"),
            }
        };
        assert!(
            staged(shipped.exact.floor, shipped.rescue.ceiling),
            "0.50 over 0.45"
        );
        assert!(staged(0.46, 0.45), "one rendered place apart");
        assert!(!staged(0.45, 0.45), "a shared edge");
        assert!(
            !staged(0.454, 0.451),
            "declared apart, rendered at one edge"
        );
        assert!(!staged(0.40, 0.45), "an overlap");
    }
}
