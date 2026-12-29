//! Where a store keeps its chunk vectors: its own pgvector index, or a host
//! index behind [`VectorIndex`].

use std::sync::Arc;

use proxiima_core::storage_ports::{
    CandidateBound, VectorCandidate, VectorCandidatePage, VectorIndex,
};
use proxiima_core::{EmbeddingDim, MemoryId, OwnerId, PgIdent, SpaceVector, SqlText, StorageError};
use sqlx::PgConnection;

use crate::error::map_err;
use crate::pgvector::{Lane, vector};
use crate::projection::Artifact;
use crate::verbs::query::Searched;

/// Maximum chunk window used by adaptive ANN scans.
pub(crate) const SEMANTIC_SCAN_CAP: u32 = proxiima_core::ledger!(Proxiima.Search.semanticScanCap);

/// Where this store keeps its chunk vectors (#519): a closed choice every
/// vector path matches case by case.
#[derive(Clone)]
pub(crate) enum StoreVectors {
    /// pgvector in the store's own database, written and deleted in the
    /// transaction that changes their rows.
    Local,
    /// A host index; the store keeps the heads and pays index debt (see
    /// [`proxiima_core::storage_ports::VectorIndex`]).
    Remote(Arc<dyn VectorIndex>),
}

impl std::fmt::Debug for StoreVectors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local => f.write_str("Local"),
            Self::Remote(_) => f.write_str("Remote"),
        }
    }
}

/// Which of its owners' memories a search asks for. The candidate function
/// applies it before it takes a window, so a memory the search leaves out spends
/// no candidate; only tags that more memories carry than its scan budget holds
/// are left to the search's own check.
pub(crate) struct Narrowing<'a> {
    /// The participating schemas. None admits nothing
    /// (`Proxiima.Search.vectorSchemaEligible`).
    pub(crate) schema_ids: Vec<&'a str>,
    pub(crate) heads_only: bool,
    pub(crate) kind: Option<&'static str>,
    pub(crate) window: TimeWindow,
    /// The tags to match, and whether a memory needs all of them.
    pub(crate) tags: Option<(&'a [String], bool)>,
}

/// A search's `since` and `until` on the clock they are read by.
pub(crate) enum TimeWindow {
    /// When a memory was stored, which its id says: the first id inside and the
    /// first one after.
    Stored(Option<uuid::Uuid>, Option<uuid::Uuid>),
    /// The day a memory is about. It holds no turn that was sent without a time
    /// (`Proxiima.Search.windowHoldsTurn`).
    Observed {
        /// The first id a memory about a day of the window can have.
        stored_since: Option<uuid::Uuid>,
        since: Option<time::OffsetDateTime>,
        until: Option<time::OffsetDateTime>,
    },
}

/// Read up to `window` nearest memories on the caller's connection.
pub(crate) async fn local_nearest(
    connection: &mut PgConnection,
    owners: &[OwnerId],
    query: &SpaceVector,
    window: u32,
    narrowing: &Narrowing<'_>,
) -> Result<VectorCandidatePage, StorageError> {
    let nothing_eligible = owners.is_empty() || narrowing.schema_ids.is_empty();
    if nothing_eligible || window == 0 {
        let bound = if nothing_eligible {
            CandidateBound::Complete
        } else {
            CandidateBound::Bounded
        };
        return Ok(VectorCandidatePage::new(Vec::new(), bound));
    }
    let lane = Lane::of(query.space().dim());
    let owner_ids: Vec<_> = owners.iter().copied().map(OwnerId::into_inner).collect();
    let function = PgIdent::name(&format!("vector_candidates_d{}", lane.width))?;
    let mut sql = SqlText::new(
        "SELECT memory_id, similarity_score
           FROM proxiima_core.",
    );
    sql.push_ident(&function)
        .push("($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)");
    let (stored_from, stored_before, observed_since, observed_until) = match narrowing.window {
        TimeWindow::Stored(from, before) => (from, before, None, None),
        TimeWindow::Observed {
            stored_since,
            since,
            until,
        } => (stored_since, None, since, until),
    };
    let rows: Vec<(uuid::Uuid, f32)> = sqlx::query_as(sql)
        .bind(owner_ids)
        .bind(query.space().model_id())
        .bind(vector(query.values())?)
        .bind(i64::from(window))
        .bind(narrowing.heads_only)
        .bind(&narrowing.schema_ids)
        .bind(narrowing.kind)
        .bind(stored_from)
        .bind(stored_before)
        .bind(observed_since)
        .bind(observed_until)
        .bind(narrowing.tags.map(|(tags, _)| tags))
        .bind(narrowing.tags.is_some_and(|(_, all)| all))
        .fetch_all(connection)
        .await
        .map_err(map_err)?;
    // A short nonempty page claims no exhaustion, though one is returned only
    // after every eligible memory was scored exactly:
    // `Proxiima.Search.chunkCandidateBound`.
    let bound = if rows.is_empty() {
        CandidateBound::Complete
    } else if rows.len() >= usize::try_from(window.min(SEMANTIC_SCAN_CAP)).unwrap_or(usize::MAX) {
        CandidateBound::Bounded
    } else {
        CandidateBound::Unknown
    };
    Ok(VectorCandidatePage::new(
        rows.into_iter()
            .map(|(memory_id, similarity_score)| VectorCandidate {
                memory_id: MemoryId::new(memory_id),
                similarity_score,
                generation: 0,
            })
            .collect(),
        bound,
    ))
}

/// Candidate functions for every supported width, with their inverses.
///
/// What a call narrows by, from the schema list (`$6`) on, defaults to nothing
/// asked. Drop the earlier overloads so shorter calls resolve unambiguously.
/// Provision `proxiima_search` before installing these artifacts. Memory RLS remains enabled for that role. Runtime roles need
/// explicit execution grants; no candidate function is public.
/// # Errors
/// Propagates invalid generated SQL identifiers.
pub fn vector_candidate_artifacts() -> Result<Vec<Artifact>, StorageError> {
    EmbeddingDim::ALL
        .into_iter()
        .map(|dim| {
            let lane = Lane::of(dim);
            let name = format!("proxiima_core.vector_candidates_d{}", lane.width);
            let name = PgIdent::table(&name)?;
            let mut signature = SqlText::new("");
            signature
                .push_ident(&name)
                .push("(uuid[], text, public.vector, bigint, boolean, text[], text, uuid, uuid, timestamp with time zone, timestamp with time zone, text[], boolean)");
            let body = nearest_sql(lane);
            let mut ddl = SqlText::new("DROP FUNCTION IF EXISTS ");
            ddl.push_ident(&name)
                .push("(uuid[], text, public.vector, bigint), ")
                .push_ident(&name)
                .push(
                    "(uuid[], text, public.vector, bigint, boolean), ",
                )
                .push_ident(&name)
                .push(
                    "(uuid[], text, public.vector, bigint, boolean, text[], text);
                 CREATE OR REPLACE FUNCTION ",
                )
                .push_ident(&name)
                .push(
                    "(uuid[], text, public.vector, bigint, boolean,
                   text[] DEFAULT NULL, text DEFAULT NULL,
                   uuid DEFAULT NULL, uuid DEFAULT NULL,
                   timestamptz DEFAULT NULL, timestamptz DEFAULT NULL,
                   text[] DEFAULT NULL, boolean DEFAULT false)
                 RETURNS TABLE(memory_id uuid, similarity_score real)
                 LANGUAGE plpgsql STABLE SECURITY DEFINER
                 SET search_path = pg_catalog, pg_temp
                 SET plan_cache_mode = force_custom_plan
                 AS $body$",
                )
                .push_text(&body)
                .push("$body$;");
            let mut inverse = SqlText::new("DROP FUNCTION IF EXISTS ");
            inverse.push_text(&signature).push(";");
            let forward = crate::search_candidates::installation_sql(
                "proxiima_core",
                &ddl,
                &signature,
                &[
                    "proxiima_core.embeddings",
                    "proxiima_core.embedding_heads",
                    "proxiima_core.memory",
                ],
                &["proxiima_core.embeddings", "proxiima_core.embedding_heads"],
            )?;
            Ok(Artifact { forward, inverse })
        })
        .collect()
}

/// `R` in the rule of `nearest_sql`. It was measured when a scan scored every
/// chunk: up to `n² = 101·target·N` that took less time than the walk. A scan
/// that ranks by signature takes a third of that, and the walk is faster from
/// about `10·target·N` on (195,000 chunks at 1024 dimensions, 200 asked for).
/// The bound stays, for the answer: the walk found 94 % of the exact 200, the
/// scan 99 %.
const EXACT_SCAN_RATIO: u32 = 108;

/// The most owner chunks scanned before the walk takes over, whatever the
/// lane's size; after a filter, the most memories, each with all its chunks. It
/// bounds the count that decides and the time a scan takes: about 30 ms here
/// when it ranks, and twice that for twice the chunks.
const EXACT_SCAN_BUDGET_CAP: u32 = 32_000;

/// How many chunks the first signature window holds for each memory asked for.
const SIGNATURE_OVERSAMPLING: u32 = 4;

/// The fewest chunks a signature window holds, however few memories are asked
/// for.
const SIGNATURE_WINDOW_FLOOR: u32 = 800;

/// The most memories scored without ranking them, in first signature windows:
/// scoring 3,000 of one chunk took 9 ms, ranking them first 11.
const EXACT_WINDOWS: u32 = 4;

/// The largest share of an answer, in percent, that may lie as far from the
/// query by signature as the middle of its window, or farther. A larger share
/// says nearer memories were cut off, and the window doubles.
///
/// Measured rather than derived, with the two constants above, on 30,000 texts
/// and 150 queries under each of three models: the answers held at least 99.7 %
/// of the exact 200 nearest on average and 97 % in the worst case, after scoring
/// 1,400 (`amazon.titan-embed-text-v2`), 2,300 (`bge-small`) and 10,600 texts
/// (`e5-large-v2`, most of whose components hold one sign for nearly every
/// text).
///
/// The answer is approximate, as the walk's is: a space whose nearest vectors
/// differ from the query in more signs than its farther ones would lose them.
const SIGNATURE_FAR_PERCENT: u32 = 4;

/// `exact_budget`, the most owner chunks `nearest_sql` ranks without the index,
/// or memories when it gathers by a filter first, and `owned`, the owners'
/// chunks counted up to one past it. A search of Goals never walks, so it counts
/// none.
fn exact_budget_sql(lane: Lane, width: &SqlText) -> SqlText {
    let mut sql = SqlText::new("    SELECT LEAST(floor(sqrt(");
    sql.push_u64(u64::from(EXACT_SCAN_RATIO))
        .push(" * target * GREATEST(c.reltuples, target))), ")
        .push_u64(u64::from(EXACT_SCAN_BUDGET_CAP))
        .push(
            ")::bigint
      INTO exact_budget
      FROM pg_catalog.pg_class c
     WHERE c.oid = 'proxiima_core.embeddings_hnsw_d",
        )
        .push_text(width)
        .push(
            "'::regclass;
    IF $7 IS DISTINCT FROM 'goal' THEN
    SELECT count(*) INTO owned
      FROM (SELECT 1 FROM proxiima_core.embeddings emb
             WHERE emb.owner_id = ANY($1)
               AND emb.model_id = $2
               AND ",
        )
        .push(lane.predicate)
        .push(
            "
             LIMIT exact_budget + 1) owned_chunks;
    END IF;",
        );
    sql
}

/// The owners' memories nearest the query, by index or by a scan.
///
/// A walk for `target` memories through a lane of `N` chunks, `n` of them the
/// owners', visits about `target·N/n` tuples; a scan reads all `n`. So the
/// owners' chunks are scanned when `n² ≤ R·target·N` and
/// `n ≤ EXACT_SCAN_BUDGET_CAP`, with `N` the row estimate of the lane's own
/// index, so another width's rows do not count; and when the walk's chunk
/// window cannot fill `target` memories.
///
/// A schema list, a kind, a time window or tags can leave a large owner few
/// memories, and the walk then visits most of the graph to find them, or ends
/// before it found the nearest. So a call that names one gathers first, up to one
/// memory past the budget ([`gather_sql`]), and walks only when more are left. It
/// counts memories, not their chunks, because the memories are what it needs next.
///
/// Every search names a schema list. Where more memories match than the budget
/// holds, their gathering is thrown away: it took 4 to 8 ms on a laptop. Where
/// fewer do, the answer is a scan's: of the nearest 200 of 30,000 memories among
/// 500,000 chunks the walk found 78 %, the scan all.
///
/// A scan gathers the memories the call asks for ([`gather_sql`]). As many as
/// `EXACT_WINDOWS` signature windows hold are all scored, like the memories a
/// walk found; more are ranked first ([`ranked_scan_sql`]). Every statement is
/// planned for the call's owners, because a plan cached for one owner set
/// serves no other.
///
/// Goals are always scanned. They share the graph with the memories and are few
/// beside them, so a walk would pass thousands of memories for one Goal.
///
/// A walk runs with `enable_sort` off: the planner sees a filter leave few
/// rows, and would answer the walk's statement by reading and sorting every full
/// vector asked for.
#[allow(
    clippy::too_many_lines,
    reason = "the statement text is the length of the function"
)]
pub(crate) fn nearest_sql(lane: Lane) -> SqlText {
    let mut cap = SqlText::new("");
    cap.push_u64(u64::from(SEMANTIC_SCAN_CAP));
    let mut width = SqlText::new("");
    width.push_u64(u64::try_from(lane.width).unwrap_or_default());
    let budget = exact_budget_sql(lane, &width);
    let answer = readable_sql(lane, &chunk_scores_sql(lane, "candidate_ids"), "target");
    let mut sql = SqlText::new(
        "
DECLARE
    target bigint := LEAST(GREATEST($4, 0), ",
    );
    sql.push_text(&cap)
        .push(
            ");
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
    signature_window bigint := GREATEST(target * ",
        )
        .push_u64(u64::from(SIGNATURE_OVERSAMPLING))
        .push(", ")
        .push_u64(u64::from(SIGNATURE_WINDOW_FLOOR))
        .push(
            ");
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
    IF public.vector_dims($3) IS DISTINCT FROM ",
        )
        .push_text(&width)
        .push(
            " THEN
        RAISE EXCEPTION 'query vector does not match index width'
            USING ERRCODE = 'PX002';
    END IF;
    IF target = 0 THEN
        RETURN;
    END IF;
",
        )
        .push_text(&budget)
        .push(TAGGED_SQL)
        .push(
            "
    walks := $7 IS DISTINCT FROM 'goal' AND owned > exact_budget;
    gathers_first := tagged IS NOT NULL OR num_nonnulls($6, $7, $8, $9, $10, $11) > 0;
    LOOP
        IF walks AND NOT gathers_first THEN
",
        )
        .push_text(&graph_walk_sql(lane, &cap))
        .push(
            "
            PERFORM set_config('enable_sort', sorts, true);
            EXIT WHEN cardinality(candidate_ids) >= target;
            walks := false;
        END IF;
",
        )
        .push_text(&gather_sql())
        .push(
            "
        EXIT WHEN NOT walks OR cardinality(candidate_ids) <= exact_budget;
        gathers_first := false;
        PERFORM set_config('enable_sort', 'off', true);
        candidate_ids := '{}'::uuid[];
    END LOOP;
    IF cardinality(candidate_ids) > ",
        )
        .push_u64(u64::from(EXACT_WINDOWS))
        .push(
            " * signature_window THEN
",
        )
        .push_text(&ranked_scan_sql(lane))
        .push(
            "
        RETURN;
    END IF;
    RETURN QUERY
",
        )
        .push_text(&answer)
        .push(
            ";
END;
",
        );
    sql
}

/// Walk the lane's graph: ask for twice the chunks until `target` memories are
/// found, the graph has no more, or the window reaches `cap`.
fn graph_walk_sql(lane: Lane, cap: &SqlText) -> SqlText {
    let mut sql = SqlText::new(
        "        LOOP
            WITH scanned AS MATERIALIZED (
",
    );
    sql.push_text(&candidate_scan_sql(lane, "chunk_window"))
        .push(
            "
            )
            SELECT COALESCE(array_agg(DISTINCT s.entity_id), '{}'::uuid[]), count(*)
              INTO scanned_ids, fetched FROM scanned s;
            SELECT ARRAY(SELECT DISTINCT id FROM unnest(candidate_ids || scanned_ids) id)
              INTO candidate_ids;
            EXIT WHEN fetched < chunk_window
                   OR cardinality(candidate_ids) >= target
                   OR chunk_window >= ",
        )
        .push_text(cap)
        .push(
            ";
            chunk_window := LEAST(chunk_window * 2, ",
        )
        .push_text(cap)
        .push(
            ");
        END LOOP;",
        );
    sql
}

/// The memories that carry the tags asked for, into `tagged`, or NULL when they
/// are more than `exact_budget`: tags that many memories carry narrow little, and
/// the caller drops what lacks them.
///
/// Tags are on the projections, one table for each spiice, and row security
/// keeps a reader from their tag index. The projections are the relations with
/// a tag column whose candidates this function's role may read
/// ([`crate::search_candidates::installation_sql`]), but the Goals' own: a Goal
/// carries no tag. A tag only narrows: what is
/// answered meets every check in [`readable_sql`]. `OFFSET 0` leaves the read to
/// the index on owner and tag: beside it the planner scans a primary key for the
/// schema, over the memories of every owner.
const TAGGED_SQL: &str = "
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
    END IF;";

/// What a caller sends as the kind to search the Goals.
pub(crate) const GOAL_KIND: &str = "goal";

/// The owner, schema, kind and time of storing a call asks for, over any
/// relation `m` that carries them. The graph walk and the scan restrict by them
/// before the limit (`Proxiima.Search.vectorSchemaEligible`). NULL skips the
/// corresponding restriction. Without a kind a call asks for memories, never for
/// Goals (`Proxiima.Search.searchKind`).
fn scope_sql(searched: Searched) -> SqlText {
    let mut sql = SqlText::new(
        "
           AND m.owner_id = ANY($1)
           AND ($6::text[] IS NULL OR m.schema_id = ANY($6::text[]))
           AND ",
    );
    sql.push(match searched {
        Searched::Memories => {
            "($7::text IS NULL OR m.kind = NULLIF($7::text, 'goal')::proxiima_core.memory_kind)"
        }
        Searched::Goals => "$7 = 'goal'",
    })
    .push(
        "
           AND ($8::uuid IS NULL OR m.t >= $8)
           AND ($9::uuid IS NULL OR m.t < $9)",
    );
    sql
}

/// The time of observing a call asks for, over a memory `m`; its head does not
/// carry one.
fn observed_sql() -> SqlText {
    let mut sql = SqlText::new(
        "
           AND (num_nonnulls($10, $11) = 0
                OR (($10 IS NULL OR ",
    );
    sql.push(crate::verbs::query::OBSERVED)
        .push(
            " >= $10)
                    AND ($11 IS NULL OR ",
        )
        .push(crate::verbs::query::OBSERVED)
        .push(" <= $11)")
        .push_text(&crate::verbs::query::dated_turns_sql())
        .push("))");
    sql
}

/// With `heads_only`, a Goal can expose an older version of a memory as the
/// caller's visible head. A series shares one owner
/// (`Proxiima.Identity.seriesContract`), so the head lookup can use the owner's
/// index.
fn visible_head_sql(searched: Searched) -> SqlText {
    let mut sql = SqlText::new(
        "
           AND (NOT $5::boolean",
    );
    if searched == Searched::Memories {
        sql.push(
            "
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))",
        );
    }
    sql.push(
        "
                OR EXISTS (SELECT 1 FROM ",
    )
    .push(searched.heads())
    .push(
        " mh
                            WHERE mh.owner_id=m.owner_id AND mh.t=m.t AND mh.handle=m.handle",
    );
    if searched == Searched::Goals {
        // The planner answers this for all Goals at once, by reading the heads
        // of every Owner, and their row policy is dear for those of others.
        sql.push(" AND mh.owner_id = ANY($1)");
    }
    sql.push("))");
    sql
}

/// The best chunk of each memory in `ids`, scored exactly, once per embedding
/// version it holds. Nothing says yet that the caller may read the memory:
/// [`readable_sql`] does.
fn chunk_scores_sql(lane: Lane, ids: &'static str) -> SqlText {
    let mut sql = SqlText::new(
        "SELECT emb.entity_id, emb.embedding_version,
                       LEAST(1.0, GREATEST(0.0, MAX(
                           NULLIF(1 - (emb.vec OPERATOR(public.<=>) $3), 'NaN'::float8)
                       )))::real AS score
                  FROM proxiima_core.embeddings emb
                 WHERE emb.owner_id = ANY($1)
                   AND emb.model_id = $2
                   AND ",
    );
    sql.push(lane.predicate)
        .push(
            "
                   AND emb.entity_id = ANY(",
        )
        .push(ids)
        .push(
            ")
                 GROUP BY emb.entity_id, emb.embedding_version",
        );
    sql
}

/// The best `target` of `scores` that are at their head embedding version and
/// that the call asks for and may read, best first.
///
/// Every score is sorted before any memory is checked; the checks then run one
/// memory at a time in that order until `target` memories pass. The lateral
/// `LIMIT 1` is what keeps them there: a subquery with a `LIMIT` is never
/// flattened into a join the planner could run over every memory first.
fn readable_sql(lane: Lane, scores: &SqlText, target: &'static str) -> SqlText {
    let mut sql = SqlText::new(
        "        SELECT s.entity_id, s.score
          FROM (",
    );
    sql.push_text(scores)
        .push(
            "
                 ORDER BY score DESC, entity_id DESC) s
         CROSS JOIN LATERAL (",
        )
        .push_text(&eligible_sql(lane, Searched::Memories))
        .push(
            "
                UNION ALL",
        )
        .push_text(&eligible_sql(lane, Searched::Goals))
        .push(
            "
                LIMIT 1) eligible
         ORDER BY s.score DESC, s.entity_id DESC
         LIMIT ",
        )
        .push(target);
    sql
}

/// Whether the call asks for the memory or Goal `s` and may read it at this
/// embedding version.
fn eligible_sql(lane: Lane, searched: Searched) -> SqlText {
    let mut sql = SqlText::new(
        "
               SELECT 1 FROM proxiima_core.embedding_heads head
                 JOIN ",
    );
    sql.push(searched.versions())
        .push(
            " m ON m.t = head.entity_id
                WHERE head.entity_id = s.entity_id
                  AND head.model_id = $2
                  AND head.dim = ",
        )
        .push_u64(u64::try_from(lane.width).unwrap_or_default())
        .push(
            "
                  AND head.embedding_version = s.embedding_version",
        )
        .push_text(&scope_sql(searched))
        .push_text(&observed_sql())
        .push_text(&visible_head_sql(searched));
    sql
}

/// Gather the memories the call asks for into `candidate_ids`, an array because
/// the planner knows its length: all of them, or one past `exact_budget` while a
/// walk is still the other choice, and as many again of those that a Goal shows
/// the caller. Heads narrow what is ranked, so a schema or
/// kind the call leaves out never fills a window; a time of observing is on the
/// versions alone, and tags have gathered theirs, which the rest narrows. They only narrow it: what is
/// answered meets every check in [`readable_sql`]. Each branch is its own
/// statement, because planning a read of `memory` that never runs costs more
/// than reading a small owner's heads.
fn gather_sql() -> SqlText {
    const LIMIT: &str = "
                 LIMIT CASE WHEN walks THEN exact_budget + 1 END";
    let scope = scope_sql(Searched::Memories);
    let visible_head = visible_head_sql(Searched::Memories);
    let mut sql = SqlText::new(
        "        IF $7 = 'goal' THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM ",
    );
    sql.push(Searched::Goals.versions())
        .push(
            " m
                 WHERE (tagged IS NULL OR m.t = ANY(tagged))",
        )
        .push_text(&scope_sql(Searched::Goals))
        .push_text(&observed_sql())
        .push_text(&visible_head_sql(Searched::Goals))
        .push(
            ");
        ELSIF tagged IS NOT NULL THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE m.t = ANY(tagged)",
        )
        .push_text(&scope)
        .push_text(&observed_sql())
        .push_text(&visible_head)
        .push(
            ");
        ELSIF $5::boolean AND num_nonnulls($10, $11) = 0 THEN
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.memory_head m
                 WHERE true",
        )
        .push_text(&scope)
        .push(LIMIT)
        .push(
            ");
            IF NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL THEN
                candidate_ids := ARRAY(
                    SELECT unnest(candidate_ids)
                     UNION
                    (SELECT m.t FROM proxiima_core.goal_visible_memory_heads() v
                      JOIN proxiima_core.live_memory m ON m.t = v.memory_t
                     WHERE true",
        )
        .push_text(&scope)
        .push(LIMIT)
        .push(
            "));
            END IF;
        ELSE
            candidate_ids := ARRAY(
                SELECT m.t FROM proxiima_core.live_memory m
                 WHERE true",
        )
        .push_text(&scope)
        .push_text(&observed_sql())
        .push_text(&visible_head)
        .push(LIMIT)
        .push(
            ");
        END IF;",
        );
    sql
}

/// The chunks of the memories in `ids`, nearest signature first.
///
/// A chunk's distance is the inner product of its signs with the query, whose
/// components are rounded to eight levels, two to a standard deviation. Written
/// in binary the levels are three bit strings, `fours`, `twos` and `ones`, and
/// the inner product falls as the sum of the three Hamming distances, weighted
/// 4, 2 and 1, rises. A sign the query barely holds then counts less than one it
/// holds strongly, which halves the texts scored for the same answer against one
/// Hamming distance.
///
/// `OFFSET 0` keeps the distance in the subquery, computed once per chunk.
fn signature_ranking_sql(lane: Lane, ids: &'static str) -> SqlText {
    let mut sql = SqlText::new(
        "(SELECT emb.entity_id,
                         4 * (emb.signature OPERATOR(public.<~>) fours)
                           + 2 * (emb.signature OPERATOR(public.<~>) twos)
                           + (emb.signature OPERATOR(public.<~>) ones) AS distance
                    FROM unnest(",
    );
    sql.push(ids)
        .push(
            ") eligible(t)
                    JOIN proxiima_core.embeddings emb ON emb.entity_id = eligible.t
                   WHERE emb.owner_id = ANY($1)
                     AND emb.model_id = $2
                     AND ",
        )
        .push(lane.predicate)
        .push(
            "
                  OFFSET 0)",
        );
    sql
}

/// Rank the memories in `candidate_ids` by signature, chunk by chunk, score them
/// exactly in that order, a window at a time, each time twice what was scored,
/// and return the best `target`.
///
/// A window answers when it holds `target` memories the caller may read and at
/// most `SIGNATURE_FAR_PERCENT` of the best of them have no chunk nearer than
/// the middle of all that was scored. Only what is answered counts there: a
/// forgotten head near the query would speak for memories the window has not
/// reached. A chunk of an older embedding version speaks for its memory, since
/// every version embeds the memory's one text. The middle is taken by distance,
/// not by place, and a window takes every chunk as near as its last one: ties
/// have no order.
/// `width_bucket` finds both edges in the sorted distances, which are whole
/// numbers. The last window holds every chunk, so its answer is the exact one.
fn ranked_scan_sql(lane: Lane) -> SqlText {
    let held = SqlText::new(
        "SELECT * FROM unnest(held_ids, held_versions, held_scores)
                         held(entity_id, embedding_version, score)",
    );
    let answer = readable_sql(lane, &held, "target");
    let mut sql = SqlText::new(
        "            SELECT string_agg((level >> 2 & 1)::text, '' ORDER BY place)::bit varying,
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
              FROM ",
    );
    sql.push_text(&signature_ranking_sql(lane, "candidate_ids"))
        .push(
            " near;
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
                  FROM (",
        )
        .push_text(&chunk_scores_sql(lane, "candidate_ids"))
        .push(
            ") w;
                SELECT array_agg(best.entity_id ORDER BY best.score DESC, best.entity_id DESC),
                       array_agg(best.score ORDER BY best.score DESC, best.entity_id DESC)
                  INTO best_ids, best_scores
                  FROM (
",
        )
        .push_text(&answer)
        .push(
            ") best;
                SELECT count(*) INTO far FROM unnest(best_ids) id
                 WHERE id <> ALL(ranked_ids[
                           1:width_bucket(distances[scored / 2 + 1] - 0.5, distances)]);
                EXIT WHEN cardinality(best_ids) = target AND far * 100 <= target * ",
        )
        .push_u64(u64::from(SIGNATURE_FAR_PERCENT))
        .push(
            ";
            END LOOP;
            RETURN QUERY SELECT * FROM unnest(best_ids, best_scores);",
        );
    sql
}

fn candidate_scan_sql(lane: Lane, limit: &'static str) -> SqlText {
    let public = SqlText::new("::public.");
    let vec = SqlText::fill(lane.vec, &[("::", &public)]);
    let cast = SqlText::fill(lane.cast, &[("::", &public)]);
    let mut sql = SqlText::new(
        "            SELECT emb.entity_id
              FROM proxiima_core.embeddings emb
             WHERE ",
    );
    sql.push(lane.predicate)
        .push(
            "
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
                    WHERE m.t = emb.entity_id",
        )
        .push_text(&scope_sql(Searched::Memories))
        .push_text(&observed_sql())
        .push_text(&visible_head_sql(Searched::Memories))
        .push(
            "
               )
             ORDER BY ",
        )
        .push_text(&vec)
        .push(" OPERATOR(public.<=>) $3")
        .push_text(&cast)
        .push(
            "
             LIMIT ",
        )
        .push(limit);
    sql
}

/// Bind the chunk budget at four and what narrows from five on as the function
/// does.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn candidate_scan_sql_for_tests(dim: EmbeddingDim) -> SqlText {
    candidate_scan_sql(Lane::of(dim), "$4")
}

/// `EXACT_SCAN_RATIO`, for a test that seeds an owner large enough to walk.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub const EXACT_SCAN_RATIO_FOR_TESTS: u32 = EXACT_SCAN_RATIO;

/// The exact scores a call answers with. Bind the target at four, what narrows
/// from five on as the function does, and the memories to score at twelve.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn exact_scores_sql_for_tests(dim: EmbeddingDim) -> SqlText {
    let lane = Lane::of(dim);
    readable_sql(lane, &chunk_scores_sql(lane, "$12::uuid[]"), "$4")
}

mod debt;
pub(crate) use debt::{
    DEBT_LEASE_RENEW_INTERVAL, DEBT_LEASE_SECONDS, InFlightIntent, OwnerUnsentScope, PriorDebt,
    SettleDebtError, StagedPublishIntent, drain_debt_with_lease,
    find_in_flight_intents_for_entities, find_in_flight_intents_for_owner,
    invalidate_publish_intents, release_failed_publish_intents, renew_publish_intents,
    resolve_prior_debt_for_takeover, settle_entity_debt, settle_owner_debt, sweep_index,
    sweep_index_bounded, sweep_index_bounded_with_lease,
};
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub use debt::{heads_after_sql_for_tests, heads_first_sql_for_tests, heads_is_head_sql_for_tests};
