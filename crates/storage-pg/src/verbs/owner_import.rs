//! The owner export read back into this store, in one transaction.
//!
//! The import's input is an [`OwnerImport`] the engine already checked
//! against the declarations. What this module adds is what only the store
//! can answer: whether it already holds the owner's series or a pin's
//! target, which columns each surface has, and in which order the rows meet
//! the store's foreign keys and pin checks. Every statement is generated
//! from a surface's declaration and the catalog; no table is named here.

use std::collections::{BTreeMap, BTreeSet};

use proxiima_core::owner_inverse::{
    ImportAuthorization, OwnerExportPinKind, OwnerExportTarget, OwnerImport, OwnerImportOutcome,
    OwnerImportReceipt, OwnerImportRefusal, OwnerSurfaces, PlacedObjects, SERIES_HANDLE_COLUMN,
    StagedSurface,
};
use proxiima_core::spiice::{ExportRule, ImportRule, Rebuild, Surface};
use proxiima_core::{OwnerId, PgIdent, SqlText, StorageError, StorageRule};
use serde_json::{Map, Value};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::error::map_err;
use crate::ports::goal_heads::{GoalHeadPort, GoalHeadSnapshot};
use crate::sidecars::PgSidecarRegistryFrozen;

/// The setting the pin checks read the declared endpoints from
/// (`Proxiima.ErasureExport.importEndpoint`).
const ENDPOINTS_SETTING: &str = "proxiima_core.import_endpoints";

/// The column a memory version records its forget under, which the series
/// head rule orders by (`Proxiima.ForgetRestore.repairHead`).
const FORGOTTEN_COLUMN: &str = "forgotten_at";

/// Write `import` for its owner, or refuse it by name with nothing written.
///
/// # Errors
///
/// A storage error when a statement or the commit fails; nothing commits.
pub(crate) async fn import_owner(
    platform: &crate::PgPlatformScope,
    sidecars: &PgSidecarRegistryFrozen,
    auth: &ImportAuthorization,
    import: &OwnerImport,
    objects: &PlacedObjects<'_>,
    surfaces: &OwnerSurfaces,
    heads: &GoalHeadPort,
) -> Result<OwnerImportOutcome, StorageError> {
    if auth.target() != import.target() {
        return Err(StorageError::ConstraintViolation(
            "import target differs from sealed authorization".into(),
        ));
    }
    let mut tx = platform.begin().await?;
    match write(&mut tx, sidecars, import, objects, surfaces, heads).await? {
        Ok(receipt) => {
            tx.commit().await.map_err(map_err)?;
            Ok(OwnerImportOutcome::Imported(receipt))
        }
        Err(refusal) => {
            tx.rollback().await.map_err(map_err)?;
            Ok(OwnerImportOutcome::Refused(refusal))
        }
    }
}

type Refusable<T> = Result<Result<T, OwnerImportRefusal>, StorageError>;

macro_rules! refuse_on {
    ($expr:expr) => {
        match $expr {
            Ok(value) => value,
            Err(refusal) => return Ok(Err(refusal)),
        }
    };
}

/// The rows the read pass found admissible, in the order the store admits
/// them: the only input the write pass takes. Only [`read`] builds one. The
/// database's own constraints and triggers decide the rest as the rows are
/// written.
struct Checked {
    runs: Vec<Write>,
}

async fn write(
    tx: &mut Transaction<'static, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    import: &OwnerImport,
    objects: &PlacedObjects<'_>,
    surfaces: &OwnerSurfaces,
    heads: &GoalHeadPort,
) -> Refusable<OwnerImportReceipt> {
    let checked = refuse_on!(read(tx, import, objects, surfaces).await?);
    commit_rows(tx, sidecars, import, surfaces, checked, heads).await
}

/// Every check the import makes, before it writes anything: the locks, the
/// owner, every row through the row contract, the pins the rows project, and
/// what this store already holds. Its refusals are all an import has.
async fn read(
    tx: &mut Transaction<'static, Postgres>,
    import: &OwnerImport,
    objects: &PlacedObjects<'_>,
    surfaces: &OwnerSurfaces,
) -> Refusable<Checked> {
    let owner = import.owner();
    // The core tables before any owner fence, the order a schema evolution
    // and the bulk erase take them in, so neither waits on the other.
    crate::access::fences::lock_evolution_tables_tx(tx).await?;
    // The owner's exclusive fence, the one its erase and its writers take: a
    // second import waits, then finds the first one's series held. Held, it
    // refuses an owner this store removed, whenever the removal committed.
    match crate::access::fences::lock_owner_fences_exclusive_tx(tx, &[owner]).await {
        Err(StorageError::Refused {
            rule: StorageRule::OwnerRemoved,
            ..
        }) => return Ok(Err(OwnerImportRefusal::OwnerRemoved { owner })),
        fenced => fenced?,
    }
    refuse_on!(owner_kind_admits(tx, import.target()).await?);
    refuse_on!(objects_kept(tx, objects).await?);
    // The rows left out are read like every other, and none is written.
    for staged in import.left() {
        refuse_on!(bound_rows(tx, staged, owner).await?);
    }
    let runs = refuse_on!(planned_writes(tx, import, surfaces, owner).await?);
    // The version lock every pin write takes, on each id the endpoint checks
    // below read: an import of another owner that shares an id, the target
    // of one stream's pin and a version of the other's, waits here and then
    // reads what the first one committed.
    let ids = import
        .endpoints()
        .union(import.versions())
        .copied()
        .collect::<Vec<_>>();
    sqlx::query("SELECT proxiima_core.lock_pin_targets($1)")
        .bind(&ids)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    refuse_on!(no_series_held(tx, surfaces, import).await?);
    refuse_on!(no_endpoint_arrives(tx, surfaces, import.versions()).await?);
    // The exact pins this import writes to an endpoint, each from its source
    // version: the only pins the pin checks admit to an absent target.
    let endpoint_pins = import
        .pins()
        .iter()
        .filter(|pin| import.endpoints().contains(&pin.target_t))
        .map(|pin| (pin.source_t, pin.target_t))
        .collect::<BTreeSet<_>>();
    let declared = endpoint_pins
        .iter()
        .map(|(source, target)| format!("{source}:{target}"))
        .collect::<Vec<_>>()
        .join(",");
    sqlx::query("SELECT set_config($1, $2, true)")
        .bind(ENDPOINTS_SETTING)
        .bind(declared)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    refuse_on!(no_endpoint_held(tx, &endpoint_pins).await?);
    Ok(Ok(Checked { runs }))
}

/// The first Goal rule the owner's imported rows break: the rules a
/// declaration, a revision and a start are admitted by, and the follow-up
/// rule.
async fn goal_rule_refusal(
    tx: &mut Transaction<'static, Postgres>,
    owner: OwnerId,
) -> Result<Option<OwnerImportRefusal>, StorageError> {
    // The imported heads keep the rules a declaration is admitted by; a
    // version that waits on a since abandoned Goal is history and stays.
    if let Some(rule) = crate::verbs::goal_write::prerequisites::owner_history_refusal(
        tx.as_mut(),
        &[owner.into_inner()],
    )
    .await?
    {
        return Ok(Some(OwnerImportRefusal::BrokenRule {
            table: crate::verbs::goal_write::prerequisites::PREREQUISITE_COLUMN
                .0
                .to_owned(),
            rule,
        }));
    }
    // `Proxiima.Goals.followDeclarable`: an imported follow-up names an
    // Achieved series of the stream's owner.
    if let Some(rule) =
        crate::verbs::goal_write::owner_follows_refusal(tx.as_mut(), &[owner.into_inner()]).await?
    {
        return Ok(Some(OwnerImportRefusal::BrokenRule {
            table: "proxiima_core.goal".to_owned(),
            rule: rule.to_owned(),
        }));
    }
    Ok(None)
}

/// Write what the read pass admitted. A row the database's constraints or
/// triggers refuse is named ([`crate::error::import_row_refusal`]); anything
/// else that fails is a storage fault. Either way the transaction rolls back
/// whole.
async fn commit_rows(
    tx: &mut Transaction<'static, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    import: &OwnerImport,
    surfaces: &OwnerSurfaces,
    checked: Checked,
    heads: &GoalHeadPort,
) -> Refusable<OwnerImportReceipt> {
    let owner = import.owner();
    let heads_before = if heads.is_registered() {
        Some(GoalHeadSnapshot::read_owner(tx.as_mut(), owner).await?)
    } else {
        None
    };
    if let OwnerExportTarget::PersonalOwner { .. } = import.target() {
        crate::access::owner_registry::ensure_owner_row(tx.as_mut(), &owner).await?;
    }
    let mut written: BTreeMap<String, u64> = BTreeMap::new();
    for (table, rows) in checked.runs {
        let count = refuse_on!(insert_rows(tx, &table, &rows).await?);
        *written.entry(table.as_str().to_owned()).or_default() += count;
    }
    if surfaces
        .surfaces()
        .iter()
        .any(|surface| surface.import == ImportRule::Rebuilt(Rebuild::LexicalProjection))
    {
        let versions = import.versions().iter().copied().collect::<Vec<_>>();
        sidecars.rebuild_projections_of_live(tx, &versions).await?;
    }
    if let Err(e) = sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(tx.as_mut())
        .await
    {
        return match crate::error::import_row_refusal(&e, "") {
            Some(refusal) => Ok(Err(refusal)),
            None => Err(map_err(e)),
        };
    }
    if let Some(refusal) = goal_rule_refusal(tx, owner).await? {
        return Ok(Err(refusal));
    }
    // `Proxiima.Goals.headPortCalled`: every series the import brought in,
    // once nothing can refuse it.
    if let Some(before) = heads_before {
        let after = GoalHeadSnapshot::read_owner(tx.as_mut(), owner).await?;
        heads
            .record(
                tx,
                before.moves_to(&after, proxiima_core::storage_ports::GoalHeadCause::Import)?,
            )
            .await?;
    }
    Ok(Ok(OwnerImportReceipt {
        owner,
        written,
        left: import
            .left()
            .iter()
            .map(|staged| {
                (
                    staged.surface().table.to_owned(),
                    staged.rows().len() as u64,
                )
            })
            .collect(),
        endpoints: import.endpoints().len() as u64,
    }))
}

/// Whether this store can take the stream's owner: absent, for a person the
/// write pass registers, or registered as the stream's kind. A group is
/// never registered by an import.
async fn owner_kind_admits(
    tx: &mut Transaction<'static, Postgres>,
    target: &OwnerExportTarget,
) -> Refusable<()> {
    let owner = target.owner();
    let kind: Option<String> =
        sqlx::query_scalar("SELECT kind::text FROM proxiima_core.owners WHERE owner_id = $1")
            .bind(owner.into_inner())
            .fetch_optional(tx.as_mut())
            .await
            .map_err(map_err)?;
    let admits = match (target, kind.as_deref()) {
        (OwnerExportTarget::PersonalOwner { .. }, None | Some("personal"))
        | (OwnerExportTarget::GroupOwner { .. }, Some("group")) => true,
        (OwnerExportTarget::PersonalOwner { .. } | OwnerExportTarget::GroupOwner { .. }, _) => {
            false
        }
    };
    if !admits {
        return Ok(Err(OwnerImportRefusal::OwnerKindDiffers { owner }));
    }
    Ok(Ok(()))
}

/// Refuse a held memory or goal series. Prefer collisions whose ownership
/// does not establish a repeat for this owner.
async fn no_series_held(
    tx: &mut Transaction<'static, Postgres>,
    surfaces: &OwnerSurfaces,
    import: &OwnerImport,
) -> Refusable<()> {
    let handles = import.series_handles().into_iter().collect::<Vec<_>>();
    let owner = import.owner();
    let candidates = surfaces.surfaces().iter().filter(|surface| {
        proxiima_core::owner_inverse::series_column(surface).is_some()
            || surface.import == ImportRule::Rebuilt(Rebuild::SeriesHead)
    });
    let column = PgIdent::column(SERIES_HANDLE_COLUMN)?;
    let mut same_owner = None;
    for surface in candidates {
        let table = PgIdent::table(surface.table)?;
        let owner_value = match surface.owner_column {
            Some(column) => {
                let mut value = SqlText::new("");
                value.push_ident(&PgIdent::column(column)?);
                value
            }
            None => SqlText::new("NULL::uuid"),
        };
        let mut sql = SqlText::new("SELECT ");
        sql.push_ident(&column)
            .push(", ")
            .push_text(&owner_value)
            .push(" FROM ")
            .push_ident(&table)
            .push(" WHERE ")
            .push_ident(&column)
            .push(" = ANY($1) ORDER BY ")
            .push_text(&owner_value)
            .push(" IS NOT DISTINCT FROM $2, 1 LIMIT 1");
        let held: Option<(Uuid, Option<Uuid>)> = sqlx::query_as(sql)
            .bind(&handles)
            .bind(owner.into_inner())
            .fetch_optional(tx.as_mut())
            .await
            .map_err(map_err)?;
        if let Some((handle, held_by)) = held {
            let held_by = held_by.map(OwnerId::from);
            let refusal = OwnerImportRefusal::SeriesHeld {
                handle,
                owner: held_by,
            };
            if held_by != Some(owner) {
                return Ok(Err(refusal));
            }
            same_owner.get_or_insert(refusal);
        }
    }
    Ok(same_owner.map_or(Ok(()), Err))
}

/// The first endpoint the pin checks would not admit, refused: a row here,
/// live, forgotten or erased, answers to its id, and a pin to it would be an
/// edge into a memory the stream does not carry. Asked of the one predicate
/// the checks read, after the endpoint pins are declared.
async fn no_endpoint_held(
    tx: &mut Transaction<'static, Postgres>,
    pins: &BTreeSet<(Uuid, Uuid)>,
) -> Refusable<()> {
    let (sources, targets): (Vec<Uuid>, Vec<Uuid>) = pins.iter().copied().unzip();
    let held: Option<Uuid> = sqlx::query_scalar(
        "SELECT e.target FROM unnest($1::uuid[], $2::uuid[]) AS e(source, target)
          WHERE NOT proxiima_core.import_endpoint_permits(
                    current_setting('app.proxiima_scope', true), e.source, e.target)
          ORDER BY e.target LIMIT 1",
    )
    .bind(&sources)
    .bind(&targets)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?;
    if let Some(target) = held {
        return Ok(Err(OwnerImportRefusal::PinTargetHeld { target }));
    }
    Ok(Ok(()))
}

/// The first version of the stream a row here already pins, refused: an
/// earlier import left it as an endpoint, and writing it would turn that
/// endpoint into an edge neither stream carried. With
/// `Proxiima.ErasureExport.importEndpoint` this keeps an import from forging
/// an edge whichever of the two streams arrives first.
async fn no_endpoint_arrives(
    tx: &mut Transaction<'static, Postgres>,
    surfaces: &OwnerSurfaces,
    versions: &BTreeSet<Uuid>,
) -> Refusable<()> {
    if versions.is_empty() {
        return Ok(Ok(()));
    }
    let Some(sql) = crate::verbs::owner_export::pin_projection_statement(
        surfaces,
        crate::verbs::owner_export::PinsOf::TargetAmong,
    )?
    else {
        return Ok(Ok(()));
    };
    let versions = versions.iter().copied().collect::<Vec<_>>();
    let pinned: Option<(Uuid, Uuid, String)> = sqlx::query_as(sql)
        .bind(&versions)
        .fetch_optional(tx.as_mut())
        .await
        .map_err(map_err)?;
    if let Some((_, target, _)) = pinned {
        return Ok(Err(OwnerImportRefusal::PinnedAsEndpoint { target }));
    }
    Ok(Ok(()))
}

/// A table's columns, split into those an insert names and those the store
/// generates itself.
struct Columns {
    insertable: BTreeSet<String>,
    generated: BTreeSet<String>,
}

async fn columns(
    tx: &mut Transaction<'static, Postgres>,
    table: &str,
) -> Result<Columns, StorageError> {
    let all: Vec<(String, bool)> = sqlx::query_as(
        "SELECT attname::text, attgenerated <> '' FROM pg_catalog.pg_attribute
          WHERE attrelid = $1::regclass AND attnum > 0 AND NOT attisdropped",
    )
    .bind(table)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    let (generated, insertable): (Vec<_>, Vec<_>) =
        all.into_iter().partition(|(_, generated)| *generated);
    Ok(Columns {
        insertable: insertable.into_iter().map(|(name, _)| name).collect(),
        generated: generated.into_iter().map(|(name, _)| name).collect(),
    })
}

/// One foreign key between two of the import's tables: the referencing
/// table and columns, and the referenced table and columns, in key order.
struct ForeignKey {
    child: String,
    columns: Vec<String>,
    parent: String,
    referenced: Vec<String>,
}

/// Every foreign key from one of `tables` to another.
async fn foreign_keys(
    tx: &mut Transaction<'static, Postgres>,
    tables: &[&'static str],
) -> Result<Vec<ForeignKey>, StorageError> {
    let names = tables
        .iter()
        .map(|table| (*table).to_owned())
        .collect::<Vec<_>>();
    let keys: Vec<(String, Vec<String>, String, Vec<String>)> = sqlx::query_as(
        "SELECT cn.nspname || '.' || c.relname,
                ARRAY(SELECT a.attname::text FROM unnest(k.conkey) WITH ORDINALITY AS u(n, o)
                        JOIN pg_catalog.pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = u.n
                       ORDER BY u.o),
                pn.nspname || '.' || p.relname,
                ARRAY(SELECT a.attname::text FROM unnest(k.confkey) WITH ORDINALITY AS u(n, o)
                        JOIN pg_catalog.pg_attribute a ON a.attrelid = k.confrelid AND a.attnum = u.n
                       ORDER BY u.o)
           FROM pg_catalog.pg_constraint k
           JOIN pg_catalog.pg_class c ON c.oid = k.conrelid
           JOIN pg_catalog.pg_namespace cn ON cn.oid = c.relnamespace
           JOIN pg_catalog.pg_class p ON p.oid = k.confrelid
           JOIN pg_catalog.pg_namespace pn ON pn.oid = p.relnamespace
          WHERE k.contype = 'f'
            AND cn.nspname || '.' || c.relname = ANY($1)
            AND pn.nspname || '.' || p.relname = ANY($1)
            AND k.conrelid <> k.confrelid",
    )
    .bind(&names)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(keys
        .into_iter()
        .map(|(child, columns, parent, referenced)| ForeignKey {
            child,
            columns,
            parent,
            referenced,
        })
        .collect())
}

/// The rows the import writes into `table`.
fn rows_of<'a>(
    tables: &'a [(Surface, Vec<Map<String, Value>>)],
    table: &'a str,
) -> impl Iterator<Item = &'a Map<String, Value>> + 'a {
    tables
        .iter()
        .filter(move |(surface, _)| surface.table == table)
        .flat_map(|(_, rows)| rows.iter())
}

/// Every foreign key between the import's tables resolves inside the stream:
/// a row the stream carries never names a row only this store holds.
fn references_resolve(
    keys: &[ForeignKey],
    tables: &[(Surface, Vec<Map<String, Value>>)],
) -> Result<(), OwnerImportRefusal> {
    let tuple = |row: &Map<String, Value>, columns: &[String]| {
        columns
            .iter()
            .map(|column| {
                row.get(column)
                    .filter(|value| !value.is_null())
                    .map(Value::to_string)
            })
            .collect::<Option<Vec<_>>>()
    };
    for key in keys {
        let carried = rows_of(tables, &key.parent)
            .filter_map(|row| tuple(row, &key.referenced))
            .collect::<BTreeSet<_>>();
        if rows_of(tables, &key.child)
            .filter_map(|row| tuple(row, &key.columns))
            .any(|named| !carried.contains(&named))
        {
            return Err(OwnerImportRefusal::UnresolvedReference {
                table: key.child.clone(),
                column: key.columns.join(","),
            });
        }
    }
    Ok(())
}

/// Every series reference no foreign key holds names a series the stream
/// carries in the same table.
fn series_references_resolve(
    tables: &[(Surface, Vec<Map<String, Value>>)],
) -> Result<(), OwnerImportRefusal> {
    for (table, column) in crate::verbs::owner_export::SERIES_REFERENCES {
        let rows = rows_of(tables, table).collect::<Vec<_>>();
        let handles = rows
            .iter()
            .filter_map(|row| row.get(SERIES_HANDLE_COLUMN))
            .map(Value::to_string)
            .collect::<BTreeSet<_>>();
        if rows
            .iter()
            .filter_map(|row| row.get(*column))
            .flat_map(|named| match named {
                Value::Array(each) => each.iter().collect(),
                Value::Null => Vec::new(),
                one => vec![one],
            })
            .any(|named| !handles.contains(&named.to_string()))
        {
            return Err(OwnerImportRefusal::UnresolvedReference {
                table: (*table).to_owned(),
                column: (*column).to_owned(),
            });
        }
    }
    Ok(())
}

/// Every Goal version names each prerequisite series once, as
/// [`proxiima_core::GoalPrerequisites::new`] admits a declaration; a list
/// that names one twice reads back as no Goal's.
fn prerequisites_named_once(
    tables: &[(Surface, Vec<Map<String, Value>>)],
) -> Result<(), OwnerImportRefusal> {
    let (table, column) = crate::verbs::goal_write::prerequisites::PREREQUISITE_COLUMN;
    for row in rows_of(tables, table) {
        let Some(named) = row.get(column) else {
            continue;
        };
        let handles = serde_json::from_value::<Vec<proxiima_core::GoalHandle>>(named.clone())
            .map_err(|_| OwnerImportRefusal::BadValue {
                table: table.to_owned(),
                column: column.to_owned(),
            })?;
        if let Err(refused) = proxiima_core::GoalPrerequisites::new(handles) {
            return Err(OwnerImportRefusal::BrokenRule {
                table: table.to_owned(),
                rule: refused.message,
            });
        }
    }
    Ok(())
}

/// A series' newest version so far: whether it is live, its `t`, its row.
type Newest<'row> = (bool, Uuid, &'row Map<String, Value>);

/// Where a row is written: its table's level, its version's place in the
/// replay order, then the order it was staged in.
type Place = (usize, Option<usize>, usize);

/// One run of rows bound for one table.
type Write = (PgIdent, Vec<Map<String, Value>>);

/// Every row the import writes, as runs in the order the store admits them:
/// a table after every table its foreign keys name, the series heads before
/// their versions, and the memory and goal versions of one owner interleaved
/// by `t`, the order they were admitted in, so each pin meets its target.
async fn planned_writes(
    tx: &mut Transaction<'static, Postgres>,
    import: &OwnerImport,
    surfaces: &OwnerSurfaces,
    owner: OwnerId,
) -> Refusable<Vec<Write>> {
    let mut tables: Vec<(Surface, Vec<Map<String, Value>>)> = Vec::new();
    for staged in import.taken() {
        let surface = *staged.surface();
        let rows = refuse_on!(bound_rows(tx, staged, owner).await?);
        tables.push((surface, rows));
    }
    for surface in surfaces.surfaces() {
        let (ImportRule::Rebuilt(Rebuild::SeriesHead), ExportRule::DerivedFrom { source, .. }) =
            (surface.import, surface.export)
        else {
            continue;
        };
        let Some(staged) = import
            .taken()
            .iter()
            .find(|staged| staged.surface().table == source)
        else {
            continue;
        };
        let columns = columns(tx, surface.table).await?;
        tables.push((*surface, series_heads(surface, staged, &columns.insertable)));
    }

    let names = tables
        .iter()
        .map(|(surface, _)| surface.table)
        .collect::<Vec<_>>();
    // Every table an import writes, carried rows or not: a reference into a
    // surface the stream holds no row of resolves to nothing in it.
    let written = surfaces
        .surfaces()
        .iter()
        .filter(|surface| {
            matches!(
                surface.import,
                ImportRule::Taken | ImportRule::Rebuilt(Rebuild::SeriesHead)
            )
        })
        .map(|surface| surface.table)
        .collect::<Vec<_>>();
    let keys = foreign_keys(tx, &written).await?;
    refuse_on!(references_resolve(&keys, &tables));
    refuse_on!(series_references_resolve(&tables));
    refuse_on!(prerequisites_named_once(&tables));
    refuse_on!(staged_pins_agree(tx, import, surfaces, &tables).await?);
    let level = table_levels(surfaces, &names, &keys)?;

    let mut ordered: Vec<(Place, &'static str, Map<String, Value>)> = Vec::new();
    for (surface, rows) in tables {
        let at = level[&node(surfaces, surface.table)];
        let version = proxiima_core::owner_inverse::series_column(&surface);
        for row in rows {
            let rank = version
                .and_then(|column| row.get(column)?.as_str()?.parse::<Uuid>().ok())
                .and_then(|t| import.replay_rank(t));
            ordered.push(((at, rank, ordered.len()), surface.table, row));
        }
    }
    ordered.sort_by_key(|(place, _, _)| *place);
    let mut runs: Vec<Write> = Vec::new();
    for (_, table, row) in ordered {
        match runs.last_mut() {
            Some((last, rows)) if last.as_str() == table => rows.push(row),
            _ => runs.push((PgIdent::table(table)?, vec![row])),
        }
    }
    Ok(Ok(runs))
}

/// The node a table's rows are ordered in: one for every series table, whose
/// versions are interleaved, and one for each other table.
fn node(surfaces: &OwnerSurfaces, table: &str) -> String {
    if surfaces
        .surface(table)
        .is_some_and(|surface| proxiima_core::owner_inverse::series_column(&surface).is_some())
    {
        String::new()
    } else {
        table.to_owned()
    }
}

/// Each node's level: after every node its foreign keys name.
fn table_levels(
    surfaces: &OwnerSurfaces,
    names: &[&'static str],
    keys: &[ForeignKey],
) -> Result<BTreeMap<String, usize>, StorageError> {
    let mut parents: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for key in keys {
        parents.entry(&key.child).or_default().insert(&key.parent);
    }
    let mut level: BTreeMap<String, usize> = BTreeMap::new();
    let mut pending = names
        .iter()
        .map(|table| node(surfaces, table))
        .collect::<BTreeSet<_>>();
    let mut depth = 0;
    while !pending.is_empty() {
        let ready = pending
            .iter()
            .filter(|candidate| {
                names
                    .iter()
                    .filter(|table| node(surfaces, table) == **candidate)
                    .flat_map(|table| parents.get(*table).into_iter().flatten())
                    .map(|parent| node(surfaces, parent))
                    .all(|parent| parent == **candidate || !pending.contains(&parent))
            })
            .cloned()
            .collect::<Vec<_>>();
        if ready.is_empty() {
            return Err(StorageError::Internal(
                "the import's tables have a foreign-key cycle".into(),
            ));
        }
        for candidate in ready {
            pending.remove(&candidate);
            level.insert(candidate, depth);
        }
        depth += 1;
    }
    Ok(level)
}

/// Every placed object stays: under its key lock, taken after the owner's
/// fence as every writer of the key takes it, the object store still holds
/// it, and the import's lease on it still runs, held under its row lock
/// until the receipts this transaction writes name the object. A debt
/// queued meanwhile, such as an erase's, makes the lease due and is refused
/// here, or waits for the commit, after which the drain keeps what a
/// receipt names (`Proxiima.ObjectMaintenance.purgeOrder`).
async fn objects_kept(
    tx: &mut Transaction<'static, Postgres>,
    objects: &PlacedObjects<'_>,
) -> Refusable<()> {
    let Some(lease) = objects.lease() else {
        return Ok(Ok(()));
    };
    let locators = objects.locators();
    let keys: Vec<String> = locators
        .iter()
        .map(|locator| locator.object_key().to_owned())
        .collect();
    crate::access::fences::lock_object_keys_tx(tx, &keys).await?;
    if let Some(locator) = objects.first_absent().await? {
        return Ok(Err(OwnerImportRefusal::ObjectAbsent {
            object_key: locator.object_key().to_owned(),
        }));
    }
    if let Some(object_key) =
        crate::access::upload_keys::first_unleased_key(tx, locators, lease).await?
    {
        return Ok(Err(OwnerImportRefusal::ObjectOwed { object_key }));
    }
    Ok(Ok(()))
}

/// `staged`'s rows read through the store's row contract: every column the
/// export carries present, none this store lacks, each value taken by its
/// column's type, the owner bound where the export omits it and the
/// generated columns left to the store.
async fn bound_rows(
    tx: &mut Transaction<'static, Postgres>,
    staged: &StagedSurface,
    owner: OwnerId,
) -> Refusable<Vec<Map<String, Value>>> {
    let surface = staged.surface();
    let table = || surface.table.to_owned();
    let columns = columns(tx, surface.table).await?;
    let carried: BTreeSet<&str> = match surface.export {
        ExportRule::Rows => columns
            .insertable
            .iter()
            .chain(&columns.generated)
            .map(String::as_str)
            .collect(),
        ExportRule::Allowlist(fields) => fields.iter().copied().collect(),
        ExportRule::Excluded { .. } | ExportRule::DerivedFrom { .. } => BTreeSet::new(),
    };
    let mut judged = Vec::with_capacity(staged.rows().len());
    for row in staged.rows() {
        if let Some(column) = carried.iter().find(|column| !row.contains_key(**column)) {
            return Ok(Err(OwnerImportRefusal::MissingColumn {
                table: table(),
                column: (*column).to_owned(),
            }));
        }
        if let Some(column) = row.keys().find(|column| {
            !columns.insertable.contains(*column) && !columns.generated.contains(*column)
        }) {
            return Ok(Err(OwnerImportRefusal::UnknownColumn {
                table: table(),
                column: column.clone(),
            }));
        }
        let mut row = row.clone();
        if let Some(column) = surface.owner_column
            && !carried.contains(column)
        {
            row.insert(
                column.to_owned(),
                Value::String(owner.into_inner().to_string()),
            );
        }
        judged.push(Value::Object(row));
    }
    // Every value, generated ones included, through the table's contract.
    let fault: Option<(i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT row_index, column_name, rule_name
           FROM proxiima_core.import_row_fault($1::regclass, $2)",
    )
    .bind(surface.table)
    .bind(Value::Array(judged.clone()))
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?;
    match fault {
        Some((_, _, Some(rule))) => {
            return Ok(Err(OwnerImportRefusal::BrokenRule {
                table: table(),
                rule,
            }));
        }
        Some((_, column, None)) => {
            return Ok(Err(OwnerImportRefusal::BadValue {
                table: table(),
                column: column.unwrap_or_default(),
            }));
        }
        None => {}
    }
    // A generated column is the store's to compute from the rest.
    let rows = judged
        .into_iter()
        .filter_map(|row| match row {
            Value::Object(mut row) => {
                row.retain(|column, _| !columns.generated.contains(column));
                Some(row)
            }
            _ => None,
        })
        .collect();
    Ok(Ok(rows))
}

/// One head row per series of `staged`, at its newest live version, or its
/// newest version when every one is forgotten
/// (`Proxiima.ForgetRestore.repairHead`), carrying the head's columns.
fn series_heads(
    head: &Surface,
    staged: &StagedSurface,
    columns: &BTreeSet<String>,
) -> Vec<Map<String, Value>> {
    let Some(version) = proxiima_core::owner_inverse::series_column(staged.surface()) else {
        return Vec::new();
    };
    let key = head.key.columns();
    // Per series key, the newest row so far: whether it is live, its `t`.
    let mut heads: BTreeMap<Vec<String>, Newest<'_>> = BTreeMap::new();
    for row in staged.rows() {
        let Some(t) = row
            .get(version)
            .and_then(Value::as_str)
            .and_then(|t| t.parse::<Uuid>().ok())
        else {
            continue;
        };
        let live = row.get(FORGOTTEN_COLUMN).is_none_or(Value::is_null);
        let id = key
            .iter()
            .map(|column| row.get(*column).map(Value::to_string).unwrap_or_default())
            .collect::<Vec<_>>();
        let candidate = (live, t, row);
        heads
            .entry(id)
            .and_modify(|current| {
                if (candidate.0, candidate.1) > (current.0, current.1) {
                    *current = candidate;
                }
            })
            .or_insert(candidate);
    }
    heads
        .into_values()
        .map(|(_, _, row)| {
            row.iter()
                .filter(|(column, _)| columns.contains(*column))
                .map(|(column, value)| (column.clone(), value.clone()))
                .collect()
        })
        .collect()
}

/// Insert one run of rows into `table` in their order, or name the row the
/// database refused.
async fn insert_rows(
    tx: &mut Transaction<'static, Postgres>,
    table: &PgIdent,
    rows: &[Map<String, Value>],
) -> Refusable<u64> {
    let mut columns = rows
        .iter()
        .flat_map(|row| row.keys().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|column| PgIdent::column(&column))
        .collect::<Result<Vec<_>, _>>()?;
    columns.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    let mut sql = SqlText::new("INSERT INTO ");
    sql.push_ident(table).push(" (");
    for (index, column) in columns.iter().enumerate() {
        if index > 0 {
            sql.push(", ");
        }
        sql.push_ident(column);
    }
    sql.push(") SELECT ");
    for (index, column) in columns.iter().enumerate() {
        if index > 0 {
            sql.push(", ");
        }
        sql.push("r.").push_ident(column);
    }
    sql.push(" FROM jsonb_populate_recordset(NULL::")
        .push_ident(table)
        .push(", $1) WITH ORDINALITY AS r ORDER BY r.ordinality");
    let rows = Value::Array(rows.iter().cloned().map(Value::Object).collect());
    match sqlx::query(sql).bind(rows).execute(tx.as_mut()).await {
        Ok(done) => Ok(Ok(done.rows_affected())),
        Err(e) => match crate::error::import_row_refusal(&e, table.as_str()) {
            Some(refusal) => Ok(Err(refusal)),
            None => Err(map_err(e)),
        },
    }
}

/// The pins the staged rows project, as the export projects them, must be
/// the stream's, before any row is written.
async fn staged_pins_agree(
    tx: &mut Transaction<'static, Postgres>,
    import: &OwnerImport,
    surfaces: &OwnerSurfaces,
    tables: &[(Surface, Vec<Map<String, Value>>)],
) -> Refusable<()> {
    let staged =
        |table: &str| Value::Array(rows_of(tables, table).cloned().map(Value::Object).collect());
    let mut projected = BTreeSet::new();
    for (source_t, target_t, kind) in
        crate::verbs::owner_export::staged_pins(tx, surfaces, staged).await?
    {
        let Some(kind) = OwnerExportPinKind::from_label(&kind) else {
            return Err(StorageError::Internal(format!(
                "owner import projected an unknown pin kind {kind:?}"
            )));
        };
        projected.insert((source_t, target_t, kind));
    }
    let streamed = import
        .pins()
        .iter()
        .map(|pin| (pin.source_t, pin.target_t, pin.kind))
        .collect::<BTreeSet<_>>();
    if projected != streamed || streamed.len() != import.pins().len() {
        return Ok(Err(OwnerImportRefusal::PinsDisagree));
    }
    Ok(Ok(()))
}
