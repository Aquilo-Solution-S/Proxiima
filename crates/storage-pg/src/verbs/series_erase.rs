//! Series erase: the storage half of `UnitOfWork::erase_own_series` and
//! `UnitOfWork::erase_conversation_turns` (docs/data-and-erasure.md).
//!
//! It runs on the transaction `PgStorage::begin_series_erase` opened: the
//! owner's exclusive fence is already held, and it was the transaction's
//! first lock.

use std::collections::{BTreeMap, BTreeSet};

use proxiima_core::owner_inverse::OwnerSurfaces;
use proxiima_core::spiice::KeyShape;
use proxiima_core::verbs::own_erase::{
    SeriesEraseOutcome, SeriesEraseRefusal, SeriesEraseRefusalKind, SeriesEraseReport,
    SeriesEraseRequest, SeriesEraseSelection, SeriesSelection,
};
use proxiima_core::{MemoryId, OwnerId, SqlText, StorageError};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::forget::{
    ColdPurgePlan, cited_blobs_locked_for_erase, erase_memory_series, lock_admissions_for_erase,
};
use crate::error::map_err;
use crate::sidecars::{PgSidecarRegistryFrozen, int_to_u64};
use proxiima_core::PgIdent;

/// One foreign key into `proxiima_core.memory (t)` that makes a row depend on
/// a memory OTHER than its own.
///
/// A row keyed on the memory it references is that memory's own dependent
/// and goes with it; only a column that differs from the row's key can
/// point from one series into another.
#[derive(Debug, Clone)]
struct ReferencePair {
    table: String,
    column: String,
    /// The table's own memory key, from its declared `KeyShape::MemoryT`.
    /// `None`: the row belongs to no series the erase could join.
    key: Option<&'static str>,
}

/// Every `NO ACTION` / `RESTRICT` single-column foreign key into
/// `proxiima_core.memory (t)`, from the catalog rather than a list: a spiice
/// adding a referencing column is covered the day its migration runs.
/// `CASCADE` and `SET NULL` keys are the database's to resolve.
const REFERENCE_KEYS_SQL: &str = "\
SELECT n.nspname || '.' || cl.relname AS tbl, a.attname::text AS col
  FROM pg_catalog.pg_constraint c
  JOIN pg_catalog.pg_class cl ON cl.oid = c.conrelid
  JOIN pg_catalog.pg_namespace n ON n.oid = cl.relnamespace
  JOIN pg_catalog.pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = c.conkey[1]
 WHERE c.contype = 'f'
   AND c.confrelid = 'proxiima_core.memory'::regclass
   AND cardinality(c.conkey) = 1
   AND c.confdeltype IN ('a', 'r')
 ORDER BY 1, 2";

async fn reference_pairs(
    tx: &mut Transaction<'_, Postgres>,
    surfaces: &OwnerSurfaces,
    sidecars: &PgSidecarRegistryFrozen,
) -> Result<Vec<ReferencePair>, StorageError> {
    let keys: Vec<(String, String)> = sqlx::query_as(REFERENCE_KEYS_SQL)
        .fetch_all(tx.as_mut())
        .await
        .map_err(map_err)?;
    Ok(keys
        .into_iter()
        .filter_map(|(table, column)| {
            let key = surfaces
                .surfaces()
                .iter()
                .chain(
                    sidecars
                        .retired_fact_sidecars()
                        .iter()
                        .flat_map(crate::sidecars::PgRetiredFactSidecar::surfaces),
                )
                .find_map(|surface| match (surface.table == table, surface.key) {
                    (true, KeyShape::MemoryT { column }) => Some(column),
                    _ => None,
                });
            (key != Some(column.as_str())).then_some(ReferencePair { table, column, key })
        })
        .collect())
}

/// One version the footprint holds.
#[derive(Debug, Clone)]
struct Version {
    handle: Uuid,
    owner_id: Uuid,
    /// The series' schema, `memory.schema_id`. A forgotten version keeps
    /// its row, so every version has one; `None` passes no schema check.
    schema_id: Option<String>,
}

/// Every version of every series named by `ts`, any owner, with its schema.
const VERSIONS_OF_SQL: &str = "\
WITH handles AS (
    SELECT DISTINCT handle FROM proxiima_core.memory_including_forgotten WHERE t = ANY($1::uuid[])
)
SELECT m.t, m.handle, m.owner_id, m.schema_id
  FROM proxiima_core.memory_including_forgotten m JOIN handles h ON h.handle = m.handle";

/// The footprint: a closed set of whole series.
#[derive(Debug, Default)]
struct Footprint {
    versions: BTreeMap<Uuid, Version>,
    /// Series first reached through a referencing row, and the key that
    /// reached them, so a refusal names something an operator can look at.
    joined_via: BTreeMap<Uuid, String>,
    /// Rows of tables with no memory key that reference the footprint.
    unerasable: Vec<String>,
    /// `(referrer, referenced)`: the `t` whose sidecar row holds a foreign
    /// key to the `t` of another version of the footprint.
    references: Vec<(Uuid, Uuid)>,
}

impl Footprint {
    fn handles(&self) -> BTreeSet<Uuid> {
        self.versions
            .values()
            .map(|version| version.handle)
            .collect()
    }

    fn ts(&self) -> Vec<Uuid> {
        self.versions.keys().copied().collect()
    }

    /// Every key is the handle of a version inserted with it.
    fn referencing_series(&self) -> usize {
        self.joined_via.len()
    }

    /// The versions of each series, by series handle.
    fn series(&self) -> BTreeMap<Uuid, Vec<Uuid>> {
        let mut series: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
        for (t, version) in &self.versions {
            series.entry(version.handle).or_default().push(*t);
        }
        series
    }
}

/// Close `seeds` over series membership and foreign-key references.
///
/// A joint fixpoint: a referencing row's series is expanded whole, and its
/// other versions may be referenced in turn. Terminates because the version
/// set only grows and is bounded by the table.
async fn close_footprint(
    tx: &mut Transaction<'_, Postgres>,
    pairs: &[ReferencePair],
    seeds: &[Uuid],
) -> Result<Footprint, StorageError> {
    let mut footprint = Footprint::default();
    let mut frontier: Vec<(Uuid, Option<String>)> = seeds.iter().map(|t| (*t, None)).collect();
    while !frontier.is_empty() {
        let ts: Vec<Uuid> = frontier.iter().map(|(t, _)| *t).collect();
        let via: BTreeMap<Uuid, String> = frontier
            .into_iter()
            .filter_map(|(t, via)| via.map(|via| (t, via)))
            .collect();
        let rows: Vec<(Uuid, Uuid, Uuid, Option<String>)> = sqlx::query_as(VERSIONS_OF_SQL)
            .bind(&ts)
            .fetch_all(tx.as_mut())
            .await
            .map_err(map_err)?;
        let mut added: Vec<Uuid> = Vec::new();
        for (t, handle, owner_id, schema_id) in rows {
            if footprint.versions.contains_key(&t) {
                continue;
            }
            if let Some(via) = via.get(&t) {
                footprint
                    .joined_via
                    .entry(handle)
                    .or_insert_with(|| via.clone());
            }
            footprint.versions.insert(
                t,
                Version {
                    handle,
                    owner_id,
                    schema_id,
                },
            );
            added.push(t);
        }
        frontier = Vec::new();
        if added.is_empty() {
            break;
        }
        for pair in pairs {
            let table = PgIdent::table(&pair.table)?;
            let column = PgIdent::column(&pair.column)?;
            let via = format!("{}.{}", pair.table, pair.column);
            // A keyed table answers with the referencing row's own memory,
            // which joins the footprint, and the version it references; an
            // unkeyed one has no memory to join, so it answers with the
            // referenced `t` twice and only a refusal reports it.
            let key = PgIdent::column(pair.key.unwrap_or(&pair.column))?;
            let limit = if pair.key.is_some() { "" } else { " LIMIT 20" };
            let mut sql = SqlText::new("SELECT ");
            sql.push_ident(&key)
                .push(", ")
                .push_ident(&column)
                .push(" FROM ")
                .push_ident(&table)
                .push(" WHERE ")
                .push_ident(&column)
                .push(" = ANY($1::uuid[])")
                .push(limit);
            let found: Vec<(Uuid, Uuid)> = sqlx::query_as(sql)
                .bind(&added)
                .fetch_all(tx.as_mut())
                .await
                .map_err(map_err)?;
            if pair.key.is_some() {
                frontier.extend(
                    found
                        .iter()
                        .map(|(referrer, _)| *referrer)
                        .filter(|t| !footprint.versions.contains_key(t))
                        .map(|t| (t, Some(via.clone()))),
                );
                footprint.references.extend(found);
            } else {
                footprint
                    .unerasable
                    .extend(found.into_iter().map(|(_, t)| format!("{via} t={t}")));
            }
        }
        frontier.sort_unstable();
        frontier.dedup_by_key(|(t, _)| *t);
    }
    Ok(footprint)
}

/// The first reason the footprint is out of scope, cap excluded.
// `Proxiima.ErasureExport.seriesScope`.
fn scope_refusal(
    footprint: &Footprint,
    owner_id: Uuid,
    own_schemas: &[String],
) -> Option<SeriesEraseRefusal> {
    if !footprint.unerasable.is_empty() {
        return Some(SeriesEraseRefusal {
            kind: SeriesEraseRefusalKind::UnerasableReference,
            offending: footprint.unerasable.clone(),
        });
    }
    let name = |t: &Uuid, version: &Version| match footprint.joined_via.get(&version.handle) {
        Some(via) => format!("{via} t={t}"),
        None => format!("t={t}"),
    };
    let foreign_owner: Vec<String> = footprint
        .versions
        .iter()
        .filter(|(_, version)| version.owner_id != owner_id)
        .map(|(t, version)| name(t, version))
        .collect();
    if !foreign_owner.is_empty() {
        return Some(SeriesEraseRefusal {
            kind: SeriesEraseRefusalKind::CrossOwner,
            offending: foreign_owner,
        });
    }
    let foreign_schema: Vec<String> = footprint
        .versions
        .iter()
        .filter(|(_, version)| {
            version
                .schema_id
                .as_ref()
                .is_none_or(|schema| !own_schemas.contains(schema))
        })
        .map(|(t, version)| {
            format!(
                "{} schema={}",
                name(t, version),
                version.schema_id.as_deref().unwrap_or("unknown")
            )
        })
        .collect();
    if !foreign_schema.is_empty() {
        return Some(SeriesEraseRefusal {
            kind: SeriesEraseRefusalKind::ForeignSchema,
            offending: foreign_schema,
        });
    }
    None
}

/// Check both caps on a complete explicit selection.
fn over_cap(footprint: &Footprint, request: &SeriesEraseRequest<'_>) -> Option<Vec<String>> {
    let series = footprint.handles().len();
    let versions = footprint.versions.len();
    (series > request.max_series || versions > request.max_versions).then(|| {
        vec![
            format!("series={series} (max {})", request.max_series),
            format!("versions={versions} (max {})", request.max_versions),
        ]
    })
}

/// `newest`: the newest version's `t` of every series of schema `$2` with a
/// version under owner `$1`, live or forgotten, over EVERY version of the
/// series. The one reading of "newest version" both age selections share.
macro_rules! newest_versions_cte {
    () => {
        "\
WITH own AS (
    SELECT DISTINCT handle FROM proxiima_core.memory_including_forgotten
     WHERE owner_id = $1 AND schema_id = $2
), versions AS (
    SELECT m.handle, m.t, m.occurred_at FROM proxiima_core.memory_including_forgotten m JOIN own USING (handle)
), newest AS (
    SELECT DISTINCT ON (handle) handle, t, occurred_at FROM versions ORDER BY handle, t DESC
)
"
    };
}

mod selection;
pub(crate) mod sentences;

/// Series of `schema` under `owner_id` whose newest version, over every
/// version of the series, is older than `bound`, oldest first. The seed is
/// the newest version's `t`.
const ADMITTED_BEFORE_SQL: &str = concat!(
    newest_versions_cte!(),
    "SELECT t FROM newest
 WHERE t < $3
 ORDER BY t
 LIMIT $4"
);

/// A schema can contain Facts, Abstractions and Perspectives.
/// `Proxiima.ErasureExport.ageClock`. Break ties by exact version ID.
const OCCURRED_BEFORE_SQL: &str = concat!(
    newest_versions_cte!(),
    "SELECT t FROM newest
 WHERE COALESCE(occurred_at < $3, t < $4)
 ORDER BY COALESCE(occurred_at, proxiima_core.memory_created_at(t)), t
 LIMIT $5"
);

/// `Proxiima.ErasureExport.ageClock`. Turns are Facts, so always have an occurrence.
/// Start at the partial index. Check newer versions and keeps over the whole
/// handle, including forgotten versions, before counting a turn toward the page.
const CONVERSATION_TURNS_BEFORE_SQL: &str = "\
WITH own AS (
    SELECT handle, t, occurred_at FROM proxiima_core.memory_including_forgotten
     WHERE owner_id = $1 AND schema_id = 'core/utterance-v1' AND occurred_at < $2
       AND ($5::uuid[] IS NULL OR handle = ANY($5))
)
SELECT n.t FROM own n
 WHERE NOT EXISTS (
       SELECT 1 FROM proxiima_core.memory_including_forgotten newer
        WHERE newer.handle = n.handle AND newer.t > n.t)
   AND NOT EXISTS (
       SELECT 1 FROM proxiima_core.memory_including_forgotten v
         JOIN proxiima_core.utterance_v1 said ON said.t = v.t
         JOIN unnest($3::text[]) AS kept (conversation_id) USING (conversation_id)
        WHERE v.handle = n.handle)
 ORDER BY n.occurred_at, n.t
 LIMIT $4";

#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn conversation_turns_before_sql_for_tests() -> &'static str {
    CONVERSATION_TURNS_BEFORE_SQL
}

/// The oldest turns [`CONVERSATION_TURNS_BEFORE_SQL`] selects, at most `limit`
/// of them and of the series `within` alone where it names some.
async fn conversation_turns_before_seeds(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    cutoff: time::OffsetDateTime,
    kept_conversations: &[String],
    within: Option<&[Uuid]>,
    limit: i64,
) -> Result<Vec<Uuid>, StorageError> {
    sqlx::query_scalar(CONVERSATION_TURNS_BEFORE_SQL)
        .bind(owner_id)
        .bind(cutoff)
        .bind(kept_conversations)
        .bind(limit)
        .bind(within)
        // Planned anew at every call. The generic plan a prepared
        // statement moves to after five calls knows neither how long the
        // list is nor how much of the store the owner holds, and compares
        // every turn with every kept one.
        .persistent(false)
        .fetch_all(tx.as_mut())
        .await
        .map_err(map_err)
}

/// The smallest `UUIDv8` of the millisecond `cutoff` falls in. A `t` below
/// it was minted in an earlier millisecond; `uuid` compares bytewise and a
/// `UUIDv8` leads with its big-endian millisecond timestamp.
fn memory_uuid_floor(cutoff: time::OffsetDateTime) -> Uuid {
    let millis = cutoff.unix_timestamp_nanos().div_euclid(1_000_000);
    let millis = u64::try_from(millis.clamp(0, (1_i128 << 48) - 1)).unwrap_or(0);
    let mut bytes = [0_u8; 16];
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
    bytes[6] = 0x80;
    Uuid::from_bytes(bytes)
}

/// Rows referencing the footprint that the footprint does not own, asked
/// again after the lock. The lock stops new ones; this catches one that
/// committed between the closure and the lock.
async fn footprint_grew(
    tx: &mut Transaction<'_, Postgres>,
    pairs: &[ReferencePair],
    footprint: &Footprint,
) -> Result<bool, StorageError> {
    let ts = footprint.ts();
    let handles: Vec<Uuid> = footprint.handles().into_iter().collect();
    let now: Vec<Uuid> = sqlx::query_scalar(
        "SELECT t FROM proxiima_core.memory_including_forgotten WHERE handle = ANY($1::uuid[])
         ORDER BY 1",
    )
    .bind(&handles)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    if now != ts {
        return Ok(true);
    }
    for pair in pairs {
        let table = PgIdent::table(&pair.table)?;
        let column = PgIdent::column(&pair.column)?;
        let mut sql = SqlText::new("SELECT EXISTS (SELECT 1 FROM ");
        sql.push_ident(&table)
            .push(" WHERE ")
            .push_ident(&column)
            .push(" = ANY($1::uuid[])");
        if let Some(key) = pair.key {
            sql.push(" AND NOT ")
                .push_ident(&PgIdent::column(key)?)
                .push(" = ANY($1::uuid[])");
        }
        sql.push(")");
        let found: bool = sqlx::query_scalar(sql)
            .bind(&ts)
            .fetch_one(tx.as_mut())
            .await
            .map_err(map_err)?;
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Delete the referencing rows before the per-version erase.
///
/// Every one of them belongs to a version in the footprint, so each would
/// go with its own memory anyway — but `NO ACTION` keys are checked per
/// statement, and the erase deletes versions in `t` order, so a row pointing
/// at an earlier version would abort the delete of that version first.
async fn delete_referencing_rows(
    tx: &mut Transaction<'_, Postgres>,
    pairs: &[ReferencePair],
    ts: &[Uuid],
) -> Result<(), StorageError> {
    for pair in pairs.iter().filter(|pair| pair.key.is_some()) {
        let table = PgIdent::table(&pair.table)?;
        let column = PgIdent::column(&pair.column)?;
        let mut sql = SqlText::new("DELETE FROM ");
        sql.push_ident(&table)
            .push(" WHERE ")
            .push_ident(&column)
            .push(" = ANY($1::uuid[])");
        sqlx::query(sql)
            .bind(ts)
            .execute(tx.as_mut())
            .await
            .map_err(map_err)?;
    }
    Ok(())
}

// `Proxiima.ErasureExport.countedInboundFields`.
const DANGLING_PINS_SQL: &str = "\
SELECT count(*) FROM proxiima_core.memory_including_forgotten
 WHERE (origins && $1::uuid[] OR refs && $1::uuid[])
   AND NOT t = ANY($1::uuid[])";

fn over(offending: Vec<String>) -> SeriesEraseRefusal {
    SeriesEraseRefusal {
        kind: SeriesEraseRefusalKind::OverCap,
        offending,
    }
}

/// The page of `request`'s selection, and whether matching series were left
/// for a later call. `Err` is a refusal.
// `Proxiima.ErasureExport.seedVersions`.
async fn resolve_footprint(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    pairs: &[ReferencePair],
    owner_id: Uuid,
    request: &SeriesEraseRequest<'_>,
) -> Result<Result<(Footprint, bool), SeriesEraseRefusal>, StorageError> {
    // One past the cap, so a full list of seeds knows whether more wait.
    let limit = i64::try_from(request.max_series.saturating_add(1)).unwrap_or(i64::MAX);
    let selection = match request.selection {
        SeriesEraseSelection::Own(selection)
        | SeriesEraseSelection::ConversationTurns(selection, _) => selection,
        SeriesEraseSelection::RetiredSchema(schema) => {
            let seeds = sqlx::query_scalar(concat!(
                newest_versions_cte!(),
                "SELECT t FROM newest ORDER BY t LIMIT $3"
            ))
            .bind(owner_id)
            .bind(schema.as_str())
            .bind(limit)
            .fetch_all(tx.as_mut())
            .await
            .map_err(map_err)?;
            return page_footprint(tx, pairs, owner_id, request, seeds).await;
        }
    };
    if let SeriesSelection::Ids(ids) = selection {
        let seeds: Vec<Uuid> = ids.iter().map(|id| id.into_inner()).collect();
        let footprint = close_footprint(tx, pairs, &seeds).await?;
        let refusal = over_cap(&footprint, request)
            .map(over)
            .or_else(|| scope_refusal(&footprint, owner_id, request.own_schemas));
        return Ok(refusal.map_or(Ok((footprint, false)), Err));
    }
    let seeds = paged_selection_seeds(
        tx,
        sidecars,
        owner_id,
        selection,
        request.sidecar_table,
        limit,
    )
    .await?;
    page_footprint(tx, pairs, owner_id, request, seeds).await
}

async fn paged_selection_seeds(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    owner_id: Uuid,
    selection: &SeriesSelection,
    sidecar_table: Option<&str>,
    limit: i64,
) -> Result<Vec<Uuid>, StorageError> {
    match selection {
        SeriesSelection::Ids(_) => unreachable!("explicit ids are handled before paging"),
        SeriesSelection::AdmittedBefore { schema, cutoff } => {
            sqlx::query_scalar(ADMITTED_BEFORE_SQL)
                .bind(owner_id)
                .bind(schema.as_str())
                .bind(memory_uuid_floor(*cutoff))
                .bind(limit)
                .fetch_all(tx.as_mut())
                .await
                .map_err(map_err)
        }
        SeriesSelection::OccurredBefore { schema, cutoff } => {
            sqlx::query_scalar(OCCURRED_BEFORE_SQL)
                .bind(owner_id)
                .bind(schema.as_str())
                .bind(*cutoff)
                .bind(memory_uuid_floor(*cutoff))
                .bind(limit)
                .fetch_all(tx.as_mut())
                .await
                .map_err(map_err)
        }
        SeriesSelection::SidecarEquals { schema, predicates } => {
            selection::sidecar_equals_seeds(
                tx,
                sidecars,
                owner_id,
                schema,
                sidecar_table,
                predicates,
                None,
                limit,
            )
            .await
        }
        SeriesSelection::ConversationTurnsBefore {
            cutoff,
            kept_conversations,
        } => {
            conversation_turns_before_seeds(tx, owner_id, *cutoff, kept_conversations, None, limit)
                .await
        }
        SeriesSelection::ConversationTurnsUntil {
            conversation_id,
            erasure,
        } => {
            super::erased_conversations::conversation_turns_until_seeds(
                tx,
                owner_id,
                conversation_id.trim(),
                erasure.until.into_inner(),
                None,
                limit,
            )
            .await
        }
        SeriesSelection::DeclaredBefore {
            schema,
            column,
            cutoff,
        } => {
            selection::declared_before_seeds(
                tx,
                sidecars,
                owner_id,
                schema,
                sidecar_table,
                column,
                *cutoff,
                limit,
            )
            .await
        }
    }
}

/// `Proxiima.ErasureExport.pageUnits`. Rank by the longest chain of referrers,
/// using the oldest handle first among equally ranked series.
fn erase_order(closure: &Footprint) -> Vec<Vec<Uuid>> {
    let mut references: BTreeMap<Uuid, BTreeSet<Uuid>> = BTreeMap::new();
    // The distinct series that reference each series and are not placed yet.
    let mut pending: BTreeMap<Uuid, usize> =
        closure.handles().into_iter().map(|h| (h, 0)).collect();
    for (referrer, referenced) in &closure.references {
        let series = |t: &Uuid| closure.versions.get(t).map(|version| version.handle);
        if let (Some(from), Some(to)) = (series(referrer), series(referenced))
            && from != to
            && references.entry(from).or_default().insert(to)
        {
            *pending.entry(to).or_default() += 1;
        }
    }
    let mut order: Vec<Vec<Uuid>> = Vec::new();
    while !pending.is_empty() {
        let ready: Vec<Uuid> = pending
            .iter()
            .filter(|(_, referrers)| **referrers == 0)
            .map(|(handle, _)| *handle)
            .collect();
        let units: Vec<Vec<Uuid>> = if ready.is_empty() {
            vec![ring(&pending, &references)]
        } else {
            ready.into_iter().map(|handle| vec![handle]).collect()
        };
        for handle in units.iter().flatten() {
            pending.remove(handle);
        }
        for handle in units.iter().flatten() {
            for to in references.get(handle).into_iter().flatten() {
                if let Some(referrers) = pending.get_mut(to) {
                    *referrers -= 1;
                }
            }
        }
        order.extend(units);
    }
    order
}

/// One ring of `pending`: a source strongly-connected component, after the
/// series that hang below the rings are peeled. The next unit when none is
/// ready. Disjoint rings stay separate units, and a ring that references
/// another goes first. `pending` holds only rings and what hangs below them,
/// so a cycle exists and the unit is never empty.
fn ring(pending: &BTreeMap<Uuid, usize>, references: &BTreeMap<Uuid, BTreeSet<Uuid>>) -> Vec<Uuid> {
    let mut ring: BTreeSet<Uuid> = pending.keys().copied().collect();
    // Peel the series that reference nothing still in the ring: they hang
    // below it.
    loop {
        let below: Vec<Uuid> = ring
            .iter()
            .copied()
            .filter(|handle| {
                references
                    .get(handle)
                    .is_none_or(|to| to.is_disjoint(&ring))
            })
            .collect();
        if below.is_empty() {
            break;
        }
        for handle in below {
            ring.remove(&handle);
        }
    }
    source_component(&ring, references)
}

/// The source component of `set` whose oldest series is oldest among the
/// sources: nothing else in `set` references it, so it can be erased before
/// the rings it references.
fn source_component(
    set: &BTreeSet<Uuid>,
    references: &BTreeMap<Uuid, BTreeSet<Uuid>>,
) -> Vec<Uuid> {
    if set.is_empty() {
        return Vec::new();
    }
    let nodes: Vec<Uuid> = set.iter().copied().collect();
    let mut index_of: BTreeMap<Uuid, usize> = BTreeMap::new();
    for (index, node) in nodes.iter().copied().enumerate() {
        index_of.insert(node, index);
    }
    let mut state = Tarjan {
        nodes: &nodes,
        index_of: &index_of,
        references,
        set,
        index: 0,
        stack: Vec::new(),
        on_stack: vec![false; nodes.len()],
        indices: vec![None; nodes.len()],
        low: vec![0; nodes.len()],
        components: Vec::new(),
    };
    for start in 0..nodes.len() {
        if state.indices[start].is_none() {
            state.strong(start);
        }
    }
    let mut component_of = vec![0; nodes.len()];
    for (component, members) in state.components.iter().enumerate() {
        for member in members {
            component_of[*member] = component;
        }
    }
    let mut incoming = vec![false; state.components.len()];
    for (from, node) in nodes.iter().copied().enumerate() {
        for to in references.get(&node).into_iter().flatten() {
            let Some(&target) = index_of.get(to) else {
                continue;
            };
            if component_of[from] != component_of[target] {
                incoming[component_of[target]] = true;
            }
        }
    }
    let source = incoming
        .iter()
        .enumerate()
        .filter(|(_, incoming)| !**incoming)
        .map(|(component, _)| component)
        .min_by_key(|component| {
            state.components[*component]
                .iter()
                .map(|member| nodes[*member])
                .min()
        })
        .unwrap_or(0);
    let mut members: Vec<Uuid> = state.components[source]
        .iter()
        .map(|member| nodes[*member])
        .collect();
    members.sort_unstable();
    members
}

struct Tarjan<'a> {
    nodes: &'a [Uuid],
    index_of: &'a BTreeMap<Uuid, usize>,
    references: &'a BTreeMap<Uuid, BTreeSet<Uuid>>,
    set: &'a BTreeSet<Uuid>,
    index: usize,
    stack: Vec<usize>,
    on_stack: Vec<bool>,
    indices: Vec<Option<usize>>,
    low: Vec<usize>,
    components: Vec<Vec<usize>>,
}

impl Tarjan<'_> {
    fn strong(&mut self, at: usize) {
        self.indices[at] = Some(self.index);
        self.low[at] = self.index;
        self.index += 1;
        self.stack.push(at);
        self.on_stack[at] = true;
        let next: Vec<usize> = self
            .references
            .get(&self.nodes[at])
            .into_iter()
            .flatten()
            .filter_map(|to| {
                self.set
                    .contains(to)
                    .then(|| self.index_of.get(to).copied())
                    .flatten()
            })
            .collect();
        for next in next {
            if self.indices[next].is_none() {
                self.strong(next);
                self.low[at] = self.low[at].min(self.low[next]);
            } else if self.on_stack[next] {
                self.low[at] = self.low[at].min(self.indices[next].unwrap_or(self.low[at]));
            }
        }
        if self.low[at] == self.indices[at].unwrap_or(self.low[at]) {
            let mut component = Vec::new();
            while let Some(member) = self.stack.pop() {
                self.on_stack[member] = false;
                component.push(member);
                if member == at {
                    break;
                }
            }
            self.components.push(component);
        }
    }
}

/// The next page of `seeds`' closure: the closures of the oldest seeds in
/// turn, each in [`erase_order`], up to `max_versions` versions, and whether
/// more of the selection waits.
///
/// The seed query reads one extra row to detect another page.
async fn page_footprint(
    tx: &mut Transaction<'_, Postgres>,
    pairs: &[ReferencePair],
    owner_id: Uuid,
    request: &SeriesEraseRequest<'_>,
    seeds: Vec<Uuid>,
) -> Result<Result<(Footprint, bool), SeriesEraseRefusal>, StorageError> {
    let more_seeds = seeds.len() > request.max_series;
    let mut page = Footprint::default();
    for seed in seeds.into_iter().take(request.max_series) {
        if page.versions.contains_key(&seed) {
            continue;
        }
        let closure = close_footprint(tx, pairs, &[seed]).await?;
        if let Some(refusal) = scope_refusal(&closure, owner_id, request.own_schemas) {
            return Ok(page_or_refusal(page, refusal));
        }
        let series = closure.series();
        let placed = page.handles();
        let units: Vec<(Vec<Uuid>, usize)> = erase_order(&closure)
            .into_iter()
            .map(|unit| {
                unit.into_iter()
                    .filter(|handle| !placed.contains(handle))
                    .collect::<Vec<_>>()
            })
            .map(|unit| {
                let versions = unit.iter().map(|handle| series[handle].len()).sum();
                (unit, versions)
            })
            .collect();
        // A unit over either cap of an `Ids` call can never be erased, nor
        // erased again from the receipt it would leave. Refuse it before any
        // of this closure is taken. Older seeds already in the page are a
        // finished page: commit them, and refuse this seed next call.
        if let Some((unit, versions)) = units.iter().find(|(unit, versions)| {
            unit.len() > request.max_series || *versions > request.max_versions
        }) {
            return Ok(page_or_refusal(
                page,
                over(vec![format!(
                    "t={seed}: {} series, {versions} versions that cannot be split \
                     (max {} series, {} versions)",
                    unit.len(),
                    request.max_series,
                    request.max_versions
                )]),
            ));
        }
        for (unit, versions) in units {
            if page.versions.len() + versions > request.max_versions {
                return Ok(Ok((page, true)));
            }
            for handle in unit {
                for t in &series[&handle] {
                    page.versions.insert(*t, closure.versions[t].clone());
                }
                if let Some(via) = closure.joined_via.get(&handle) {
                    page.joined_via.insert(handle, via.clone());
                }
            }
        }
    }
    Ok(Ok((page, more_seeds)))
}

/// `Proxiima.ErasureExport.blockedSeed`. Rolling back earlier work would
/// cause every retry to meet the same blocked seed.
fn page_or_refusal(
    page: Footprint,
    refusal: SeriesEraseRefusal,
) -> Result<(Footprint, bool), SeriesEraseRefusal> {
    if page.versions.is_empty() {
        Err(refusal)
    } else {
        Ok((page, true))
    }
}

/// Result of one `erase_series` execution inside a series-erase session.
pub(crate) enum SeriesEraseWork {
    /// Active remote write-ahead publish intents were observed for the locked
    /// erase footprint before any row was deleted; the caller must roll back
    /// the erase transaction, durably invalidate these intents, and return a
    /// typed retryable error.
    InFlightIntents(Vec<crate::vector_index::InFlightIntent>),
    Applied {
        outcome: SeriesEraseOutcome,
        cold_purge: ColdPurgePlan,
        erased_entities: Vec<Uuid>,
    },
}

impl SeriesEraseWork {
    fn refused(refusal: SeriesEraseRefusal) -> Self {
        Self::Applied {
            outcome: SeriesEraseOutcome::Refused(refusal),
            cold_purge: ColdPurgePlan::default(),
            erased_entities: Vec::new(),
        }
    }
}

/// Resolve, refuse or erase one selection. The returned plan is the cold
/// debt the caller settles after commit.
///
/// # Errors
///
/// Storage faults; `Retryable` when the footprint changed between its
/// closure and its lock.
pub(crate) async fn erase_series(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    context: &crate::PgHostStateEraseContext,
    owner: &OwnerId,
    request: &SeriesEraseRequest<'_>,
    lock_vector_keys: bool,
) -> Result<SeriesEraseWork, StorageError> {
    let owner_id = owner.into_inner();
    let pairs = reference_pairs(tx, &context.surfaces, sidecars).await?;
    let (footprint, more_remaining) =
        match resolve_footprint(tx, sidecars, &pairs, owner_id, request).await? {
            Ok(resolved) => resolved,
            Err(refusal) => return Ok(SeriesEraseWork::refused(refusal)),
        };
    let ts = footprint.ts();
    // Before the turns, and also where none is left: a sentence can outlive
    // its turn, or never have had one.
    if let Some(refusal) = sentences::end_with(tx, owner_id, &ts, request.selection).await? {
        return Ok(SeriesEraseWork::refused(refusal));
    }
    if ts.is_empty() {
        if let SeriesEraseSelection::ConversationTurns(
            selection,
            proxiima_core::EraseCause::PersonDeleted { .. },
        ) = request.selection
        {
            super::erased_conversations::record_person_deleted_erase(tx, owner, &[], selection)
                .await?;
        }
        return Ok(SeriesEraseWork::Applied {
            outcome: SeriesEraseOutcome::Erased(SeriesEraseReport {
                more_remaining,
                ..SeriesEraseReport::default()
            }),
            cold_purge: ColdPurgePlan::default(),
            erased_entities: Vec::new(),
        });
    }

    // `Proxiima.ErasureExport.closureOrder`.
    lock_admissions_for_erase(tx, owner, &ts).await?;
    if footprint_grew(tx, &pairs, &footprint).await? {
        return Err(StorageError::Retryable(
            "erase footprint changed before its lock".into(),
        ));
    }
    if lock_vector_keys
        && let Some(intents) = lock_vector_keys_and_check_intents(tx, &ts, request.mode).await?
    {
        return Ok(SeriesEraseWork::InFlightIntents(intents));
    }

    let dangling_pins: i64 = sqlx::query_scalar(DANGLING_PINS_SQL)
        .bind(&ts)
        .fetch_one(tx.as_mut())
        .await
        .map_err(map_err)?;
    let cited = cited_blobs_locked_for_erase(tx, owner, &ts).await?;
    // Remember erased keys and conversation bound before `erase_memory_series`
    // deletes `ingest_keys`, only for `PersonDeleted` (`Proxiima.Erased.keptOfAnErase`).
    if let SeriesEraseSelection::ConversationTurns(
        selection,
        proxiima_core::EraseCause::PersonDeleted { .. },
    ) = request.selection
    {
        super::erased_conversations::record_person_deleted_erase(tx, owner, &ts, selection).await?;
    }
    delete_referencing_rows(tx, &pairs, &ts).await?;
    let (erased, cold_purge) = erase_memory_series(tx, sidecars, context, owner, &ts).await?;
    if usize::try_from(erased).ok() != Some(ts.len()) {
        return Err(StorageError::Internal(format!(
            "series erase deleted {erased} admissions of a locked footprint of {}",
            ts.len()
        )));
    }
    let report = build_series_erase_report(
        tx,
        &ts,
        &footprint,
        &cited,
        dangling_pins,
        &cold_purge,
        more_remaining,
    )
    .await?;
    Ok(SeriesEraseWork::Applied {
        outcome: SeriesEraseOutcome::Erased(report),
        cold_purge,
        erased_entities: ts,
    })
}

async fn build_series_erase_report(
    tx: &mut Transaction<'_, Postgres>,
    ts: &[Uuid],
    footprint: &Footprint,
    cited: &[Uuid],
    dangling_pins: i64,
    cold_purge: &ColdPurgePlan,
    more_remaining: bool,
) -> Result<SeriesEraseReport, StorageError> {
    let blobs_removed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM unnest($1::uuid[]) AS b(blob_id)
          WHERE NOT EXISTS (
                SELECT 1 FROM proxiima_core.blob k WHERE k.blob_id = b.blob_id)",
    )
    .bind(cited)
    .fetch_one(tx.as_mut())
    .await
    .map_err(map_err)?;

    Ok(SeriesEraseReport {
        versions: ts.iter().copied().map(MemoryId::new).collect(),
        series: footprint
            .handles()
            .into_iter()
            .map(proxiima_core::SeriesHandle::new)
            .collect(),
        referencing_series: count(footprint.referencing_series()),
        blobs_removed: int_to_u64(blobs_removed, "blobs removed")?,
        cold_objects_pending: count(cold_purge.entries().len()),
        dangling_pins: int_to_u64(dangling_pins, "dangling pins")?,
        more_remaining,
    })
}

fn count(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// Acquire canonical embedding key locks (level 5) strictly for the locked
/// `ts` footprint before deletes write `vector_index_debt` (level 6), and
/// report any active publish intents before delete triggers reset `generation`.
async fn lock_vector_keys_and_check_intents(
    tx: &mut Transaction<'_, Postgres>,
    ts: &[Uuid],
    mode: proxiima_core::verbs::own_erase::EraseMode,
) -> Result<Option<Vec<crate::vector_index::InFlightIntent>>, StorageError> {
    let keys: Vec<(Uuid, String, i16)> = sqlx::query_as(
        "SELECT entity_id, model_id, dim
           FROM proxiima_core.embedding_heads
          WHERE entity_id = ANY($1::uuid[])
         UNION
         SELECT entity_id, model_id, dim
           FROM proxiima_core.vector_index_debt
          WHERE entity_id = ANY($1::uuid[])",
    )
    .bind(ts)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    super::fact_embeddings::lock_embedding_keys_batch(tx.as_mut(), &keys).await?;
    if mode == proxiima_core::verbs::own_erase::EraseMode::Erase {
        let in_flight_intents =
            crate::vector_index::find_in_flight_intents_for_entities(tx.as_mut(), ts).await?;
        if !in_flight_intents.is_empty() {
            return Ok(Some(in_flight_intents));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proxiima_core::verbs::own_erase::{
        EraseMode, SeriesEraseRequest, SeriesEraseSelection, SeriesSelection,
    };
    use proxiima_core::{FactPayload as _, OwnerId, SchemaId, UserId, UtteranceV1};
    use uuid::Uuid;

    use super::{
        Footprint, OCCURRED_BEFORE_SQL, Version, erase_order, memory_uuid_floor, over,
        page_or_refusal, resolve_footprint,
    };
    use crate::test_fixtures::{create_content, create_user, fresh_pg, writer};

    #[tokio::test]
    async fn turn_age_selection_matches_the_whole_history() -> Result<(), Box<dyn std::error::Error>>
    {
        let (pg, _db) = fresh_pg("turn_age").await;
        let mut tx = pg.pool_for_tests().begin().await?;
        // Generate the history directly, including forgotten versions, in a rolled-back fixture.
        sqlx::raw_sql(
            "SET LOCAL session_replication_role = replica;
             WITH history AS (
                 SELECT i, v, md5(i::text)::uuid AS handle,
                        lpad((i*10+v)::text,32,'0')::uuid AS t
                   FROM generate_series(1,600) i,
                        LATERAL generate_series(1, 1 + i%4) v
             ), inserted AS (
                 INSERT INTO proxiima_core.memory
                    (handle,t,kind,owner_id,schema_id,occurred_at,forgotten_at,\"by\")
                 SELECT handle,t,'fact',md5((i%3)::text)::uuid,'core/utterance-v1',
                        'epoch'::timestamptz + ((i*v)%13 - 6)*interval '1 day',
                        CASE WHEN (i+v)%5=0 THEN now() END,handle FROM history
                 RETURNING t
             )
             INSERT INTO proxiima_core.utterance_v1 (t,speaker,conversation_id,text)
             SELECT t,'user', CASE WHEN (i+v)%7=0 THEN 'kept' ELSE 'other' END,'turn'
               FROM history JOIN inserted USING (t);
             SET LOCAL session_replication_role = origin;",
        )
        .execute(&mut *tx)
        .await?;
        let owners: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT owner_id FROM proxiima_core.memory_including_forgotten",
        )
        .fetch_all(&mut *tx)
        .await?;
        assert_eq!(owners.len(), 3);
        let within: Vec<Uuid> = sqlx::query_scalar("SELECT DISTINCT handle FROM proxiima_core.memory_including_forgotten ORDER BY handle LIMIT 300")
            .fetch_all(&mut *tx).await?;
        for owner in owners {
            for subset in [None, Some(within.as_slice())] {
                for limit in [7, 1000] {
                    let cutoff = time::OffsetDateTime::UNIX_EPOCH;
                    let kept = ["kept".to_owned()];
                    let expected: Vec<Uuid> = sqlx::query_scalar(concat!(
                        newest_versions_cte!(),
                        "SELECT n.t FROM newest n WHERE n.occurred_at < $3
                           AND ($6::uuid[] IS NULL OR n.handle = ANY($6))
                           AND NOT EXISTS (SELECT 1 FROM versions v
                               JOIN proxiima_core.utterance_v1 u ON u.t=v.t
                              WHERE v.handle=n.handle AND u.conversation_id=ANY($4))
                         ORDER BY n.occurred_at,n.t LIMIT $5"
                    ))
                    .bind(owner)
                    .bind(UtteranceV1::SCHEMA_ID)
                    .bind(cutoff)
                    .bind(&kept[..])
                    .bind(limit)
                    .bind(subset)
                    .fetch_all(&mut *tx)
                    .await?;
                    assert!(expected.len() >= 7);
                    let actual = super::conversation_turns_before_seeds(
                        &mut tx, owner, cutoff, &kept, subset, limit,
                    )
                    .await?;
                    assert_eq!(actual, expected);
                }
            }
        }
        Ok(())
    }

    /// A closure of one-version series `1..=n`; each `(a, b)` is a row of
    /// series `a` that references series `b`.
    fn closure(n: u128, references: &[(u128, u128)]) -> Footprint {
        let id = |n: u128| Uuid::from_u128(n);
        Footprint {
            versions: (1..=n)
                .map(|n| {
                    let version = Version {
                        handle: id(n),
                        owner_id: id(0),
                        schema_id: None,
                    };
                    (id(n), version)
                })
                .collect::<BTreeMap<_, _>>(),
            references: references.iter().map(|(a, b)| (id(*a), id(*b))).collect(),
            ..Footprint::default()
        }
    }

    fn numbers(order: Vec<Vec<Uuid>>) -> Vec<Vec<u128>> {
        order
            .into_iter()
            .map(|unit| unit.into_iter().map(|handle| handle.as_u128()).collect())
            .collect()
    }

    /// Pages 4 and 5 cite attachment 2, page 6 cites attachment 3, both
    /// attachments cite the mail 1: every page goes before any attachment,
    /// and the mail, the seed, is last.
    #[test]
    fn a_referrer_goes_before_what_it_references_and_the_seed_is_last() {
        let order = erase_order(&closure(6, &[(2, 1), (3, 1), (4, 2), (5, 2), (6, 3)]));
        assert_eq!(
            numbers(order),
            vec![vec![4], vec![5], vec![6], vec![2], vec![3], vec![1]]
        );
    }

    /// A series that is referenced by a later rank waits for all of its
    /// referrers, not the first: 3 cites 1 directly and through 2.
    #[test]
    fn a_series_waits_for_its_last_referrer() {
        let order = erase_order(&closure(3, &[(3, 1), (3, 2), (2, 1)]));
        assert_eq!(numbers(order), vec![vec![3], vec![2], vec![1]]);
    }

    /// 2 and 3 cite each other and the seed 1; 4 cites 5, which cites 1. The
    /// ring is one unit, placed when its turn comes, and the seed, which
    /// hangs below it, still goes last.
    #[test]
    fn a_ring_is_one_unit_and_what_hangs_below_it_is_ranked_after() {
        let order = erase_order(&closure(5, &[(2, 3), (3, 2), (3, 1), (4, 5), (5, 1)]));
        assert_eq!(numbers(order), vec![vec![4], vec![5], vec![2, 3], vec![1]]);
    }

    /// A ring that references a large series: the series is not dragged
    /// into the ring's unit, so it can be paged on its own.
    #[test]
    fn a_ring_does_not_absorb_what_it_references() {
        let order = erase_order(&closure(4, &[(1, 2), (2, 1), (1, 3), (2, 4), (3, 4)]));
        assert_eq!(numbers(order), vec![vec![1, 2], vec![3], vec![4]]);
    }

    /// Two rings with no path between them are two units, oldest first, so
    /// neither is refused for the other's size.
    #[test]
    fn disjoint_rings_are_separate_units() {
        let order = erase_order(&closure(4, &[(1, 2), (2, 1), (3, 4), (4, 3)]));
        assert_eq!(numbers(order), vec![vec![1, 2], vec![3, 4]]);
    }

    /// 1 and 2 cite each other and 2 cites 3, which cites 4 and is cited by
    /// it. The ring that references the other goes first.
    #[test]
    fn a_ring_that_references_another_goes_before_it() {
        let order = erase_order(&closure(4, &[(1, 2), (2, 1), (2, 3), (3, 4), (4, 3)]));
        assert_eq!(numbers(order), vec![vec![1, 2], vec![3, 4]]);
    }

    /// Versions of one series referencing each other are not an edge between
    /// series.
    #[test]
    fn a_series_that_references_itself_is_not_a_ring() {
        let mut closure = closure(2, &[(2, 1)]);
        let second = Uuid::from_u128(3);
        closure.versions.insert(
            second,
            Version {
                handle: Uuid::from_u128(2),
                owner_id: Uuid::from_u128(0),
                schema_id: None,
            },
        );
        closure.references.push((second, Uuid::from_u128(2)));
        assert_eq!(numbers(erase_order(&closure)), vec![vec![2], vec![1]]);
    }

    #[test]
    fn blocked_paged_seed_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json")).unwrap();
        let rows = vectors["Proxiima.ErasureExport.blockedSeed"]
            .as_array()
            .unwrap();
        for row in rows.iter().filter(|row| row["in"][0] == true) {
            let has_earlier_work = row["in"][1].as_bool().unwrap();
            let page = closure(u128::from(has_earlier_work), &[]);
            let versions = page.ts();
            let refusal = over(vec!["blocked seed".into()]);
            match page_or_refusal(page, refusal.clone()) {
                Ok((page, more_remaining)) => {
                    assert_eq!(row["out"], "returnEarlierPage");
                    assert_eq!(page.ts(), versions);
                    assert!(more_remaining);
                }
                Err(actual) => {
                    assert_eq!(row["out"], "refuse");
                    assert_eq!(actual, refusal);
                }
            }
        }
    }

    #[tokio::test]
    async fn occurrence_and_admission_share_one_page_order() {
        let (pg, _database) = fresh_pg("mixed_erase_clocks").await;
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        let schema = "test/mixed-erase-clocks";
        create_user(pool, user)
            .await
            .expect("register fixture owner");
        let content = create_content(pool, owner, schema, [0; 32])
            .await
            .expect("create derived content");
        let instant = |second| time::OffsetDateTime::from_unix_timestamp(second).unwrap();
        let derived = memory_uuid_floor(instant(1_790_000_000));
        let tied_fact = memory_uuid_floor(instant(1_790_000_001));
        let recent_fact = memory_uuid_floor(instant(1_790_000_002));
        let old_fact = memory_uuid_floor(instant(1_790_000_003));
        let cutoff = instant(1_790_000_004);
        // Fixed admission IDs make a cross-kind clock tie reproducible.
        for (t, occurred_at) in [
            (old_fact, Some(instant(1_789_999_999))),
            (derived, None),
            (tied_fact, Some(instant(1_790_000_000))),
            (recent_fact, Some(instant(1_790_000_001))),
        ] {
            let kind = if occurred_at.is_some() {
                "fact"
            } else {
                "abstraction"
            };
            sqlx::query(
                "INSERT INTO proxiima_core.memory_head (handle, t, kind, owner_id, schema_id)
                 VALUES ($1, $1, $2::text::proxiima_core.memory_kind, $3, $4)",
            )
            .bind(t)
            .bind(kind)
            .bind(owner.into_inner())
            .bind(schema)
            .execute(pool)
            .await
            .expect("insert fixture head");
            sqlx::query(
                "INSERT INTO proxiima_core.memory
                    (handle, t, kind, owner_id, schema_id, occurred_at, content_id, origins, \"by\")
                 SELECT handle, t, kind, owner_id, schema_id, $2, $3, $4, $5
                   FROM proxiima_core.memory_head WHERE handle = $1",
            )
            .bind(t)
            .bind(occurred_at)
            .bind((t == derived).then_some(content))
            .bind((t == derived).then_some(old_fact).as_slice())
            .bind(writer().by)
            .execute(pool)
            .await
            .expect("insert fixture version");
        }
        let seeds: Vec<Uuid> = sqlx::query_scalar(OCCURRED_BEFORE_SQL)
            .bind(owner.into_inner())
            .bind(schema)
            .bind(cutoff)
            .bind(memory_uuid_floor(cutoff))
            .bind(3_i64)
            .fetch_all(pool)
            .await
            .expect("the next page of mixed-clock series");
        assert_eq!(seeds, [old_fact, derived, tied_fact]);
    }

    /// The selection that joins a list of kept conversations leaves no
    /// prepared statement on its connection, so no later call can run a
    /// generic plan of it. The other selection by age does leave one, which
    /// shows that the search finds them.
    #[tokio::test]
    async fn the_kept_conversations_are_planned_at_every_call() {
        let (pg, _database) = fresh_pg("kept_conversations_plan").await;
        let mut tx = pg.pool_for_tests().begin().await.expect("a transaction");
        let cutoff = time::OffsetDateTime::now_utc();
        let turns = UtteranceV1::SCHEMA_ID;
        for selection in [
            SeriesSelection::ConversationTurnsBefore {
                cutoff,
                kept_conversations: vec!["harbour".into()],
            },
            SeriesSelection::OccurredBefore {
                schema: SchemaId::new(turns.into()),
                cutoff,
            },
        ] {
            let request = SeriesEraseRequest {
                own_schemas: &[turns.to_owned()],
                selection: SeriesEraseSelection::Own(&selection),
                sidecar_table: None,
                max_series: 1,
                max_versions: 1,
                mode: EraseMode::DryRun,
            };
            let sidecars = crate::core_pg_sidecars();
            resolve_footprint(&mut tx, &sidecars, &[], Uuid::now_v7(), &request)
                .await
                .expect("the selection runs")
                .expect("an empty store refuses nothing");
        }
        let prepared: Vec<bool> = sqlx::query_scalar(
            "SELECT statement LIKE '%kept (conversation_id)%'
               FROM pg_catalog.pg_prepared_statements
              WHERE statement LIKE 'WITH own AS%'",
        )
        .fetch_all(&mut *tx)
        .await
        .expect("the connection's prepared statements");
        assert_eq!(prepared, [false], "only the other selection is prepared");
    }

    #[test]
    fn the_floor_orders_below_every_memory_uuid_of_its_millisecond_and_above_the_last() {
        let cutoff = time::OffsetDateTime::from_unix_timestamp(1_790_000_000).expect("valid");
        let floor = memory_uuid_floor(cutoff);
        let millis = u64::try_from(cutoff.unix_timestamp() * 1000).expect("positive");
        let id_at = |millis: u64| {
            let mut bytes = proxiima_core::new_memory_uuid(3).into_bytes();
            bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
            uuid::Uuid::from_bytes(bytes)
        };
        let at = id_at(millis);
        let before = id_at(millis - 1);
        assert!(before < floor, "a t minted a millisecond earlier is before");
        assert!(at >= floor, "a t minted in the cutoff millisecond is not");
        assert_eq!(floor.get_version_num(), 8);
    }
}
