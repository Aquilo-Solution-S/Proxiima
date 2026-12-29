//! A word search ordered by when its rows happened. The installed functions
//! order by when a row was stored, and a backdated match can be anywhere after
//! its own day in that stream, so this reads batch after batch in one
//! statement, then orders by the observation clock.

use proxiima_core::verbs::query::UNDATED_TURN_RECENCY;
use proxiima_core::{FactPayload, UtteranceV1};

use super::{
    CandidateWindow, Hit, HitBatch, MemorySearchRequest, OBSERVED, PgConnection, SpiiceScan,
    SqlText, StorageError, SubstringArm, SupersessionStatus, TagMatch, kind_literal, like_pattern,
    map_err, statement_bound,
};

/// Only the oldest id of a full batch starts another function call. The
/// function orders by id in recency mode, independently of lexical scores.
/// The projection is keyed by memory, so it yields one row per version.
fn matches_sql(table: &str, substring: bool) -> Result<SqlText, StorageError> {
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
            " $9, true, $10, $11, $12, $4, $5) c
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
        FROM batches b JOIN proxiima_core.live_memory m ON m.t = b.t",
        );
    Ok(sql)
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
    let budget = super::candidate_overfetch(req, limit, spiice.head().overfetch_k)
        .max(limit.saturating_add(1));
    let table = &spiice.head().projection_table;
    let mut sql = SqlText::new("WITH ranked AS MATERIALIZED (");
    sql.push_text(&matches_sql(table, false)?)
        .push(") SELECT t, lexical_score FROM (SELECT * FROM ranked");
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
            " UNION ALL SELECT fallback.* FROM (
                SELECT o.owner_id, array_agg(s.schema_id ORDER BY s.schema_id) AS schemas
                FROM unnest($7::uuid[]) o(owner_id) CROSS JOIN unnest($17::text[]) s(schema_id)
                WHERE NOT EXISTS (SELECT 1 FROM ranked r
                    WHERE r.owner_id = o.owner_id AND r.schema_id = s.schema_id)
                GROUP BY o.owner_id
            ) missing CROSS JOIN LATERAL (",
        )
        .push_text(&matches_sql(table, true)?)
        .push(") fallback");
    }
    sql.push(
        ") candidates WHERE ($6::timestamptz IS NULL OR (at, t) < ($6, $13::uuid))
        AND ($14::real IS NULL OR lexical_score >= $14)
        ORDER BY at DESC, t DESC LIMIT ",
    )
    .push_u64(u64::from(budget));
    let before = super::recency_seek(req);
    let window = CandidateWindow::of(req);
    let mut query = sqlx::query_as::<_, (uuid::Uuid, f32)>(sql)
        .bind(query_text)
        .bind(i64::from(spiice.head().overfetch_k))
        .bind((!req.tags.is_empty()).then_some(&req.tags))
        .bind(window.observed_since)
        .bind(window.observed_until)
        .bind(before.map(|(at, _)| at))
        .bind(super::search_owner_ids(req))
        .bind(spiice.schema_ids())
        .bind(rescue)
        .bind(matches!(req.supersession, SupersessionStatus::HeadsOnly))
        .bind(kind_literal(req.kind))
        .bind(matches!(req.tag_match, TagMatch::All))
        .bind(before.map(|(_, id)| id))
        .bind(req.min_score)
        .bind(window.stored_since);
    if !substring_schemas.is_empty() {
        query = query.bind(like_pattern(query_text)).bind(substring_schemas);
    }
    let rows = query.fetch_all(connection).await.map_err(map_err)?;
    Ok(HitBatch {
        bound: statement_bound(rows.len(), budget),
        rows: rows
            .into_iter()
            .map(|(id, score)| Hit::lexical(id, score))
            .collect(),
        recency_resume_before: None,
    })
}
