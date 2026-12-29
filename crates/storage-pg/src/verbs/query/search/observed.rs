//! The installed lexical functions seek by version id. A backdated match can
//! be anywhere after its own day in that stream, so read successive batches in
//! one statement, then take the requested window on the observation clock. No projection
//! privileges or function signature changes are needed.

use proxiima_core::verbs::query::UNDATED_TURN_RECENCY;
use proxiima_core::{FactPayload, UtteranceV1};

use super::{
    Hit, HitBatch, MemorySearchRequest, OBSERVED, PgConnection, SearchOrder, SpiiceScan, SqlText,
    StorageError, SubstringArm, SupersessionStatus, TagMatch, candidate_order, kind_literal,
    like_pattern, map_err, statement_bound, uses_hybrid_fusion,
};

/// Only the oldest id of a full batch starts another function call. The
/// function orders by id in recency mode, independently of lexical scores.
/// The projection is keyed by memory, so it yields one row per version.
fn matches_sql(table: &str, substring: bool, dated: bool) -> Result<SqlText, StorageError> {
    let name = crate::search_candidates::function_name(table, substring)?;
    let mut sql = SqlText::new(
        "WITH RECURSIVE batches(t, lexical_score, position) AS (
            SELECT NULL::uuid, NULL::real, $2::bigint
            UNION ALL
            SELECT batch.* FROM batches prev CROSS JOIN LATERAL (
                SELECT c.t, c.lexical_score, row_number() OVER (ORDER BY c.t DESC)
                FROM ",
    );
    sql.push_ident(&name)
        .push(if substring {
            "($16, $2, $3, $15, NULL, prev.t, ARRAY[missing.owner_id], missing.schemas,"
        } else {
            "($1, $2, $3, $15, NULL, prev.t, $7, $8,"
        })
        .push(
            " $9, true, $10, $11, $12) c
            ) batch WHERE prev.position = $2
        )
        SELECT m.t, m.owner_id, m.schema_id,
               CASE WHEN m.schema_id = '",
        );
    // A turn sent without a time is the oldest here, as `recency_at` ranks it.
    sql.push(<UtteranceV1 as FactPayload>::SCHEMA_ID)
        .push(
            "' AND m.occurred_at = proxiima_core.memory_created_at(m.t)
                    THEN to_timestamp(-",
        )
        .push_u64(UNDATED_TURN_RECENCY.unix_timestamp().unsigned_abs())
        .push(") ELSE ")
        .push(OBSERVED)
        .push(
            " END AS at,
               b.lexical_score
        FROM batches b JOIN proxiima_core.live_memory m ON m.t = b.t
        WHERE ($4::timestamptz IS NULL OR ",
        )
        .push(OBSERVED)
        .push(" >= $4) AND ($5::timestamptz IS NULL OR ")
        .push(OBSERVED)
        .push(" <= $5)");
    if dated {
        sql.push_text(&super::dated_turns_sql());
    }
    Ok(sql)
}

/// Pure lexical relevance spends one budget on ranked hits and one per
/// distinct set of missing substring schemas, as in `substring_fallback_groups`.
/// The returned position lets the caller detect a full window even when
/// several short windows together exceed the budget.
fn select_windows(sql: &mut SqlText, req: &MemorySearchRequest, budget: u32) {
    let order = candidate_order(req);
    if order == SearchOrder::Relevance && !uses_hybrid_fusion(req) {
        sql.push(
            " SELECT t, lexical_score, position FROM (
                       SELECT t, lexical_score, row_number() OVER (
                           PARTITION BY missing_schemas ORDER BY lexical_score DESC, t DESC
                       ) AS position FROM hits
                   ) ranked_windows WHERE position <= ",
        )
        .push_u64(u64::from(budget));
    } else {
        sql.push(
            " SELECT t, lexical_score, row_number() OVER () FROM (
                       SELECT t, lexical_score FROM hits ORDER BY ",
        )
        .push(match order {
            SearchOrder::Relevance => "lexical_score DESC, t DESC",
            SearchOrder::Recency => "at DESC, t DESC",
        })
        .push(" LIMIT ")
        .push_u64(u64::from(budget))
        .push(") page");
    }
}

pub(super) async fn scan(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    spiice: &SpiiceScan<'_>,
    query_text: &str,
    limit: u32,
    rescue: bool,
) -> Result<HitBatch, StorageError> {
    // The projection cap bounds each function call, not the merged rows.
    // Once the keyset and floor apply, one more row witnesses another page.
    // A fused leg still selects its fixed relevance window before paging.
    let overfetch = super::candidate_overfetch(req, limit, spiice.head().overfetch_k);
    let budget = match candidate_order(req) {
        SearchOrder::Recency => overfetch.max(limit.saturating_add(1)),
        SearchOrder::Relevance => overfetch,
    };
    let table = &spiice.head().projection_table;
    let dated = super::leaves_undated_turns_out(req);
    let mut sql = SqlText::new("WITH ranked AS MATERIALIZED (");
    sql.push_text(&matches_sql(table, false, dated)?).push(
        "), hits AS (
            SELECT * FROM (SELECT ranked.*, NULL::text[] AS missing_schemas FROM ranked",
    );
    // Fallback depends on ranked presence in the selected window, before
    // the cursor or score floor. Only probe missing owner/schema pairs.
    let substring_schemas: Vec<_> = spiice
        .schemas
        .iter()
        .filter(|p| p.substring != SubstringArm::Off)
        .map(|p| p.schema_id.as_str())
        .collect();
    if !substring_schemas.is_empty() {
        sql.push(
            " UNION ALL SELECT fallback.*, missing.schemas FROM (
                SELECT o.owner_id, array_agg(s.schema_id ORDER BY s.schema_id) AS schemas
                FROM unnest($7::uuid[]) o(owner_id) CROSS JOIN unnest($17::text[]) s(schema_id)
                WHERE NOT EXISTS (SELECT 1 FROM ranked r
                    WHERE r.owner_id = o.owner_id AND r.schema_id = s.schema_id)
                GROUP BY o.owner_id
            ) missing CROSS JOIN LATERAL (",
        )
        .push_text(&matches_sql(table, true, dated)?)
        .push(") fallback");
    }
    sql.push(
        ") candidates WHERE ($6::timestamptz IS NULL OR (at, t) < ($6, $13::uuid))
        AND ($14::real IS NULL OR lexical_score >= $14))",
    );
    select_windows(&mut sql, req, budget);
    let before = super::recency_seek(req);
    let mut query = sqlx::query_as::<_, (uuid::Uuid, f32, i64)>(sql)
        .bind(query_text)
        .bind(i64::from(spiice.head().overfetch_k))
        .bind((!req.tags.is_empty()).then_some(&req.tags))
        .bind(req.since)
        .bind(req.until)
        .bind(before.map(|(at, _)| at))
        .bind(super::search_owner_ids(req))
        .bind(spiice.schema_ids())
        .bind(rescue)
        .bind(matches!(req.supersession, SupersessionStatus::HeadsOnly))
        .bind(kind_literal(req.kind))
        .bind(matches!(req.tag_match, TagMatch::All))
        .bind(before.map(|(_, id)| id))
        .bind(req.min_score.filter(|_| !uses_hybrid_fusion(req)))
        .bind(super::stored_since(req.since));
    if !substring_schemas.is_empty() {
        query = query.bind(like_pattern(query_text)).bind(substring_schemas);
    }
    let rows = query.fetch_all(connection).await.map_err(map_err)?;
    let largest = rows.iter().map(|row| row.2).max().unwrap_or(0);
    Ok(HitBatch {
        bound: statement_bound(usize::try_from(largest).unwrap_or(usize::MAX), budget),
        rows: rows
            .into_iter()
            .map(|(id, score, _)| Hit::lexical(id, score))
            .collect(),
        recency_resume_before: None,
    })
}
