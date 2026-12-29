//! Direct-ground retraction inspection for `proxiima://memories/retracted-grounds`
//! and the passive `retracted_grounds` count badge on `proxiima://memory/{id}`
//! and `proxiima://memories`.
//!
//! Both entry points share [`inspect_rows_on_connection`], so the resource and
//! the per-memory read badge always apply the exact same schema provenance
//! rules, `PgLifecycleScope` forgotten probe, and `erased_pin_target` witness
//! check.

use std::collections::{HashMap, HashSet};

use proxiima_core::read_models::{
    DerivedMemoryKind, GroundingProvenance, GroundingSchemaSpec, MemorySchemaSpec,
    RetractedGroundsEntry, RetractedGroundsPage, RetractedGroundsRequest, RetractedGroundsSummary,
    resolve_memory_schema,
};
use proxiima_core::verbs::schema::MemorySearchProjection;
use proxiima_core::{
    EdgeKind, EdgeTargetProjection, EntityKind, MemoryId, OwnerId, RetractedGroundClassification,
    SchemaId, SeriesHandle, SidecarPayload, SqlText, StorageError,
};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::map_err;
use crate::pg_enums::{PgMemoryKind, memory_payload_kind};
use crate::pin_fields;
use crate::sidecars::{PgSidecarKey, PgSidecarReadCtx, PgSidecarRegistryFrozen};

use super::lineage::{
    external_edges_on_connection, load_snippets_on_connection, unread_targets_amid_live_reads,
};
use super::search::Searched;

/// Upper bound on the caller-visible retracted target set (`forgotten` plus
/// `erased`) passed directly into the in-SQL array overlap filter. Above this
/// cap the listing fetches newest-first derived-head batches and inspects their
/// grounds in one batched `unread_targets_amid_live_reads` lookup per batch.
const REVERSE_RETRACTED_TARGET_CAP: usize = 4096;

/// Derived-head window scanned per SQL round-trip when filtering against a
/// bounded `retracted_ids` set.
///
/// Under forced row-level security, PostgreSQL's `arrayoverlap` (`&&`) is not
/// `LEAKPROOF`, so driving from `live_memory` cannot push `origins &&` into
/// `memory_origins_gin` and instead scans every Fact and historical version via
/// `memory_owner_t_handle_idx`. Driving from the partial kind indexes on
/// `memory_head` (`memory_head_owner_abstraction_t_idx` and
/// `memory_head_owner_perspective_t_idx`) scans zero Facts and zero superseded
/// versions, and bounding each window keeps the planner cost well below
/// PostgreSQL's default `jit_above_cost` (100,000).
const REVERSE_HEAD_BATCH: usize = 2000;

/// Derived-head window scanned per SQL round-trip in the forward fallback
/// (when more than `REVERSE_RETRACTED_TARGET_CAP` retracted targets exist).
const FORWARD_HEAD_BATCH: usize = 200;

const FORGOTTEN_PROBE_SQL: &str = "SELECT m.t
   FROM proxiima_core.memory_including_forgotten m
  WHERE m.owner_id = ANY($1::uuid[])
    AND m.forgotten_at IS NOT NULL
  LIMIT $2";

#[derive(Debug, Clone)]
struct CandidateRow {
    t: Uuid,
    handle: Uuid,
    owner_id: Uuid,
    kind: PgMemoryKind,
    schema_id: String,
    sidecar_tables: Vec<String>,
    created_at: time::OffsetDateTime,
    origins: Vec<Uuid>,
}

impl CandidateRow {
    fn stamped(&self) -> StampedRow<'_> {
        StampedRow {
            t: self.t,
            kind: self.kind.into(),
            schema_id: &self.schema_id,
            sidecar_tables: &self.sidecar_tables,
        }
    }
}

/// What says where the payload of a memory row is.
pub(super) struct StampedRow<'a> {
    pub(super) t: Uuid,
    pub(super) kind: EntityKind,
    pub(super) schema_id: &'a str,
    pub(super) sidecar_tables: &'a [String],
}

/// Wire row returned by `meta LEFT JOIN live_memory` so each SQL round-trip
/// reports how many `memory_head` rows were scanned and the oldest head `t`
/// visited, even when zero rows matched or all scanned heads were forgotten.
#[derive(Debug, sqlx::FromRow)]
struct WindowRow {
    scanned: i64,
    oldest_t: Option<Uuid>,
    t: Option<Uuid>,
    handle: Option<Uuid>,
    owner_id: Option<Uuid>,
    kind: Option<PgMemoryKind>,
    schema_id: Option<String>,
    sidecar_tables: Option<Vec<String>>,
    created_at: Option<time::OffsetDateTime>,
    origins: Option<Vec<Uuid>>,
}

#[derive(Debug, sqlx::FromRow)]
struct DirectCandidateRow {
    t: Uuid,
    handle: Uuid,
    owner_id: Uuid,
    kind: PgMemoryKind,
    schema_id: String,
    sidecar_tables: Vec<String>,
    created_at: time::OffsetDateTime,
    origins: Vec<Uuid>,
}

impl From<DirectCandidateRow> for CandidateRow {
    fn from(row: DirectCandidateRow) -> Self {
        Self {
            t: row.t,
            handle: row.handle,
            owner_id: row.owner_id,
            kind: row.kind,
            schema_id: row.schema_id,
            sidecar_tables: row.sidecar_tables,
            created_at: row.created_at,
            origins: row.origins,
        }
    }
}

struct WindowBatch {
    scanned: usize,
    oldest_t: Option<Uuid>,
    candidates: Vec<CandidateRow>,
}

fn decode_window_rows(rows: Vec<WindowRow>) -> WindowBatch {
    let Some(first) = rows.first() else {
        return WindowBatch {
            scanned: 0,
            oldest_t: None,
            candidates: Vec::new(),
        };
    };
    let scanned = usize::try_from(first.scanned.max(0)).unwrap_or(usize::MAX);
    let oldest_t = first.oldest_t;
    let mut candidates = Vec::new();
    for row in rows {
        if let (
            Some(t),
            Some(handle),
            Some(owner_id),
            Some(kind),
            Some(schema_id),
            Some(sidecar_tables),
            Some(created_at),
            Some(origins),
        ) = (
            row.t,
            row.handle,
            row.owner_id,
            row.kind,
            row.schema_id,
            row.sidecar_tables,
            row.created_at,
            row.origins,
        ) {
            candidates.push(CandidateRow {
                t,
                handle,
                owner_id,
                kind,
                schema_id,
                sidecar_tables,
                created_at,
                origins,
            });
        }
    }
    WindowBatch {
        scanned,
        oldest_t,
        candidates,
    }
}

/// Shared schema and sidecar context for retracted-grounds inspection.
struct InspectionCtx<'a> {
    sidecars: &'a PgSidecarRegistryFrozen,
    all_read_owners: &'a [Uuid],
    grounding: &'a [GroundingSchemaSpec],
    schemas: &'a [MemorySchemaSpec],
}

fn pg_kind_text(kind: DerivedMemoryKind) -> &'static str {
    match kind {
        DerivedMemoryKind::Abstraction => "abstraction",
        DerivedMemoryKind::Perspective => "perspective",
    }
}

/// Provenance classification derived from [`GroundingSchemaSpec`], keyed by
/// `(kind, schema_id)` so a schema id registered with different provenance on
/// Abstraction and Perspective never misclassifies either layer.
struct ProvenanceLists<'a> {
    payload_only_kinds: Vec<&'static str>,
    payload_only_schemas: Vec<&'a str>,
    excluded_kinds: Vec<&'static str>,
    excluded_schemas: Vec<&'a str>,
}

impl<'a> ProvenanceLists<'a> {
    fn from_specs(grounding: &'a [GroundingSchemaSpec], filter: Option<DerivedMemoryKind>) -> Self {
        let mut payload_only: Vec<(&'static str, &'a str)> = Vec::new();
        let mut excluded: Vec<(&'static str, &'a str)> = Vec::new();
        for spec in grounding {
            if filter.is_some_and(|wanted| spec.kind != wanted) {
                continue;
            }
            let pair = (pg_kind_text(spec.kind), spec.schema_id.as_str());
            match spec.provenance {
                GroundingProvenance::OriginEdges => {}
                GroundingProvenance::PayloadOnly { .. } => payload_only.push(pair),
                GroundingProvenance::None => excluded.push(pair),
            }
        }
        payload_only.sort_unstable();
        payload_only.dedup();
        excluded.sort_unstable();
        excluded.dedup();
        let (payload_only_kinds, payload_only_schemas) = payload_only.into_iter().unzip();
        let (excluded_kinds, excluded_schemas) = excluded.into_iter().unzip();
        Self {
            payload_only_kinds,
            payload_only_schemas,
            excluded_kinds,
            excluded_schemas,
        }
    }

    fn has_excluded(&self) -> bool {
        !self.excluded_schemas.is_empty()
    }

    fn has_payload_only(&self) -> bool {
        !self.payload_only_schemas.is_empty()
    }
}

fn provenance_for(
    grounding: &[GroundingSchemaSpec],
    kind: DerivedMemoryKind,
    schema_id: &str,
) -> GroundingProvenance {
    grounding
        .iter()
        .find(|spec| spec.kind == kind && spec.schema_id.as_str() == schema_id)
        .map_or(GroundingProvenance::OriginEdges, |spec| spec.provenance)
}

enum ScanStrategy {
    Empty,
    Reverse(Vec<Uuid>),
    Forward,
}

fn empty_page() -> RetractedGroundsPage {
    RetractedGroundsPage {
        memories: Vec::new(),
        next_cursor: None,
    }
}

/// Page live head Abstractions and Perspectives whose direct grounds include at
/// least one readable forgotten or witnessed erased Memory, newest first.
pub(crate) async fn list_retracted_grounds_on_connection(
    connection: &mut PgConnection,
    sidecars: &PgSidecarRegistryFrozen,
    read_owners: &[OwnerId],
    req: &RetractedGroundsRequest,
    grounding: &[GroundingSchemaSpec],
    schemas: &[MemorySchemaSpec],
    projections: &[MemorySearchProjection],
) -> Result<RetractedGroundsPage, StorageError> {
    list_retracted_grounds_with_bounds_on_connection(
        connection,
        sidecars,
        read_owners,
        req,
        grounding,
        schemas,
        projections,
        REVERSE_RETRACTED_TARGET_CAP,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn list_retracted_grounds_with_bounds_on_connection(
    connection: &mut PgConnection,
    sidecars: &PgSidecarRegistryFrozen,
    read_owners: &[OwnerId],
    req: &RetractedGroundsRequest,
    grounding: &[GroundingSchemaSpec],
    schemas: &[MemorySchemaSpec],
    projections: &[MemorySearchProjection],
    reverse_cap: usize,
    window_cap_override: Option<usize>,
) -> Result<RetractedGroundsPage, StorageError> {
    if read_owners.is_empty() {
        return Ok(empty_page());
    }
    let all_read_owners: Vec<Uuid> = read_owners
        .iter()
        .copied()
        .map(OwnerId::into_inner)
        .collect();
    let target_owners = match req.target_owner {
        Some(owner) if read_owners.contains(&owner) => vec![owner.into_inner()],
        Some(_) => return Ok(empty_page()),
        None => all_read_owners.clone(),
    };
    let strategy =
        choose_scan_strategy_on_connection(connection, &all_read_owners, reverse_cap).await?;
    if matches!(strategy, ScanStrategy::Empty) {
        return Ok(empty_page());
    }
    let has_goal_routes = has_goal_visible_routes_on_connection(connection).await?;
    let page_len = usize::try_from(req.limit.get()).unwrap_or(usize::MAX);
    let needed = page_len.saturating_add(1);
    let lists = ProvenanceLists::from_specs(grounding, req.kind);
    let ctx = InspectionCtx {
        sidecars,
        all_read_owners: &all_read_owners,
        grounding,
        schemas,
    };

    let mut verified: Vec<(CandidateRow, RetractedGroundsSummary)> = Vec::new();
    let mut loaded_payloads: HashMap<MemoryId, SidecarPayload> = HashMap::new();
    let mut scan_after = req.after.map(MemoryId::into_inner);

    while verified.len() < needed {
        let Some((window_cap, batch)) = fetch_next_window_on_connection(
            connection,
            &strategy,
            &target_owners,
            &lists,
            req.kind,
            has_goal_routes,
            scan_after,
            window_cap_override,
        )
        .await?
        else {
            break;
        };
        let exhausted = batch.scanned < window_cap || batch.oldest_t.is_none();
        if !batch.candidates.is_empty() {
            let (mut summaries, payloads) =
                inspect_rows_on_connection(connection, &ctx, &batch.candidates, true).await?;
            loaded_payloads.extend(payloads);
            for row in batch.candidates {
                let id = MemoryId::new(row.t);
                if let Some(summary) = summaries.remove(&id) {
                    verified.push((row, summary));
                    if verified.len() >= needed {
                        break;
                    }
                }
            }
        }
        if exhausted {
            break;
        }
        scan_after = batch.oldest_t;
    }

    let has_more = verified.len() > page_len;
    verified.truncate(page_len);
    let next_cursor = has_more
        .then(|| verified.last().map(|(row, _)| MemoryId::new(row.t)))
        .flatten();
    let memories = hydrate_entries_on_connection(
        connection,
        sidecars,
        schemas,
        projections,
        verified,
        loaded_payloads,
    )
    .await?;
    Ok(RetractedGroundsPage {
        memories,
        next_cursor,
    })
}

/// Inspect direct-ground retraction for the given live derived `memory_ids`.
pub(crate) async fn retracted_grounds_for_ids_on_connection(
    connection: &mut PgConnection,
    sidecars: &PgSidecarRegistryFrozen,
    read_owners: &[OwnerId],
    memory_ids: &[MemoryId],
    grounding: &[GroundingSchemaSpec],
    schemas: &[MemorySchemaSpec],
) -> Result<HashMap<MemoryId, RetractedGroundsSummary>, StorageError> {
    if read_owners.is_empty() || memory_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let all_read_owners: Vec<Uuid> = read_owners
        .iter()
        .copied()
        .map(OwnerId::into_inner)
        .collect();
    let ids: Vec<Uuid> = memory_ids
        .iter()
        .copied()
        .map(MemoryId::into_inner)
        .collect();
    let rows: Vec<DirectCandidateRow> = sqlx::query_as(
        "SELECT m.t, m.handle, m.owner_id, m.kind, m.schema_id, m.sidecar_tables,
                proxiima_core.memory_created_at(m.t) AS created_at, m.origins
           FROM proxiima_core.live_memory m
          WHERE m.t = ANY($1::uuid[])
            AND m.owner_id = ANY($2::uuid[])
            AND m.kind <> 'fact'::proxiima_core.memory_kind",
    )
    .bind(&ids)
    .bind(&all_read_owners)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    if rows.is_empty() {
        return Ok(HashMap::new());
    }
    let candidates: Vec<CandidateRow> = rows.into_iter().map(CandidateRow::from).collect();
    let ctx = InspectionCtx {
        sidecars,
        all_read_owners: &all_read_owners,
        grounding,
        schemas,
    };
    let (summaries, _) = inspect_rows_on_connection(connection, &ctx, &candidates, false).await?;
    Ok(summaries)
}

async fn choose_scan_strategy_on_connection(
    connection: &mut PgConnection,
    all_read_owners: &[Uuid],
    reverse_cap: usize,
) -> Result<ScanStrategy, StorageError> {
    let probe_limit = i64::try_from(reverse_cap.saturating_add(1)).unwrap_or(i64::MAX);
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(&mut *connection).await?;
    let forgotten: Result<Vec<Uuid>, StorageError> = sqlx::query_scalar(FORGOTTEN_PROBE_SQL)
        .bind(all_read_owners)
        .bind(probe_limit)
        .fetch_all(&mut *connection)
        .await
        .map_err(map_err);
    let forgotten = lifecycle.finish(&mut *connection, forgotten).await?;

    let mut erased_sql = SqlText::new(
        "SELECT erased.t
           FROM proxiima_core.erased_pin_target erased
          WHERE erased.kind <> 'goal'::proxiima_core.pin_target_kind
            AND EXISTS (
                SELECT 1
                  FROM proxiima_core.live_memory pinning
                 WHERE (",
    );
    erased_sql
        .push_text(&pin_fields::memory_pin_predicate("pinning.", "erased.t"))
        .push(
            ")
                   AND pinning.owner_id = ANY($1::uuid[])
            )
          LIMIT $2",
        );
    let erased: Vec<Uuid> = sqlx::query_scalar(erased_sql)
        .bind(all_read_owners)
        .bind(probe_limit)
        .fetch_all(&mut *connection)
        .await
        .map_err(map_err)?;

    if forgotten.is_empty() && erased.is_empty() {
        return Ok(ScanStrategy::Empty);
    }
    if forgotten.len() > reverse_cap || erased.len() > reverse_cap {
        return Ok(ScanStrategy::Forward);
    }
    let mut retracted = forgotten;
    retracted.extend(erased);
    retracted.sort_unstable();
    retracted.dedup();
    if retracted.len() > reverse_cap {
        return Ok(ScanStrategy::Forward);
    }
    Ok(ScanStrategy::Reverse(retracted))
}

async fn has_goal_visible_routes_on_connection(
    connection: &mut PgConnection,
) -> Result<bool, StorageError> {
    sqlx::query_scalar(
        "SELECT NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
            AND EXISTS (SELECT 1 FROM proxiima_core.goal_visible_memory_ids())",
    )
    .fetch_one(&mut *connection)
    .await
    .map_err(map_err)
}

fn kind_literal(kind: DerivedMemoryKind) -> &'static str {
    match kind {
        DerivedMemoryKind::Abstraction => "'abstraction'::proxiima_core.memory_kind",
        DerivedMemoryKind::Perspective => "'perspective'::proxiima_core.memory_kind",
    }
}

fn kind_predicate(alias: &'static str, kind: Option<DerivedMemoryKind>) -> &'static str {
    match (alias, kind) {
        ("m.", Some(DerivedMemoryKind::Abstraction)) => {
            "m.kind = 'abstraction'::proxiima_core.memory_kind"
        }
        ("m.", Some(DerivedMemoryKind::Perspective)) => {
            "m.kind = 'perspective'::proxiima_core.memory_kind"
        }
        ("m.", None) => "m.kind <> 'fact'::proxiima_core.memory_kind",
        ("lm.", Some(DerivedMemoryKind::Abstraction)) => {
            "lm.kind = 'abstraction'::proxiima_core.memory_kind"
        }
        ("lm.", Some(DerivedMemoryKind::Perspective)) => {
            "lm.kind = 'perspective'::proxiima_core.memory_kind"
        }
        ("lm.", None) => "lm.kind <> 'fact'::proxiima_core.memory_kind",
        _ => unreachable!("only m. and lm. aliases are used"),
    }
}

/// Emit the per-owner, per-kind lateral SELECT reading only the partial kind
/// indexes on `memory_head` (`memory_head_owner_abstraction_t_idx` and
/// `memory_head_owner_perspective_t_idx`), never touching Fact heads.
fn push_owner_heads_select(sql: &mut SqlText, kind: Option<DerivedMemoryKind>, cap: u64) {
    sql.push(
        "SELECT page.t, page.handle, page.owner_id
           FROM unnest($1::uuid[]) AS req(owner_id)
           CROSS JOIN LATERAL (",
    );
    match kind {
        Some(single) => {
            sql.push(
                "SELECT h.t, h.handle, h.owner_id
                   FROM proxiima_core.memory_head h
                  WHERE h.owner_id = req.owner_id
                    AND h.kind = ",
            )
            .push(kind_literal(single))
            .push(
                "
                    AND ($2::uuid IS NULL OR h.t < $2::uuid)
                  ORDER BY h.t DESC
                  LIMIT ",
            )
            .push_u64(cap);
        }
        None => {
            sql.push(
                "SELECT per_owner.t, per_owner.handle, per_owner.owner_id
                   FROM (
                     (SELECT h.t, h.handle, h.owner_id
                        FROM proxiima_core.memory_head h
                       WHERE h.owner_id = req.owner_id
                         AND h.kind = 'abstraction'::proxiima_core.memory_kind
                         AND ($2::uuid IS NULL OR h.t < $2::uuid)
                       ORDER BY h.t DESC
                       LIMIT ",
            )
            .push_u64(cap)
            .push(
                ")
                     UNION ALL
                     (SELECT h.t, h.handle, h.owner_id
                        FROM proxiima_core.memory_head h
                       WHERE h.owner_id = req.owner_id
                         AND h.kind = 'perspective'::proxiima_core.memory_kind
                         AND ($2::uuid IS NULL OR h.t < $2::uuid)
                       ORDER BY h.t DESC
                       LIMIT ",
            )
            .push_u64(cap)
            .push(
                ")
                   ) per_owner
                  ORDER BY per_owner.t DESC
                  LIMIT ",
            )
            .push_u64(cap);
        }
    }
    sql.push(
        "   ) page
          ORDER BY page.t DESC
          LIMIT ",
    )
    .push_u64(cap);
}

/// Emit the `WITH ... page_heads AS MATERIALIZED (...)` CTE that selects the
/// next `window_cap` newest derived heads (`t < $2`) using the partial kind
/// indexes on `memory_head` (`memory_head_owner_abstraction_t_idx` and
/// `memory_head_owner_perspective_t_idx`), never touching Fact heads.
fn push_page_heads_cte(
    sql: &mut SqlText,
    kind: Option<DerivedMemoryKind>,
    has_goal_routes: bool,
    window_cap: usize,
) {
    let cap = u64::try_from(window_cap).unwrap_or(u64::MAX);
    if has_goal_routes {
        push_goal_routed_heads_cte(sql, kind, cap);
    } else {
        sql.push("WITH page_heads AS MATERIALIZED (");
        push_owner_heads_select(sql, kind, cap);
        sql.push(")");
    }
}

/// Goal-routed head window: combines the owner partial-index arm with
/// `proxiima_core.goal_visible_memory_heads()` (`Proxiima.GoalCollaboration.preferOwnerHead`).
/// Both arms push down `t < $2` and `LIMIT cap`, avoid scanning Fact heads, and
/// preserve older live goal-visible versions when an owner's `memory_head` is
/// forgotten.
fn push_goal_routed_heads_cte(sql: &mut SqlText, kind: Option<DerivedMemoryKind>, cap: u64) {
    sql.push("WITH page_heads AS MATERIALIZED (SELECT combined.t, combined.handle, combined.owner_id FROM ((");
    push_owner_heads_select(sql, kind, cap);
    sql.push(
        ") UNION (
             SELECT v.memory_t AS t, v.memory_handle AS handle, v.owner_id
               FROM proxiima_core.goal_visible_memory_heads() v
               JOIN proxiima_core.live_memory lm ON lm.t = v.memory_t
              WHERE v.owner_id = ANY($1::uuid[])
                AND ($2::uuid IS NULL OR v.memory_t < $2::uuid)
                AND ",
    )
    .push(kind_predicate("lm.", kind))
    .push(
        "
              ORDER BY v.memory_t DESC
              LIMIT ",
    )
    .push_u64(cap)
    .push(")) combined ORDER BY combined.t DESC LIMIT ")
    .push_u64(cap)
    .push(")");
}

fn push_kind_schema_pair_predicate(sql: &mut SqlText, kinds_param: u64, schemas_param: u64) {
    sql.push("(m.kind::text, m.schema_id) IN (SELECT k, s FROM unnest($")
        .push_u64(kinds_param)
        .push("::text[], $")
        .push_u64(schemas_param)
        .push("::text[]) AS pair(k, s))");
}

fn build_reverse_window_sql(
    lists: &ProvenanceLists<'_>,
    kind: Option<DerivedMemoryKind>,
    has_goal_routes: bool,
    window_cap: usize,
) -> SqlText {
    let mut sql = SqlText::new("");
    push_page_heads_cte(&mut sql, kind, has_goal_routes, window_cap);
    sql.push(
        ", meta AS (
             SELECT count(*)::bigint AS scanned,
                    (SELECT t FROM page_heads ORDER BY t ASC LIMIT 1) AS oldest_t
               FROM page_heads
         )
         SELECT meta.scanned, meta.oldest_t,
                matched.t, matched.handle, matched.owner_id, matched.kind, matched.schema_id,
                matched.sidecar_tables, matched.created_at, matched.origins
           FROM meta
           LEFT JOIN (
             SELECT m.t, m.handle, m.owner_id, m.kind, m.schema_id, m.sidecar_tables,
                    m.created_at, m.origins
               FROM page_heads h
               JOIN LATERAL (
                 SELECT m.t, m.handle, m.owner_id, m.kind, m.schema_id, m.sidecar_tables,
                        proxiima_core.memory_created_at(m.t) AS created_at, m.origins
                   FROM proxiima_core.live_memory m
                  WHERE m.t = h.t
                    AND m.handle = h.handle
                    AND m.owner_id = h.owner_id
                    AND ",
    )
    .push(kind_predicate("m.", kind));
    let mut next: u64 = 4;
    if lists.has_excluded() {
        sql.push(" AND NOT ");
        push_kind_schema_pair_predicate(&mut sql, next, next + 1);
        next += 2;
    }
    if lists.has_payload_only() {
        let pk = next;
        let ps = next + 1;
        sql.push(" AND ((NOT ");
        push_kind_schema_pair_predicate(&mut sql, pk, ps);
        sql.push(" AND m.origins && $3::uuid[]) OR (");
        push_kind_schema_pair_predicate(&mut sql, pk, ps);
        sql.push(" AND m.refs && $3::uuid[]))");
    } else {
        sql.push(" AND m.origins && $3::uuid[]");
    }
    sql.push(
        "        LIMIT 1
               ) m ON true
           ) matched ON true
          ORDER BY matched.t DESC NULLS LAST",
    );
    sql
}

fn build_forward_window_sql(
    lists: &ProvenanceLists<'_>,
    kind: Option<DerivedMemoryKind>,
    has_goal_routes: bool,
    window_cap: usize,
) -> SqlText {
    let mut sql = SqlText::new("");
    push_page_heads_cte(&mut sql, kind, has_goal_routes, window_cap);
    sql.push(
        ", meta AS (
             SELECT count(*)::bigint AS scanned,
                    (SELECT t FROM page_heads ORDER BY t ASC LIMIT 1) AS oldest_t
               FROM page_heads
         )
         SELECT meta.scanned, meta.oldest_t,
                matched.t, matched.handle, matched.owner_id, matched.kind, matched.schema_id,
                matched.sidecar_tables, matched.created_at, matched.origins
           FROM meta
           LEFT JOIN (
             SELECT m.t, m.handle, m.owner_id, m.kind, m.schema_id, m.sidecar_tables,
                    m.created_at, m.origins
               FROM page_heads h
               JOIN LATERAL (
                 SELECT m.t, m.handle, m.owner_id, m.kind, m.schema_id, m.sidecar_tables,
                        proxiima_core.memory_created_at(m.t) AS created_at, m.origins
                   FROM proxiima_core.live_memory m
                  WHERE m.t = h.t
                    AND m.handle = h.handle
                    AND m.owner_id = h.owner_id
                    AND ",
    )
    .push(kind_predicate("m.", kind));
    if lists.has_excluded() {
        sql.push(" AND NOT ");
        push_kind_schema_pair_predicate(&mut sql, 3, 4);
    }
    sql.push(
        "        LIMIT 1
               ) m ON true
           ) matched ON true
          ORDER BY matched.t DESC NULLS LAST",
    );
    sql
}

#[allow(clippy::too_many_arguments)]
async fn fetch_next_window_on_connection(
    connection: &mut PgConnection,
    strategy: &ScanStrategy,
    target_owners: &[Uuid],
    lists: &ProvenanceLists<'_>,
    kind: Option<DerivedMemoryKind>,
    has_goal_routes: bool,
    scan_after: Option<Uuid>,
    window_cap_override: Option<usize>,
) -> Result<Option<(usize, WindowBatch)>, StorageError> {
    match strategy {
        ScanStrategy::Empty => Ok(None),
        ScanStrategy::Reverse(retracted_ids) => {
            let cap = window_cap_override.unwrap_or(REVERSE_HEAD_BATCH).max(1);
            Ok(Some((
                cap,
                fetch_reverse_window_on_connection(
                    connection,
                    target_owners,
                    retracted_ids,
                    lists,
                    kind,
                    has_goal_routes,
                    scan_after,
                    cap,
                )
                .await?,
            )))
        }
        ScanStrategy::Forward => {
            let cap = window_cap_override.unwrap_or(FORWARD_HEAD_BATCH).max(1);
            Ok(Some((
                cap,
                fetch_forward_window_on_connection(
                    connection,
                    target_owners,
                    lists,
                    kind,
                    has_goal_routes,
                    scan_after,
                    cap,
                )
                .await?,
            )))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_reverse_window_on_connection(
    connection: &mut PgConnection,
    target_owners: &[Uuid],
    retracted_ids: &[Uuid],
    lists: &ProvenanceLists<'_>,
    kind: Option<DerivedMemoryKind>,
    has_goal_routes: bool,
    after: Option<Uuid>,
    window_cap: usize,
) -> Result<WindowBatch, StorageError> {
    let sql = build_reverse_window_sql(lists, kind, has_goal_routes, window_cap);
    let mut q = sqlx::query_as::<_, WindowRow>(sql)
        .bind(target_owners)
        .bind(after)
        .bind(retracted_ids);
    if lists.has_excluded() {
        q = q.bind(&lists.excluded_kinds).bind(&lists.excluded_schemas);
    }
    if lists.has_payload_only() {
        q = q
            .bind(&lists.payload_only_kinds)
            .bind(&lists.payload_only_schemas);
    }
    let rows = q.fetch_all(&mut *connection).await.map_err(map_err)?;
    Ok(decode_window_rows(rows))
}

#[allow(clippy::too_many_arguments)]
async fn fetch_forward_window_on_connection(
    connection: &mut PgConnection,
    target_owners: &[Uuid],
    lists: &ProvenanceLists<'_>,
    kind: Option<DerivedMemoryKind>,
    has_goal_routes: bool,
    after: Option<Uuid>,
    window_cap: usize,
) -> Result<WindowBatch, StorageError> {
    let sql = build_forward_window_sql(lists, kind, has_goal_routes, window_cap);
    let mut q = sqlx::query_as::<_, WindowRow>(sql)
        .bind(target_owners)
        .bind(after);
    if lists.has_excluded() {
        q = q.bind(&lists.excluded_kinds).bind(&lists.excluded_schemas);
    }
    let rows = q.fetch_all(&mut *connection).await.map_err(map_err)?;
    Ok(decode_window_rows(rows))
}

/// Test-only `EXPLAIN (FORMAT JSON, ANALYZE)` runner for the forgotten probe,
/// entering and exiting `PgLifecycleScope` on the caller's forced-RLS owner
/// transaction.
#[cfg(any(test, feature = "testkit"))]
#[allow(clippy::missing_errors_doc)]
pub async fn explain_retracted_grounds_forgotten_probe_for_tests(
    connection: &mut PgConnection,
    owner_ids: &[Uuid],
) -> Result<serde_json::Value, StorageError> {
    let mut explain = SqlText::new("EXPLAIN (FORMAT JSON, ANALYZE) ");
    explain.push(FORGOTTEN_PROBE_SQL);
    let probe_limit = i64::try_from(REVERSE_RETRACTED_TARGET_CAP + 1).unwrap_or(i64::MAX);
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(&mut *connection).await?;
    let plan: Result<serde_json::Value, StorageError> = sqlx::query_scalar(explain)
        .bind(owner_ids)
        .bind(probe_limit)
        .fetch_one(&mut *connection)
        .await
        .map_err(map_err);
    lifecycle.finish(&mut *connection, plan).await
}

#[cfg(any(test, feature = "testkit"))]
#[must_use]
pub fn retracted_grounds_reverse_window_sql_for_tests(
    grounding: &[GroundingSchemaSpec],
    kind: Option<DerivedMemoryKind>,
    has_goal_routes: bool,
) -> SqlText {
    let lists = ProvenanceLists::from_specs(grounding, kind);
    build_reverse_window_sql(&lists, kind, has_goal_routes, REVERSE_HEAD_BATCH)
}

#[cfg(any(test, feature = "testkit"))]
#[must_use]
pub fn retracted_grounds_forward_window_sql_for_tests(
    grounding: &[GroundingSchemaSpec],
    kind: Option<DerivedMemoryKind>,
    has_goal_routes: bool,
) -> SqlText {
    let lists = ProvenanceLists::from_specs(grounding, kind);
    build_forward_window_sql(&lists, kind, has_goal_routes, FORWARD_HEAD_BATCH)
}

/// Shared direct-ground inspector used by both `list_retracted_grounds` and
/// `retracted_grounds_for`. Returns summaries only for rows with at least one
/// readable forgotten or witnessed erased direct ground, plus any typed
/// sidecar payloads loaded for `PayloadOnly` rows so callers can reuse them.
async fn inspect_rows_on_connection(
    connection: &mut PgConnection,
    ctx: &InspectionCtx<'_>,
    rows: &[CandidateRow],
    include_external_totals: bool,
) -> Result<
    (
        HashMap<MemoryId, RetractedGroundsSummary>,
        HashMap<MemoryId, SidecarPayload>,
    ),
    StorageError,
> {
    if rows.is_empty() {
        return Ok((HashMap::new(), HashMap::new()));
    }
    let payload_rows = rows
        .iter()
        .filter(|row| {
            DerivedMemoryKind::of_memory_kind(row.kind.into()).is_some_and(|kind| {
                matches!(
                    provenance_for(ctx.grounding, kind, &row.schema_id),
                    GroundingProvenance::PayloadOnly { .. }
                )
            })
        })
        .map(CandidateRow::stamped);
    let payloads =
        load_typed_payloads_on_connection(connection, ctx.sidecars, ctx.schemas, payload_rows)
            .await?;

    let (per_row, all_local_grounds) = collect_local_grounds(rows, ctx.grounding, &payloads);
    if all_local_grounds.is_empty() {
        return Ok((HashMap::new(), payloads));
    }

    let unread =
        unread_targets_amid_live_reads(connection, &all_local_grounds, ctx.all_read_owners).await?;
    let forgotten_set: HashSet<MemoryId> = unread
        .forgotten
        .into_iter()
        .map(|node| node.memory_id)
        .collect();
    let erased_set: HashSet<MemoryId> = unread.erased.into_iter().collect();
    if forgotten_set.is_empty() && erased_set.is_empty() {
        return Ok((HashMap::new(), payloads));
    }

    let external_counts = if include_external_totals {
        let matched_ids: Vec<Uuid> = per_row
            .iter()
            .filter(|(_, local, _)| {
                local
                    .iter()
                    .any(|id| forgotten_set.contains(id) || erased_set.contains(id))
            })
            .map(|(id, _, _)| id.into_inner())
            .collect();
        load_external_ground_counts_on_connection(connection, &matched_ids, ctx.all_read_owners)
            .await?
    } else {
        HashMap::new()
    };

    let summaries =
        build_retracted_summaries(per_row, &forgotten_set, &erased_set, &external_counts);
    Ok((summaries, payloads))
}

type RowGrounds = (MemoryId, Vec<MemoryId>, Option<EdgeKind>);

fn collect_local_grounds(
    rows: &[CandidateRow],
    grounding: &[GroundingSchemaSpec],
    payloads: &HashMap<MemoryId, SidecarPayload>,
) -> (Vec<RowGrounds>, Vec<Uuid>) {
    let mut per_row = Vec::with_capacity(rows.len());
    let mut all_local_grounds = Vec::new();
    for row in rows {
        let Some(kind) = DerivedMemoryKind::of_memory_kind(row.kind.into()) else {
            continue;
        };
        let id = MemoryId::new(row.t);
        let (local, external_kind) = match provenance_for(grounding, kind, &row.schema_id) {
            GroundingProvenance::OriginEdges => {
                let ids = dedup_memory_ids(row.origins.iter().copied().map(MemoryId::new));
                (ids, Some(EdgeKind::Origin))
            }
            GroundingProvenance::PayloadOnly { subject_columns } => {
                let ids = payloads
                    .get(&id)
                    .map(|payload| {
                        dedup_memory_ids(payload.references().into_iter().filter_map(|reference| {
                            subject_columns
                                .contains(&reference.field)
                                .then(|| reference.target.memory_id())
                                .flatten()
                        }))
                    })
                    .unwrap_or_default();
                (ids, Some(EdgeKind::Reference))
            }
            GroundingProvenance::None => (Vec::new(), None),
        };
        all_local_grounds.extend(local.iter().copied().map(MemoryId::into_inner));
        per_row.push((id, local, external_kind));
    }
    all_local_grounds.sort_unstable();
    all_local_grounds.dedup();
    (per_row, all_local_grounds)
}

fn build_retracted_summaries(
    per_row: Vec<RowGrounds>,
    forgotten_set: &HashSet<MemoryId>,
    erased_set: &HashSet<MemoryId>,
    external_counts: &HashMap<(MemoryId, EdgeKind), u32>,
) -> HashMap<MemoryId, RetractedGroundsSummary> {
    let mut summaries = HashMap::new();
    for (id, local, external_kind) in per_row {
        let mut forgotten = Vec::new();
        let mut erased: u32 = 0;
        for target in &local {
            // `Proxiima.Edges.projectTarget`, `Proxiima.Edges.retractedGround`.
            let projection = if forgotten_set.contains(target) {
                EdgeTargetProjection::Forgotten
            } else if erased_set.contains(target) {
                EdgeTargetProjection::Erased
            } else {
                EdgeTargetProjection::Redacted
            };
            match projection.retracted_ground() {
                RetractedGroundClassification::ForgottenId => forgotten.push(*target),
                RetractedGroundClassification::ErasedCount => {
                    erased = erased.saturating_add(1);
                }
                RetractedGroundClassification::None => {}
            }
        }
        if forgotten.is_empty() && erased == 0 {
            continue;
        }
        forgotten.sort_unstable_by(|a, b| b.cmp(a));
        let external = external_kind
            .and_then(|kind| external_counts.get(&(id, kind)).copied())
            .unwrap_or(0);
        let grounds = u32::try_from(local.len())
            .unwrap_or(u32::MAX)
            .saturating_add(external);
        summaries.insert(
            id,
            RetractedGroundsSummary {
                grounds,
                forgotten,
                erased,
            },
        );
    }
    summaries
}

fn dedup_memory_ids(ids: impl IntoIterator<Item = MemoryId>) -> Vec<MemoryId> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in ids {
        if seen.insert(id) {
            out.push(id);
        }
    }
    out
}

async fn load_external_ground_counts_on_connection(
    connection: &mut PgConnection,
    memory_ids: &[Uuid],
    owner_ids: &[Uuid],
) -> Result<HashMap<(MemoryId, EdgeKind), u32>, StorageError> {
    if memory_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let edges = external_edges_on_connection(connection, memory_ids, owner_ids).await?;
    let mut counts: HashMap<(MemoryId, EdgeKind), u32> = HashMap::new();
    for (source, _, kind) in edges {
        if matches!(kind, EdgeKind::Origin | EdgeKind::Reference) {
            let entry = counts.entry((source, kind)).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }
    Ok(counts)
}

/// The typed payloads of `rows`. A row whose schema this composition does not
/// know has none.
pub(super) async fn load_typed_payloads_on_connection(
    connection: &mut PgConnection,
    pg_sidecars: &PgSidecarRegistryFrozen,
    schemas: &[MemorySchemaSpec],
    rows: impl Iterator<Item = StampedRow<'_>>,
) -> Result<HashMap<MemoryId, SidecarPayload>, StorageError> {
    let mut ids_by_key: HashMap<PgSidecarKey, Vec<MemoryId>> = HashMap::new();
    for row in rows {
        let schema_id = SchemaId::new(row.schema_id.to_owned());
        let Ok(spec) = resolve_memory_schema(schemas, row.kind, &schema_id) else {
            continue;
        };
        let Some(table) = spec.sidecar_table.as_deref() else {
            continue;
        };
        let payload_kind = memory_payload_kind(spec.kind)?;
        let key = PgSidecarKey::new(payload_kind, spec.schema_id.clone(), spec.schema_version);
        if pg_sidecars.table_for_schema(payload_kind, &spec.schema_id, spec.schema_version)
            == Some(table)
            && row.sidecar_tables.iter().any(|stamped| stamped == table)
        {
            ids_by_key
                .entry(key)
                .or_default()
                .push(MemoryId::new(row.t));
        }
    }
    let mut result = HashMap::new();
    for (key, ids) in ids_by_key {
        let loaded = pg_sidecars
            .load_memory_payloads_batch(PgSidecarReadCtx::from(&mut *connection), &key, &ids)
            .await?;
        result.extend(loaded);
    }
    Ok(result)
}

async fn hydrate_entries_on_connection(
    connection: &mut PgConnection,
    sidecars: &PgSidecarRegistryFrozen,
    schemas: &[MemorySchemaSpec],
    projections: &[MemorySearchProjection],
    verified: Vec<(CandidateRow, RetractedGroundsSummary)>,
    mut payloads: HashMap<MemoryId, SidecarPayload>,
) -> Result<Vec<RetractedGroundsEntry>, StorageError> {
    if verified.is_empty() {
        return Ok(Vec::new());
    }
    let unloaded = verified
        .iter()
        .map(|(row, _)| row)
        .filter(|row| !payloads.contains_key(&MemoryId::new(row.t)))
        .map(CandidateRow::stamped);
    let loaded = load_typed_payloads_on_connection(connection, sidecars, schemas, unloaded).await?;
    payloads.extend(loaded);

    let keys = verified
        .iter()
        .map(|(row, _)| (row.t, row.schema_id.as_str()));
    let mut snippets =
        load_snippets_on_connection(connection, projections, Searched::Memories, keys).await?;

    let mut entries = Vec::with_capacity(verified.len());
    for (row, summary) in verified {
        let id = MemoryId::new(row.t);
        let Some(kind) = DerivedMemoryKind::of_memory_kind(row.kind.into()) else {
            continue;
        };
        let display = payloads.get(&id).map(SidecarPayload::display);
        let title = display.as_ref().and_then(|d| d.title.clone());
        let snippet = snippets
            .remove(&row.t)
            .filter(|text| !text.is_empty())
            .or_else(|| {
                display.and_then(|d| {
                    d.body.map(|body| {
                        let max_chars =
                            usize::try_from(crate::projection::SNIPPET_BYTES).unwrap_or(usize::MAX);
                        body.chars().take(max_chars).collect()
                    })
                })
            })
            .unwrap_or_default();
        entries.push(RetractedGroundsEntry {
            memory_id: id,
            series: SeriesHandle::new(row.handle),
            owner: OwnerId::new(row.owner_id),
            kind,
            schema_id: SchemaId::new(row.schema_id),
            title,
            snippet,
            created_at: row.created_at,
            summary,
        });
    }
    Ok(entries)
}
