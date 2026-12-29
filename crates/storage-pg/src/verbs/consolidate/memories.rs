use std::collections::HashMap;

use proxiima_core::read_models::{
    EARLIER_VERSIONS_MAX, MemorySchemaSpec, MemorySnapshot, resolve_memory_schema,
};
use proxiima_core::storage::{MemoryGraphIdentity, MemoryGraphPayloadRow};
use proxiima_core::verbs::query::FactCitationReadback;
use proxiima_core::{
    EntityKind, GoalId, MemoryId, OwnerId, SchemaId, SidecarPayload, StorageError,
};
use sqlx::PgConnection;

use crate::error::map_err;
use crate::pg_enums::{PgMemoryKind, memory_payload_kind};
use crate::sidecars::{PgSidecarKey, PgSidecarReadCtx, PgSidecarRegistryFrozen};

/// The live memories `$which` selects, each with the versions before it in the
/// same snapshot, at most `$1` of them. An earlier version lies with the owner
/// of the one that is read, and the reader's own row rules decide on both.
macro_rules! stored_memory {
    ($which:literal) => {
        concat!(
            "SELECT m.t, m.handle, m.kind AS kind, m.schema_id, m.owner_id, m.sidecar_tables,
                    proxiima_core.memory_created_at(m.t) AS created_at, m.occurred_at,
                    m.\"by\", m.via, m.guided_by,
                    ARRAY(SELECT e.t
                            FROM proxiima_core.live_memory e
                           WHERE e.owner_id = m.owner_id AND e.handle = m.handle AND e.t < m.t
                           ORDER BY e.t DESC
                           LIMIT $1) AS earlier
               FROM proxiima_core.live_memory m
              WHERE ",
            $which
        )
    };
}

/// # Errors
/// Returns storage errors from query execution or invalid stored data.
pub(crate) async fn load_memory_by_id_on_connection(
    connection: &mut PgConnection,
    pg_sidecars: &PgSidecarRegistryFrozen,
    memory_id: MemoryId,
    schemas: &[MemorySchemaSpec],
) -> Result<Option<MemorySnapshot>, StorageError> {
    let raw: Option<StoredMemoryRow> = sqlx::query_as(stored_memory!("m.t = $2"))
        .bind(i64::from(EARLIER_VERSIONS_MAX))
        .bind(memory_id.into_inner())
        .fetch_optional(&mut *connection)
        .await
        .map_err(map_err)?;
    let Some(row) = raw.map(StoredMemoryRow::into_hydration) else {
        return Ok(None);
    };
    let mut rows = [row];
    filter_guided_by_on_connection(connection, &mut rows).await?;
    let mut snapshots =
        snapshots_from_rows_on_connection(connection, pg_sidecars, &rows, schemas).await?;
    Ok(snapshots.pop())
}

/// # Errors
/// Returns storage errors from query execution or invalid stored data.
pub(crate) async fn load_memories_by_ids_on_connection(
    connection: &mut PgConnection,
    pg_sidecars: &PgSidecarRegistryFrozen,
    read_owners: &[proxiima_core::OwnerId],
    memory_ids: &[MemoryId],
    schemas: &[MemorySchemaSpec],
) -> Result<Vec<MemorySnapshot>, StorageError> {
    if read_owners.is_empty() || memory_ids.is_empty() {
        return Ok(Vec::new());
    }
    let owner_ids: Vec<uuid::Uuid> = read_owners
        .iter()
        .copied()
        .map(proxiima_core::OwnerId::into_inner)
        .collect();
    let ids: Vec<uuid::Uuid> = memory_ids.iter().map(|id| id.into_inner()).collect();
    let raw: Vec<StoredMemoryRow> = sqlx::query_as(stored_memory!(
        "m.owner_id = ANY($2::uuid[]) AND m.t = ANY($3::uuid[]) ORDER BY m.t"
    ))
    .bind(i64::from(EARLIER_VERSIONS_MAX))
    .bind(&owner_ids)
    .bind(&ids)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    let mut rows = raw
        .into_iter()
        .map(StoredMemoryRow::into_hydration)
        .collect::<Vec<_>>();
    filter_guided_by_on_connection(connection, &mut rows).await?;
    snapshots_from_rows_on_connection(connection, pg_sidecars, &rows, schemas).await
}

/// Resolve guidance through the same owner-scoped transaction as the memory
/// read. Goal RLS is the visibility authority: erased, foreign, or otherwise
/// unreadable targets simply do not enter the typed snapshot projection.
async fn filter_guided_by_on_connection(
    connection: &mut PgConnection,
    rows: &mut [MemoryHydrationRow],
) -> Result<(), StorageError> {
    let candidates: Vec<uuid::Uuid> = rows
        .iter()
        .flat_map(|row| row.guided_by.iter().copied())
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let visible: std::collections::HashSet<uuid::Uuid> = sqlx::query_scalar(
        "SELECT t
           FROM proxiima_core.goal
          WHERE t = ANY($1::uuid[])",
    )
    .bind(candidates)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?
    .into_iter()
    .collect();
    for row in rows {
        row.guided_by.retain(|id| visible.contains(id));
    }
    Ok(())
}

/// The newest readable version for each readable input (`Causa.selectsReadableMemory`).
/// A Goal grant can expose an earlier version than the owner's current head.
///
/// # Errors
/// Returns storage errors from query execution.
pub(crate) async fn load_series_heads_on_connection(
    connection: &mut PgConnection,
    read_owners: &[proxiima_core::OwnerId],
    memory_ids: &[MemoryId],
) -> Result<HashMap<MemoryId, MemoryId>, StorageError> {
    if read_owners.is_empty() || memory_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let owner_ids: Vec<uuid::Uuid> = read_owners
        .iter()
        .copied()
        .map(proxiima_core::OwnerId::into_inner)
        .collect();
    let ids: Vec<_> = memory_ids.iter().map(|id| id.into_inner()).collect();
    let heads: Vec<(uuid::Uuid, uuid::Uuid)> = sqlx::query_as(
        "WITH source AS MATERIALIZED (
             SELECT m.t AS requested, m.handle FROM proxiima_core.live_memory m
              WHERE m.t=ANY($1::uuid[]) AND m.owner_id=ANY($2::uuid[])
         ), candidates AS (
             SELECT s.requested, h.t FROM source s
               JOIN proxiima_core.memory_head h ON h.handle=s.handle
               JOIN proxiima_core.live_memory current_head ON current_head.t=h.t
             UNION ALL
             SELECT s.requested, v.memory_t FROM source s
               JOIN proxiima_core.goal_visible_memory_heads() v ON v.memory_handle=s.handle
         ) SELECT DISTINCT ON (requested) requested, t
             FROM candidates ORDER BY requested, t DESC",
    )
    .bind(&ids)
    .bind(&owner_ids)
    .fetch_all(connection)
    .await
    .map_err(map_err)?;
    Ok(heads
        .into_iter()
        .map(|(source, head)| (MemoryId::new(source), MemoryId::new(head)))
        .collect())
}

/// What a memory's row says of its payload and the object it cites.
#[derive(sqlx::FromRow)]
struct StoredIdentity {
    t: uuid::Uuid,
    owner_id: uuid::Uuid,
    kind: PgMemoryKind,
    schema_id: String,
    sidecar_tables: Vec<String>,
    blob_id: Option<uuid::Uuid>,
    blob_schema_id: Option<String>,
}

impl StoredIdentity {
    fn citation(&self) -> Option<FactCitationReadback> {
        Some(FactCitationReadback {
            cited_object_id: self.blob_id?,
            cited_object_schema_id: SchemaId::new(self.blob_schema_id.clone()?),
        })
    }
}

/// A memory and the owner it was found with.
type Held = (uuid::Uuid, uuid::Uuid);

fn held(identity: &MemoryGraphIdentity) -> Held {
    (identity.memory_id.into_inner(), identity.owner.into_inner())
}

/// The rows of the memories that are still with the owner they were found with.
async fn load_stored_identities(
    connection: &mut PgConnection,
    identities: &[MemoryGraphIdentity],
) -> Result<HashMap<Held, StoredIdentity>, StorageError> {
    let (ids, owners): (Vec<uuid::Uuid>, Vec<uuid::Uuid>) = identities.iter().map(held).unzip();
    let rows: Vec<StoredIdentity> = sqlx::query_as(
        "SELECT m.t, m.owner_id, m.kind, m.schema_id, m.sidecar_tables,
                b.blob_id, b.schema_id AS blob_schema_id
           FROM unnest($1::uuid[], $2::uuid[]) named(t, owner_id)
           JOIN proxiima_core.live_memory m ON m.t = named.t AND m.owner_id = named.owner_id
           LEFT JOIN proxiima_core.blob b ON b.blob_id = m.blob_id AND m.kind = 'fact'",
    )
    .bind(&ids)
    .bind(&owners)
    .fetch_all(connection)
    .await
    .map_err(map_err)?;
    Ok(rows
        .into_iter()
        .map(|row| ((row.t, row.owner_id), row))
        .collect())
}

/// # Errors
/// Returns storage errors from query execution or invalid stored data.
pub(crate) async fn load_memory_graph_payloads_on_connection(
    connection: &mut PgConnection,
    pg_sidecars: &PgSidecarRegistryFrozen,
    identities: &[MemoryGraphIdentity],
    schemas: &[MemorySchemaSpec],
    include_body: bool,
) -> Result<Vec<MemoryGraphPayloadRow>, StorageError> {
    if identities.is_empty() {
        return Ok(Vec::new());
    }
    let stored = load_stored_identities(connection, identities).await?;
    // Admission was an earlier read: a memory forgotten or handed to another
    // owner since has no row.
    let identities: Vec<_> = identities
        .iter()
        .filter_map(|identity| Some((identity, stored.get(&held(identity))?)))
        .collect();
    let mut ids_by_key = HashMap::new();
    for (identity, stored) in &identities {
        let kind = EntityKind::from(stored.kind);
        if kind != identity.kind || stored.schema_id != identity.schema_id.as_str() {
            return Err(StorageError::ConstraintViolation(format!(
                "admitted memory {:?} changed identity during graph hydration",
                identity.memory_id
            )));
        }
        validate_and_queue_payload(
            &mut ids_by_key,
            pg_sidecars,
            resolve_memory_schema(schemas, kind, &identity.schema_id)?,
            &stored.sidecar_tables,
            identity.memory_id,
        )?;
    }
    let payloads =
        load_memory_sidecar_payloads_batch_on_connection(connection, pg_sidecars, ids_by_key)
            .await?;
    for (identity, _) in &identities {
        let spec = resolve_memory_schema(schemas, identity.kind, &identity.schema_id)?;
        if spec.sidecar_table.as_deref().is_some_and(|table| {
            !payloads.contains_key(&identity.memory_id)
                && !pg_sidecars.is_owner_pinned_memory_sidecar_table(table)
        }) {
            return Err(StorageError::ConstraintViolation(format!(
                "required sidecar payload missing for memory {:?}",
                identity.memory_id
            )));
        }
    }
    // Title, body and tags follow the schema's display rule, the same one
    // by-id reads use, so a search hit and a read of the same memory agree.
    let sketches = if include_body {
        let needs_fallback = identities
            .iter()
            .map(|(identity, _)| {
                let spec = resolve_memory_schema(schemas, identity.kind, &identity.schema_id)?;
                Ok(spec
                    .display_body(payloads.get(&identity.memory_id), None)
                    .is_none()
                    .then(|| identity.memory_id.into_inner()))
            })
            .collect::<Result<Vec<_>, StorageError>>()?;
        let needs_fallback: Vec<uuid::Uuid> = needs_fallback.into_iter().flatten().collect();
        crate::verbs::sketch::load_sketch_texts_on_connection(connection, &needs_fallback).await?
    } else {
        HashMap::new()
    };
    identities
        .iter()
        .map(|(identity, stored)| {
            let spec = resolve_memory_schema(schemas, identity.kind, &identity.schema_id)?;
            let payload = payloads.get(&identity.memory_id);
            let sketch = sketches.get(&identity.memory_id.into_inner());
            let display = payload.map(SidecarPayload::display);
            Ok(MemoryGraphPayloadRow {
                memory_id: identity.memory_id,
                tags: payload.map(|payload| spec.display_tags(Some(payload))),
                title: display.as_ref().and_then(|display| display.title.clone()),
                body: include_body
                    .then(|| spec.display_body(payload, sketch.map(String::as_str)))
                    .flatten(),
                turn: display.as_ref().and_then(|display| display.turn.clone()),
                next_turn: None,
                person_reply: None,
                replies_to: None,
                turns_around: Vec::new(),
                citation: stored.citation(),
            })
        })
        .collect()
}

/// One `memory` row as the by-id loaders select it.
#[derive(sqlx::FromRow)]
struct StoredMemoryRow {
    t: uuid::Uuid,
    handle: uuid::Uuid,
    kind: PgMemoryKind,
    schema_id: String,
    owner_id: uuid::Uuid,
    by: uuid::Uuid,
    via: Option<uuid::Uuid>,
    guided_by: Vec<uuid::Uuid>,
    earlier: Vec<uuid::Uuid>,
    sidecar_tables: Vec<String>,
    created_at: time::OffsetDateTime,
    occurred_at: Option<time::OffsetDateTime>,
}

impl StoredMemoryRow {
    fn into_hydration(self) -> MemoryHydrationRow {
        MemoryHydrationRow {
            memory_id: self.t,
            series: proxiima_core::SeriesHandle::new(self.handle),
            kind: self.kind.into(),
            schema_id: self.schema_id,
            owner: OwnerId::new(self.owner_id),
            writer: proxiima_core::WriterAttribution {
                by: self.by,
                via: self.via,
            },
            guided_by: self.guided_by,
            earlier: self.earlier,
            sidecar_tables: self.sidecar_tables,
            created_at: self.created_at,
            occurred_at: self.occurred_at,
        }
    }
}

#[derive(Debug)]
struct MemoryHydrationRow {
    memory_id: uuid::Uuid,
    series: proxiima_core::SeriesHandle,
    kind: EntityKind,
    schema_id: String,
    owner: OwnerId,
    writer: proxiima_core::WriterAttribution,
    sidecar_tables: Vec<String>,
    created_at: time::OffsetDateTime,
    occurred_at: Option<time::OffsetDateTime>,
    guided_by: Vec<uuid::Uuid>,
    earlier: Vec<uuid::Uuid>,
}

async fn snapshots_from_rows_on_connection(
    connection: &mut PgConnection,
    pg_sidecars: &PgSidecarRegistryFrozen,
    rows: &[MemoryHydrationRow],
    schemas: &[MemorySchemaSpec],
) -> Result<Vec<MemorySnapshot>, StorageError> {
    let ids_by_key = snapshot_payload_keys(pg_sidecars, rows, schemas)?;
    let mut payloads =
        load_memory_sidecar_payloads_batch_on_connection(connection, pg_sidecars, ids_by_key)
            .await?;
    let needs_fallback = rows
        .iter()
        .map(|row| {
            let spec =
                resolve_memory_schema(schemas, row.kind, &SchemaId::new(row.schema_id.clone()))?;
            let id = MemoryId::new(row.memory_id);
            Ok(spec
                .display_body(payloads.get(&id), None)
                .is_none()
                .then_some(row.memory_id))
        })
        .collect::<Result<Vec<_>, StorageError>>()?;
    let needs_fallback: Vec<uuid::Uuid> = needs_fallback.into_iter().flatten().collect();
    let sketches =
        crate::verbs::sketch::load_sketch_texts_on_connection(connection, &needs_fallback).await?;
    let mut snapshots = Vec::with_capacity(rows.len());
    for row in rows {
        let id = MemoryId::new(row.memory_id);
        let spec = resolve_memory_schema(schemas, row.kind, &SchemaId::new(row.schema_id.clone()))?;
        let payload = payloads.remove(&id);
        if spec.sidecar_table.as_deref().is_some_and(|table| {
            payload.is_none() && !pg_sidecars.is_owner_pinned_memory_sidecar_table(table)
        }) {
            return Err(StorageError::ConstraintViolation(format!(
                "required sidecar payload missing for memory {id:?}"
            )));
        }
        snapshots.push(MemorySnapshot {
            memory_id: id,
            series: row.series,
            earlier: row.earlier.iter().copied().map(MemoryId::new).collect(),
            kind: row.kind,
            schema_id: spec.schema_id.clone(),
            schema_version: spec.schema_version,
            owner: row.owner,
            writer: row.writer,
            guided_by: row.guided_by.iter().copied().map(GoalId::new).collect(),
            created_at: row.created_at,
            occurred_at: row.occurred_at,
            text: spec.display_body(
                payload.as_ref(),
                sketches.get(&row.memory_id).map(String::as_str),
            ),
            tags: spec.display_tags(payload.as_ref()),
            payload,
        });
    }
    Ok(snapshots)
}

fn snapshot_payload_keys(
    pg_sidecars: &PgSidecarRegistryFrozen,
    rows: &[MemoryHydrationRow],
    schemas: &[MemorySchemaSpec],
) -> Result<HashMap<PgSidecarKey, Vec<MemoryId>>, StorageError> {
    let mut ids_by_key = HashMap::<PgSidecarKey, Vec<MemoryId>>::new();
    for row in rows {
        let spec = resolve_memory_schema(schemas, row.kind, &SchemaId::new(row.schema_id.clone()))?;
        validate_and_queue_payload(
            &mut ids_by_key,
            pg_sidecars,
            spec,
            &row.sidecar_tables,
            MemoryId::new(row.memory_id),
        )?;
    }
    Ok(ids_by_key)
}

fn validate_and_queue_payload(
    ids_by_key: &mut HashMap<PgSidecarKey, Vec<MemoryId>>,
    pg_sidecars: &PgSidecarRegistryFrozen,
    spec: &MemorySchemaSpec,
    stamped_tables: &[String],
    memory_id: MemoryId,
) -> Result<(), StorageError> {
    let Some(table) = spec.sidecar_table.as_deref() else {
        return Ok(());
    };
    let payload_kind = memory_payload_kind(spec.kind)?;
    let key = PgSidecarKey::new(payload_kind, spec.schema_id.clone(), spec.schema_version);
    if pg_sidecars.table_for_schema(payload_kind, &spec.schema_id, spec.schema_version)
        != Some(table)
        || !stamped_tables.iter().any(|stamped| stamped == table)
    {
        return Err(StorageError::ConstraintViolation(format!(
            "memory {memory_id:?} has invalid sidecar stamp for {table}"
        )));
    }
    ids_by_key.entry(key).or_default().push(memory_id);
    Ok(())
}

async fn load_memory_sidecar_payloads_batch_on_connection(
    connection: &mut PgConnection,
    pg_sidecars: &PgSidecarRegistryFrozen,
    ids_by_key: HashMap<PgSidecarKey, Vec<MemoryId>>,
) -> Result<HashMap<MemoryId, SidecarPayload>, StorageError> {
    let mut result = HashMap::new();
    for (key, ids) in ids_by_key {
        let rows = pg_sidecars
            .load_memory_payloads_batch(PgSidecarReadCtx::from(&mut *connection), &key, &ids)
            .await?;
        result.extend(rows);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::{MemoryHydrationRow, snapshot_payload_keys};
    use crate::sidecars::core_pg_sidecars;
    use proxiima_core::read_models::MemorySchemaSpec;
    use proxiima_core::{
        AgentNoteV1, EntityKind, FactPayload, OwnerId, SchemaVersion, UploadV1, UserId,
    };

    fn fact_spec<P: FactPayload>() -> MemorySchemaSpec {
        MemorySchemaSpec::new(
            EntityKind::Fact,
            P::schema_id(),
            SchemaVersion::new(P::SCHEMA_VERSION),
            P::sidecar_table().map(str::to_owned),
        )
    }

    #[test]
    fn one_invalid_visible_row_fails_the_whole_snapshot_batch() {
        let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        let rows = [
            MemoryHydrationRow {
                writer: crate::test_fixtures::writer(),
                memory_id: uuid::Uuid::now_v7(),
                series: proxiima_core::SeriesHandle::new(uuid::Uuid::now_v7()),
                kind: EntityKind::Fact,
                schema_id: UploadV1::SCHEMA_ID.to_owned(),
                owner,
                sidecar_tables: Vec::new(),
                created_at: time::OffsetDateTime::UNIX_EPOCH,
                occurred_at: None,
                guided_by: Vec::new(),
                earlier: Vec::new(),
            },
            MemoryHydrationRow {
                writer: crate::test_fixtures::writer(),
                memory_id: uuid::Uuid::now_v7(),
                series: proxiima_core::SeriesHandle::new(uuid::Uuid::now_v7()),
                kind: EntityKind::Fact,
                schema_id: AgentNoteV1::SCHEMA_ID.to_owned(),
                owner,
                sidecar_tables: vec!["proxiima_core.write_act_v1".to_owned()],
                created_at: time::OffsetDateTime::UNIX_EPOCH,
                occurred_at: None,
                guided_by: Vec::new(),
                earlier: Vec::new(),
            },
        ];
        let schemas = [fact_spec::<UploadV1>(), fact_spec::<AgentNoteV1>()];

        let err = snapshot_payload_keys(&core_pg_sidecars(), &rows, &schemas)
            .expect_err("a bad visible row must not become a partial batch");
        assert!(err.to_string().contains("invalid sidecar stamp"));
    }
}
