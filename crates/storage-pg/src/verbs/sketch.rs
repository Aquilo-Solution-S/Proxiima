//! Persisted recall/think one-liners. Rebuildable plumbing (not Lean).

use proxiima_core::{EntityKind, MemoryId, OwnerId, SidecarPayload, StorageError};
use sqlx::PgConnection;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::error::map_err;
use crate::pg_enums::PgSketchKind;

pub const SKETCH_CHARS: usize = proxiima_core::ledger!(Proxiima.Query.sketchChars);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SketchRow {
    pub id: MemoryId,
    pub owner: OwnerId,
    /// `None` for a Goal.
    pub by: Option<Uuid>,
    pub kind: EntityKind,
    pub text: String,
    /// When a Fact was observed; `None` for every other kind.
    pub occurred_at: Option<time::OffsetDateTime>,
}

pub fn sketch_line(
    kind: PgSketchKind,
    rendered: Option<&str>,
    payloads: &[SidecarPayload],
) -> String {
    for payload in payloads {
        if let Some(line) = payload_sketch(payload) {
            return truncate_sketch(&line);
        }
    }
    if let Some(text) = rendered.map(str::trim).filter(|text| !text.is_empty()) {
        let first = text.lines().next().unwrap_or(text);
        return truncate_sketch(first);
    }
    truncate_sketch(kind.label())
}

pub fn payload_sketch(payload: &SidecarPayload) -> Option<String> {
    let display = payload.display();
    [display.sketch, display.title, display.body]
        .into_iter()
        .flatten()
        .find(|text| !text.trim().is_empty())
}

pub fn truncate_sketch(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "sketch".into();
    }
    if trimmed.chars().count() <= SKETCH_CHARS {
        return trimmed.to_string();
    }
    trimmed.chars().take(SKETCH_CHARS).collect()
}

pub async fn upsert_sketch(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    t: Uuid,
    kind: PgSketchKind,
    text: &str,
) -> Result<(), StorageError> {
    upsert_sketches(tx, owner_id, kind, &[(t, text)]).await
}

/// Write the sketches of `rows`, entries of one kind and owner.
pub(crate) async fn upsert_sketches(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    kind: PgSketchKind,
    rows: &[(Uuid, &str)],
) -> Result<(), StorageError> {
    let (ts, texts): (Vec<Uuid>, Vec<String>) = rows
        .iter()
        .map(|(t, text)| (*t, truncate_sketch(text)))
        .unzip();
    sqlx::query(
        "INSERT INTO proxiima_core.sketch (t, owner_id, kind, text)
         SELECT new.t, $2, $3::proxiima_core.sketch_kind, new.text
           FROM unnest($1::uuid[], $4::text[]) AS new(t, text)
         ON CONFLICT (t) DO UPDATE
           SET owner_id = EXCLUDED.owner_id,
               kind = EXCLUDED.kind,
               text = EXCLUDED.text",
    )
    .bind(&ts)
    .bind(owner_id)
    .bind(kind)
    .bind(&texts)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

/// `Proxiima.Query.readableSketch`. The sketch outlives forget so restore can recover its text.
/// `live_memory` excludes forgotten parents in the lifecycle scope too.
macro_rules! sketch_parent_readable {
    () => {
        "(EXISTS (SELECT 1 FROM proxiima_core.live_memory m \
           WHERE m.t = s.t) \
          OR EXISTS (SELECT 1 FROM proxiima_core.live_goal g WHERE g.t = s.t))"
    };
}

/// The persisted sketch text of each memory in `ids` that has one: the
/// memory's own text, the display body a read falls back to when the typed
/// payload offers no body. Callers
/// pass ids that are already admitted; this lookup authorizes nothing.
pub async fn load_sketch_texts_on_connection(
    connection: &mut PgConnection,
    ids: &[Uuid],
) -> Result<std::collections::HashMap<Uuid, String>, StorageError> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows: Vec<(Uuid, String)> = sqlx::query_as(concat!(
        "SELECT s.t, s.text FROM proxiima_core.sketch s WHERE s.t = ANY($1::uuid[]) AND ",
        sketch_parent_readable!(),
    ))
    .bind(ids)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    Ok(rows.into_iter().collect())
}

/// `t`, owner, writer, kind, text and time of observation.
type StoredSketch = (
    Uuid,
    Uuid,
    Option<Uuid>,
    PgSketchKind,
    String,
    Option<time::OffsetDateTime>,
);

pub async fn load_sketches_on_connection(
    connection: &mut PgConnection,
    read_owners: &[OwnerId],
    ids: &[MemoryId],
) -> Result<Vec<SketchRow>, StorageError> {
    if ids.is_empty() || read_owners.is_empty() {
        return Ok(Vec::new());
    }
    let ts: Vec<Uuid> = ids.iter().copied().map(MemoryId::into_inner).collect();
    let owners: Vec<Uuid> = read_owners
        .iter()
        .copied()
        .map(OwnerId::into_inner)
        .collect();
    // A left join: a Goal's sketch has no memory row.
    let rows: Vec<StoredSketch> = sqlx::query_as(concat!(
        "SELECT s.t, s.owner_id, parent.by, s.kind, s.text, parent.occurred_at \
           FROM proxiima_core.sketch s \
           LEFT JOIN proxiima_core.live_memory parent ON parent.t = s.t \
          WHERE s.t = ANY($1::uuid[]) AND s.owner_id = ANY($2::uuid[]) AND ",
        sketch_parent_readable!(),
    ))
    .bind(&ts)
    .bind(&owners)
    .fetch_all(&mut *connection)
    .await
    .map_err(map_err)?;
    Ok(rows
        .into_iter()
        .map(|(t, oid, by, kind, text, occurred_at)| SketchRow {
            id: MemoryId::new(t),
            owner: OwnerId::new(oid),
            by,
            kind: kind.into(),
            text,
            occurred_at,
        })
        .collect())
}
