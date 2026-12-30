//! What a forget hid, for the caller who may bring it back
//! (`proxiima://memories/forgotten`).

use proxiima_core::read_models::{
    ForgottenEntry, ForgottenPage, ForgottenPosition, MemorySchemaSpec, PageLimit,
};
use proxiima_core::storage_ports::WriteAuthority;
use proxiima_core::{
    EntityKind, FactPayload, GoalChangeV1, MemoryId, MemoryKind, OwnerId, SidecarPayload,
    StorageError,
};
use sqlx::PgConnection;
use uuid::Uuid;

use super::retracted_grounds::{StampedRow, load_typed_payloads_on_connection};
use crate::error::map_err;
use crate::lifecycle_scope::PgLifecycleScope;
use crate::pg_enums::PgSketchKind;
use crate::sidecars::PgSidecarRegistryFrozen;
use crate::verbs::forget::kinds_within;

/// Each space is read in the order of its index, so a page costs what it shows
/// however much is forgotten. The kind is no key of the index: row security
/// compares it after the read. What a restore refuses is left out: a retired
/// schema, and a change Fact while its Goal is forgotten
/// ([`crate::verbs::goal_forget::admit_change_fact_restore`]).
const FORGOTTEN_SQL: &str = "
SELECT entry.*
  FROM (
    (SELECT m.t AS id, m.owner_id, m.kind::text::proxiima_core.sketch_kind AS kind,
            m.schema_id, m.sidecar_tables, NULL::text AS goal_title, m.forgotten_at
       FROM (SELECT owner_id, array_agg(kind) AS kinds
               FROM unnest($1::uuid[], $2::text[]) AS one(owner_id, kind)
              GROUP BY owner_id) mine
      CROSS JOIN LATERAL (
        SELECT v.t, v.owner_id, v.kind, v.schema_id, v.sidecar_tables, v.forgotten_at
          FROM proxiima_core.memory_including_forgotten v
         WHERE v.owner_id = mine.owner_id
           AND v.kind::text = ANY(mine.kinds)
           AND v.forgotten_at IS NOT NULL
           AND v.schema_id <> ALL($8::text[])
           AND ($4::timestamptz IS NULL OR (v.forgotten_at, v.t) < ($4, $5::uuid))
           AND (v.schema_id <> $7 OR NOT EXISTS (
             SELECT 1 FROM proxiima_core.goal_change_v1 change
               JOIN proxiima_core.goal_head h ON h.handle = change.series
              WHERE change.t = v.t AND h.forgotten_at IS NOT NULL))
         ORDER BY v.forgotten_at DESC, v.t DESC
         LIMIT $6) m)
    UNION ALL
    (SELECT h.handle, h.owner_id, 'goal'::proxiima_core.sketch_kind,
            g.schema_id, '{}'::text[], g.title, h.forgotten_at
       FROM unnest($3::uuid[]) AS mine(owner_id)
      CROSS JOIN LATERAL (
        SELECT v.handle, v.owner_id, v.t, v.forgotten_at
          FROM proxiima_core.goal_head v
         WHERE v.owner_id = mine.owner_id
           AND v.forgotten_at IS NOT NULL
           AND ($4::timestamptz IS NULL OR (v.forgotten_at, v.handle) < ($4, $5::uuid))
         ORDER BY v.forgotten_at DESC, v.handle DESC
         LIMIT $6) h
       JOIN proxiima_core.goal g ON g.t = h.t)
  ) entry
 ORDER BY entry.forgotten_at DESC, entry.id DESC
 LIMIT $6";

#[derive(sqlx::FromRow)]
struct ForgottenRow {
    id: Uuid,
    owner_id: Uuid,
    kind: PgSketchKind,
    schema_id: String,
    sidecar_tables: Vec<String>,
    goal_title: Option<String>,
    forgotten_at: time::OffsetDateTime,
}

pub(crate) async fn forgotten_on_connection(
    connection: &mut PgConnection,
    _lifecycle: &PgLifecycleScope,
    sidecars: &PgSidecarRegistryFrozen,
    restorable: &[(OwnerId, WriteAuthority)],
    (limit, after): (PageLimit, Option<ForgottenPosition>),
    schemas: &[MemorySchemaSpec],
) -> Result<ForgottenPage, StorageError> {
    let (mut owners, mut kinds, mut goal_owners) = (Vec::new(), Vec::new(), Vec::new());
    for (owner, authority) in restorable {
        if *authority == WriteAuthority::GoalForget {
            goal_owners.push(owner.into_inner());
        }
        for kind in kinds_within(authority.memory_limit()) {
            owners.push(owner.into_inner());
            kinds.push(kind.label());
        }
    }
    let limit = usize::try_from(limit.get()).unwrap_or(usize::MAX);
    let mut rows: Vec<ForgottenRow> = sqlx::query_as(FORGOTTEN_SQL)
        .bind(owners)
        .bind(kinds)
        .bind(goal_owners)
        .bind(after.map(|after| after.forgotten_at))
        .bind(after.map(|after| after.id))
        .bind(i64::try_from(limit + 1).unwrap_or(i64::MAX))
        .bind(GoalChangeV1::SCHEMA_ID)
        .bind(sidecars.retired_schema_ids())
        .fetch_all(&mut *connection)
        .await
        .map_err(map_err)?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let memories = rows.iter().filter_map(|row| {
        Some(StampedRow {
            t: row.id,
            kind: MemoryKind::of(row.kind.into())?.into(),
            schema_id: &row.schema_id,
            sidecar_tables: &row.sidecar_tables,
        })
    });
    let payloads =
        load_typed_payloads_on_connection(connection, sidecars, schemas, memories).await?;
    let entries: Vec<ForgottenEntry> = rows
        .into_iter()
        .map(|row| ForgottenEntry {
            id: row.id,
            owner: OwnerId::new(row.owner_id),
            kind: EntityKind::from(row.kind),
            title: row.goal_title.or_else(|| {
                let payload = payloads.get(&MemoryId::new(row.id));
                payload.and_then(|payload| SidecarPayload::display(payload).title)
            }),
            forgotten_at: row.forgotten_at,
        })
        .collect();
    let last = entries.last().filter(|_| more);
    Ok(ForgottenPage {
        next: last.map(|last| ForgottenPosition {
            forgotten_at: last.forgotten_at,
            id: last.id,
        }),
        entries,
    })
}
