use std::collections::{BTreeMap, BTreeSet};

use proxiima_core::owner_inverse::{
    ExportAuthorization, OwnerExportHeader, OwnerExportPin, OwnerExportPinKind, OwnerExportRecord,
    OwnerExportTrailer, OwnerSurfaces,
};
use proxiima_core::spiice::{ExportRule, KeyShape, Surface};
use proxiima_core::{StorageError, TryStreamExt as _};
use serde_json::Value;
use tokio::io::{AsyncWrite, AsyncWriteExt as _};

use crate::error::map_err;
use crate::ports::HostStateExportSink;
use proxiima_core::{PgIdent, SqlText};
use sqlx::{Postgres, Transaction};

/// The trailer key the pin count is reported under.
const EDGES: &str = "edges";

/// Stream one owner's export as JSON Lines into `sink`.
///
/// Every surface the contract declares exportable is read through a cursor
/// in one read-only snapshot and written row by row, so memory stays flat
/// whatever the owner's size: a header, every exportable surface's rows in
/// its declared key order (or its empty marker), the pins projected from
/// the same snapshot, and — only once the snapshot committed — the trailer.
///
/// The statements are generated from the declaration, so a surface is in
/// the stream iff it declares `Rows` or `Allowlist`, with exactly the fields
/// it names, ordered by the key it names.
pub async fn export_owner(
    platform: &crate::PgPlatformScope,
    store_number: u16,
    auth: &ExportAuthorization,
    surfaces: &OwnerSurfaces,
    lifecycle: Option<crate::RegisteredHostStateLifecycle>,
    sink: &mut (dyn AsyncWrite + Send + Unpin),
) -> Result<OwnerExportTrailer, StorageError> {
    validate_lifecycle_dispatch(surfaces, lifecycle.as_ref())?;
    // Forgotten rows keep their mark. The snapshot reads no object bytes.
    let mut tx = platform.begin_export_snapshot().await?;
    let owner = auth.audit().owner();
    let header = OwnerExportHeader {
        operation_id: auth.audit().operation_id(),
        target: auth.audit().target().clone(),
        owner,
        store_number,
        derived_requester: auth.audit().derived_requester(),
        derived_auth_path: format!("{:?}", auth.audit().derived_auth_path()),
        exported_at: auth.audit().requested_at(),
    };
    write_record(sink, &OwnerExportRecord::Header(header)).await?;

    let owner_id = owner.into_inner();
    let mut counts = BTreeMap::new();
    for surface in surfaces.generic_surfaces() {
        if !surface.export.carries_rows() {
            continue;
        }
        let primary_key = primary_key_columns(&mut tx, surface.table).await?;
        let Some(sql) = export_statement(surface, &primary_key)? else {
            continue;
        };
        let mut rows = sqlx::query_scalar::<_, Value>(sql)
            .bind(owner_id)
            .fetch(&mut *tx);
        let mut row_count = 0;
        while let Some(row) = rows.try_next().await.map_err(map_err)? {
            let record = OwnerExportRecord::Row {
                table: surface.table.to_owned(),
                row,
            };
            write_record(sink, &record).await?;
            row_count += 1;
        }
        drop(rows);
        if row_count == 0 {
            let record = OwnerExportRecord::EmptySurface {
                table: surface.table.to_owned(),
            };
            write_record(sink, &record).await?;
        }
        counts.insert(surface.table.to_owned(), row_count);
    }

    counts.extend(
        invoke_host_lifecycle_export(&mut tx, surfaces, owner, lifecycle.as_ref(), sink).await?,
    );
    let expected_tables = surfaces
        .surfaces()
        .iter()
        .filter(|surface| surface.export.carries_rows())
        .map(|surface| surface.table)
        .collect::<BTreeSet<_>>();
    if !counts
        .keys()
        .map(String::as_str)
        .eq(expected_tables.iter().copied())
    {
        return Err(StorageError::Internal(
            "owner export did not stream the exact included declared surface set".into(),
        ));
    }

    // Pins come from the same snapshot as the exported rows.
    let mut edge_count = 0;
    if let Some(sql) = pin_projection_statement(surfaces, PinsOf::Owner)? {
        let mut pins = sqlx::query_as::<_, (uuid::Uuid, uuid::Uuid, String)>(sql)
            .bind(owner_id)
            .fetch(&mut *tx);
        while let Some((source_t, target_t, kind)) = pins.try_next().await.map_err(map_err)? {
            let Some(kind) = OwnerExportPinKind::from_label(&kind) else {
                return Err(StorageError::Internal(format!(
                    "owner export projected an unknown pin kind {kind:?}"
                )));
            };
            let pin = OwnerExportPin {
                source_t,
                target_t,
                kind,
            };
            write_record(sink, &OwnerExportRecord::Pin(pin)).await?;
            edge_count += 1;
        }
    }
    counts.insert(EDGES.to_owned(), edge_count);

    // The trailer follows the commit, so a failed commit leaves a cut stream.
    tx.commit().await.map_err(map_err)?;
    let trailer = OwnerExportTrailer { counts };
    write_record(sink, &OwnerExportRecord::Trailer(trailer.clone())).await?;
    sink.flush().await.map_err(|err| sink_failed(&err))?;
    Ok(trailer)
}

/// Encode one record as a JSON line and write it to the export stream.
pub(crate) async fn write_record(
    sink: &mut (dyn AsyncWrite + Send + Unpin),
    record: &OwnerExportRecord,
) -> Result<(), StorageError> {
    let line = record
        .to_jsonl_line()
        .map_err(|err| StorageError::Internal(format!("owner export record is not JSON: {err}")))?;
    sink.write_all(&line).await.map_err(|err| sink_failed(&err))
}

fn sink_failed(err: &std::io::Error) -> StorageError {
    StorageError::Internal(format!("owner export sink write failed: {err}"))
}

fn validate_lifecycle_dispatch(
    surfaces: &OwnerSurfaces,
    lifecycle: Option<&crate::RegisteredHostStateLifecycle>,
) -> Result<(), StorageError> {
    let expected = surfaces
        .host_lifecycle_surfaces()
        .iter()
        .map(|policy| policy.table)
        .collect::<BTreeSet<_>>();
    let Some(lifecycle) = lifecycle else {
        return if expected.is_empty() {
            Ok(())
        } else {
            Err(StorageError::Internal(
                "managed host lifecycle surface has no registered callback; refusing export".into(),
            ))
        };
    };
    let declared = lifecycle
        .descriptor
        .tables()
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    if expected.is_empty()
        || lifecycle.descriptor.tables().len() != declared.len()
        || declared != expected
    {
        return Err(StorageError::Internal(
            "registered host lifecycle descriptor does not exactly match export surfaces".into(),
        ));
    }
    Ok(())
}

/// Run the host lifecycle callback in the export snapshot, streaming into
/// the same sink, and return the row count of each table it streamed.
async fn invoke_host_lifecycle_export(
    tx: &mut Transaction<'_, Postgres>,
    surfaces: &OwnerSurfaces,
    owner: proxiima_core::OwnerId,
    lifecycle: Option<&crate::RegisteredHostStateLifecycle>,
    sink: &mut (dyn AsyncWrite + Send + Unpin),
) -> Result<BTreeMap<String, usize>, StorageError> {
    validate_lifecycle_dispatch(surfaces, lifecycle)?;
    let Some(lifecycle) = lifecycle else {
        return Ok(BTreeMap::new());
    };
    let included_tables = surfaces
        .host_lifecycle_surfaces()
        .iter()
        .filter(|policy| policy.owner_export.carries_rows())
        .map(|policy| policy.table)
        .collect::<Vec<_>>();
    let mut host_sink = HostStateExportSink::new(
        sink,
        surfaces
            .host_lifecycle_surfaces()
            .iter()
            .map(|policy| (policy.table, policy.owner_export)),
    );
    // The lifecycle callback runs in the read-only export snapshot. Erase uses its authorized write transaction.
    let receipt = lifecycle
        .port
        .export(
            tx,
            proxiima_core::storage_ports::HostStateExportRequest::new(
                lifecycle.descriptor.participant_id(),
                owner,
                included_tables.clone(),
            ),
            &mut host_sink,
        )
        .await?;
    // Any sink write or row-validation failure latched during the callback
    // poisons completion even if the callback discarded the error.
    host_sink.check_clean()?;
    // The receipt names this participant and owner and lists each included table once.
    if receipt.participant != lifecycle.descriptor.participant_id() || receipt.owner != owner {
        return Err(StorageError::Internal(
            "host lifecycle export receipt has a foreign participant or owner".into(),
        ));
    }
    let expected = included_tables.iter().copied().collect::<BTreeSet<_>>();
    let received = receipt.tables.iter().copied().collect::<BTreeSet<_>>();
    if received.len() != receipt.tables.len() {
        return Err(StorageError::Internal(
            "host lifecycle export receipt contains a duplicate table".into(),
        ));
    }
    if received != expected {
        return Err(StorageError::Internal(
            "host lifecycle export receipt does not contain the exact included table set".into(),
        ));
    }
    // Duplicates cannot finish: the sink refuses a table begun twice.
    let finished = host_sink
        .finished_tables()
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    if finished != expected {
        return Err(StorageError::Internal(
            "host lifecycle export did not stream the exact included table set".into(),
        ));
    }
    Ok(host_sink.into_counts())
}

/// The statement one surface's declaration earns it, or `None` when the
/// surface declares itself out of the bundle.
///
/// Synthetic test surfaces may reach the missing-owner error that freeze
/// rules out under `Proxiima.Payloads.exportOwner`.
fn export_statement(
    surface: &Surface,
    primary_key: &[String],
) -> Result<Option<SqlText>, StorageError> {
    // `Proxiima.Payloads.exportProjection`.
    let projection = match surface.export {
        ExportRule::Excluded { .. } | ExportRule::DerivedFrom { .. } => return Ok(None),
        // The surface is aliased `s`, never `t`. With a single range table
        // in scope Postgres resolves a bare `t` in `to_jsonb(t)` to *the
        // column*, exporting a JSON string holding the uuid where the whole
        // row belongs — silent data loss in a portability bundle — and with
        // a joined base table that also has a `t` it raises `column
        // reference "t" is ambiguous`.
        ExportRule::Rows => SqlText::new("to_jsonb(s)"),
        // An explicit field allowlist: the table is an unsupported
        // persistence detail, the bundle is a supported serialized contract,
        // and a storage-only column added later must not leak into it merely
        // because the table changed. `jsonb_build_object` normalizes key
        // order exactly as `to_jsonb` does, so an allowlist naming every
        // column is byte-identical to the row.
        ExportRule::Allowlist(fields) => {
            let mut sql = SqlText::new("jsonb_build_object(");
            for (i, field) in fields.iter().enumerate() {
                let column = PgIdent::column(field)?;
                if i > 0 {
                    sql.push(", ");
                }
                sql.push("'")
                    .push_ident(&column)
                    .push("', s.")
                    .push_ident(&column);
            }
            sql.push(")");
            sql
        }
    };
    let table = PgIdent::table(surface.table)?;
    let order = order_by(surface, primary_key)?;
    // The owner is matched with `=`, never `IS NOT DISTINCT FROM`: the two
    // agree here, and only `=` is indexable (#490). `$1` is bound from an
    // `OwnerId`, so it is never NULL, and every owner column the filter
    // reads is NOT NULL — a surface's declared `owner_column` and the key's
    // home table's `owner_id` alike (`owner_export_reaches_its_owner_through_an_index`
    // checks the catalog for every exported surface). `IS NOT DISTINCT FROM` made the
    // planner read every owner's rows and filter them, so one small
    // owner's export cost grew with the whole store.
    // `Proxiima.Payloads.exportOwner` `Proxiima.Payloads.pinnedInverse`.
    let sql = if let Some(owner_column) = surface.owner_column {
        // `s.{owner}` is the surface's OWN owner column as it declares it.
        // The branch below joins to the key's home table instead, and
        // `base.owner_id` there is `proxiima_core.memory`'s own column,
        // which is fixed.
        let owner = PgIdent::column(owner_column)?;
        let mut sql = SqlText::new("SELECT ");
        sql.push_text(&projection)
            .push("\n               FROM ")
            .push_ident(&table)
            .push(" s\n              WHERE s.")
            .push_ident(&owner)
            .push(" = $1\n              ORDER BY ")
            .push_text(&order);
        sql
    } else {
        let Some((base_table, base_column, key_column)) = surface.key.home() else {
            return Err(StorageError::Internal(format!(
                "{} declares no owner column and a key with no home table, so no \
                 export statement can reach its owner",
                surface.table
            )));
        };
        // A forgotten memory keeps its row (#488), so the home table alone
        // reaches the rows forget keeps. Derived from the declaration (see
        // `KeyShape::home`), never from a table name.
        // A memory home is read through the view that keeps forgotten rows.
        let base = if matches!(surface.key, KeyShape::MemoryT { .. }) {
            PgIdent::table("proxiima_core.memory_including_forgotten")?
        } else {
            PgIdent::table(base_table)?
        };
        let base_column = PgIdent::column(base_column)?;
        let key_column = PgIdent::column(key_column)?;
        let mut sql = SqlText::new("SELECT ");
        sql.push_text(&projection)
            .push("\n               FROM ")
            .push_ident(&table)
            .push(" s\n               JOIN ")
            .push_ident(&base)
            .push(" base\n                 ON base.")
            .push_ident(&base_column)
            .push(" = s.")
            .push_ident(&key_column)
            .push("\n              WHERE base.owner_id = $1\n              ORDER BY ")
            .push_text(&order);
        sql
    };
    Ok(Some(sql))
}

/// The statement [`export_owner`] runs for `surface`, given the
/// table's primary-key columns in index order.
///
/// It is [`export_statement`] itself, so a plan test of this text is a plan
/// test of the export (#490).
///
/// # Errors
///
/// As the export: an exportable surface that reaches no owner, or one with
/// no primary key.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub fn export_statement_sql_for_tests(
    surface: &Surface,
    primary_key: &[String],
) -> Result<Option<SqlText>, StorageError> {
    export_statement(surface, primary_key)
}

/// Row order is part of the bundle's bytes, so it is TOTAL: the declared
/// key first, then the table's remaining primary-key columns in index order.
///
/// A declared key need not be unique. It is what the erase and transfer
/// select by (`ingest_keys` on `t`, `memory_external_origin` on `t`), and one
/// memory may hold several such rows. Ordering by the key alone would leave
/// their byte order to whatever the executor returns; the primary key breaks
/// every tie, so the bundle is a function of the rows (#478). The columns
/// come from the catalog (`primary_key_columns`), never from a table name.
///
/// A surface with no primary key has no total order to offer and is refused
/// rather than exported in an order nobody chose.
// `Proxiima.ErasureExport.exportRowOrder`.
fn order_by(surface: &Surface, primary_key: &[String]) -> Result<SqlText, StorageError> {
    if primary_key.is_empty() {
        return Err(StorageError::Internal(format!(
            "{} has no primary key, so its export order would not be total",
            surface.table
        )));
    }
    let key = surface.key.columns();
    let mut order = SqlText::new("");
    let tiebreak = primary_key
        .iter()
        .map(String::as_str)
        .filter(|column| !key.contains(column));
    for column in key.iter().copied().chain(tiebreak) {
        if !order.as_str().is_empty() {
            order.push(", ");
        }
        order.push("s.").push_ident(&PgIdent::column(column)?);
    }
    Ok(order)
}

/// The table's primary-key columns in index order, read from the catalog.
async fn primary_key_columns(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    table: &str,
) -> Result<Vec<String>, StorageError> {
    sqlx::query_scalar(
        "SELECT a.attname::text
           FROM pg_index i
          CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord)
           JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
          WHERE i.indrelid = $1::regclass
            AND i.indisprimary
          ORDER BY k.ord",
    )
    .bind(table)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_err)
}

/// The memory array columns that carry pins, each with the pin kind it
/// projects.
const MEMORY_PIN_ARRAYS: &[(&str, OwnerExportPinKind)] = &[
    ("origins", OwnerExportPinKind::Origin),
    ("refs", OwnerExportPinKind::Reference),
    ("goal_refs", OwnerExportPinKind::Reference),
    ("guided_by", OwnerExportPinKind::Reference),
    ("reads", OwnerExportPinKind::Read),
];

/// The memory scalar column that carries a pin.
const MEMORY_PIN_SCALAR: (&str, OwnerExportPinKind) =
    ("forked_from", OwnerExportPinKind::Reference);

/// The goal array columns that carry pins, the edges a goal's surroundings
/// read.
const GOAL_PIN_ARRAYS: &[(&str, OwnerExportPinKind)] = &[
    ("motivated_by", OwnerExportPinKind::Reference),
    ("dependency_t", OwnerExportPinKind::Reference),
    ("evidence_t", OwnerExportPinKind::Read),
];

/// The goal scalar columns that carry pins, the facts a goal's lifecycle
/// names.
const GOAL_PIN_SCALARS: &[(&str, OwnerExportPinKind)] = &[
    ("close_fact_t", OwnerExportPinKind::Reference),
    ("assignment_t", OwnerExportPinKind::Reference),
    ("write_act_t", OwnerExportPinKind::Reference),
];

/// The series references no foreign key holds and no pin carries: a column
/// naming another series of the same table by its handle, or an array of
/// such handles.
pub(crate) const SERIES_REFERENCES: &[(&str, &str)] = &[
    ("proxiima_core.goal", "parent_handle"),
    crate::verbs::goal_write::prerequisites::PREREQUISITE_COLUMN,
    // `Proxiima.Goals.followRevision`.
    ("proxiima_core.goal", "follows_handle"),
];

/// Which pins a pin statement selects, by its one parameter.
#[derive(Clone, Copy)]
pub(crate) enum PinsOf {
    /// The pins of the owner `$1`'s rows.
    Owner,
    /// The pins of any owner's rows whose target is among `$1`.
    TargetAmong,
    /// The pins of rows not yet written: memory rows as the JSON array `$1`,
    /// goal rows as `$2`, each read through its table's row type. Both are
    /// bound whichever arms the statement has.
    Staged,
}

/// The relation an arm reads `table`'s rows from under `of`.
fn pin_source(table: &'static str, of: PinsOf) -> Result<SqlText, StorageError> {
    let (row_type, rows) = match table {
        "proxiima_core.memory_including_forgotten" => ("proxiima_core.memory", "memory_rows"),
        _ => (table, "goal_rows"),
    };
    let mut source = SqlText::new("");
    match of {
        PinsOf::Owner | PinsOf::TargetAmong => {
            source.push_ident(&PgIdent::table(table)?);
        }
        PinsOf::Staged => {
            source
                .push("jsonb_populate_recordset(NULL::")
                .push_ident(&PgIdent::table(row_type)?)
                .push(", (SELECT ")
                .push(rows)
                .push(" FROM staged))");
        }
    }
    Ok(source)
}

/// Whether the owner export carries `column` of `surface`.
fn exports_column(surface: &Surface, column: &str) -> bool {
    match surface.export {
        ExportRule::Rows => true,
        ExportRule::Allowlist(fields) => fields.contains(&column),
        ExportRule::Excluded { .. } | ExportRule::DerivedFrom { .. } => false,
    }
}

/// The statement projecting one owner's pins, or `None` when the export
/// carries no pin column.
///
/// A pin is projected from a column only when the export carries that
/// column and the row's `t`, so the pins describe exactly the rows the
/// stream holds. Memory is read through the view that keeps forgotten rows,
/// whose pins stay with them. `UNION` removes a pin two columns declare,
/// and the order is total over `(source_t, target_t, kind)`.
pub(crate) fn pin_projection_statement(
    surfaces: &OwnerSurfaces,
    of: PinsOf,
) -> Result<Option<SqlText>, StorageError> {
    let declared = |table: &str| {
        surfaces
            .surfaces()
            .iter()
            .find(|surface| surface.table == table)
            .filter(|surface| surface.export.carries_rows() && exports_column(surface, "t"))
    };
    let mut arms: Vec<SqlText> = Vec::new();
    if let Some(memory) = declared("proxiima_core.memory") {
        for (column, kind) in MEMORY_PIN_ARRAYS {
            if exports_column(memory, column) {
                arms.push(array_pin_arm(
                    "proxiima_core.memory_including_forgotten",
                    column,
                    *kind,
                    of,
                )?);
            }
        }
        let (column, kind) = MEMORY_PIN_SCALAR;
        if exports_column(memory, column) {
            arms.push(scalar_pin_arm(
                "proxiima_core.memory_including_forgotten",
                column,
                kind,
                of,
            )?);
        }
    }
    if let Some(goal) = declared("proxiima_core.goal") {
        for (column, kind) in GOAL_PIN_ARRAYS {
            if exports_column(goal, column) {
                arms.push(array_pin_arm("proxiima_core.goal", column, *kind, of)?);
            }
        }
        for (column, kind) in GOAL_PIN_SCALARS {
            if exports_column(goal, column) {
                arms.push(scalar_pin_arm("proxiima_core.goal", column, *kind, of)?);
            }
        }
    }
    if arms.is_empty() {
        return Ok(None);
    }
    let mut sql = SqlText::new(match of {
        PinsOf::Staged => "WITH staged(memory_rows, goal_rows) AS (SELECT $1::jsonb, $2::jsonb)\n",
        PinsOf::Owner | PinsOf::TargetAmong => "",
    });
    sql.push("SELECT source_t, target_t, kind\n  FROM (");
    if arms.len() == 1 {
        // `UNION` deduplicates multi-arm queries; deduplicate a single arm in
        // a subquery so the outer `ORDER BY` collation expressions stay valid
        // under Postgres's `SELECT DISTINCT` rules.
        sql.push("SELECT DISTINCT source_t, target_t, kind\n          FROM (")
            .push_text(&arms[0])
            .push(") single_arm");
    } else {
        for (i, arm) in arms.iter().enumerate() {
            if i > 0 {
                sql.push("\n        UNION\n        ");
            }
            sql.push_text(arm);
        }
    }
    // Byte order, whatever the database collation: the order is part of the
    // stream's bytes.
    sql.push(
        ") pins\n ORDER BY source_t::text COLLATE \"C\", target_t::text COLLATE \"C\", kind COLLATE \"C\"",
    );
    Ok(Some(sql))
}

/// The pins rows not yet written project, as the export projects written
/// ones: `rows` gives each pin table's staged rows as a JSON array.
pub(crate) async fn staged_pins(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    surfaces: &OwnerSurfaces,
    rows: impl Fn(&'static str) -> serde_json::Value,
) -> Result<Vec<(uuid::Uuid, uuid::Uuid, String)>, StorageError> {
    let Some(sql) = pin_projection_statement(surfaces, PinsOf::Staged)? else {
        return Ok(Vec::new());
    };
    sqlx::query_as(sql)
        .bind(rows("proxiima_core.memory"))
        .bind(rows("proxiima_core.goal"))
        .fetch_all(tx.as_mut())
        .await
        .map_err(map_err)
}

/// One `UNION` arm: every non-null element of `column` on the rows of
/// `table` that `of` selects, as a pin of `kind` from the row's `t`.
fn array_pin_arm(
    table: &'static str,
    column: &str,
    kind: OwnerExportPinKind,
    of: PinsOf,
) -> Result<SqlText, StorageError> {
    let source = pin_source(table, of)?;
    let column = PgIdent::column(column)?;
    let mut arm = SqlText::new("SELECT r.t AS source_t, pin AS target_t, '");
    arm.push(kind.as_label())
        .push("'::text AS kind\n                  FROM ")
        .push_text(&source)
        .push(" r\n                 CROSS JOIN LATERAL unnest(r.")
        .push_ident(&column)
        .push(") AS pin\n                 WHERE ")
        .push(match of {
            PinsOf::Owner => "r.owner_id = $1 AND pin IS NOT NULL",
            PinsOf::TargetAmong => "pin = ANY($1)",
            PinsOf::Staged => "pin IS NOT NULL",
        });
    Ok(arm)
}

/// One `UNION` arm: `column` on the rows of `table` that `of` selects, where
/// it is set, as a pin of `kind` from the row's `t`.
fn scalar_pin_arm(
    table: &'static str,
    column: &str,
    kind: OwnerExportPinKind,
    of: PinsOf,
) -> Result<SqlText, StorageError> {
    let source = pin_source(table, of)?;
    let column = PgIdent::column(column)?;
    let mut arm = SqlText::new("SELECT r.t AS source_t, r.");
    arm.push_ident(&column)
        .push(" AS target_t, '")
        .push(kind.as_label())
        .push("'::text AS kind\n                  FROM ")
        .push_text(&source)
        .push(" r\n                 WHERE ");
    match of {
        PinsOf::Owner => arm
            .push("r.owner_id = $1 AND r.")
            .push_ident(&column)
            .push(" IS NOT NULL"),
        PinsOf::TargetAmong => arm.push("r.").push_ident(&column).push(" = ANY($1)"),
        PinsOf::Staged => arm.push("r.").push_ident(&column).push(" IS NOT NULL"),
    };
    Ok(arm)
}

#[cfg(test)]
mod tests {
    use super::{PinsOf, export_statement, pin_projection_statement};
    use proxiima_core::SPIICE_0;
    use proxiima_core::owner_inverse::OwnerSurfaces;
    use proxiima_core::spiice::{ExportRule, Surface};
    use serde_json::json;

    fn pk(columns: &[&str]) -> Vec<String> {
        columns.iter().map(|column| (*column).to_owned()).collect()
    }

    #[test]
    fn export_projection_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))
                .expect("valid ledger vectors");
        let rows = vectors["Proxiima.Payloads.exportProjection"]
            .as_array()
            .expect("export projection vectors");
        assert_eq!(rows.len(), 5);

        let mut ingest = surface("proxiima_core.ingest_keys");
        let primary_key = pk(&["owner_id", "source_id", "ingest_key"]);
        for row in rows {
            ingest.export = match row["in"][0].as_str() {
                Some("rows") => ExportRule::Rows,
                Some("allowlist") => ExportRule::Allowlist(&["ingest_key"]),
                Some("derivedFromCarried") => ExportRule::DerivedFrom {
                    source: "proxiima_core.memory",
                    why: "rebuilt from carried rows",
                },
                Some("unresolvedDerivation") => ExportRule::DerivedFrom {
                    source: "example.missing",
                    why: "source does not resolve",
                },
                Some("excluded") => ExportRule::Excluded {
                    why: "no direct rows",
                },
                _ => panic!("unrecognized export input: {row}"),
            };
            let sql = export_statement(&ingest, &primary_key).expect("generates");
            let expected_projection = match row["out"].as_str() {
                Some("allFields") => Some("SELECT to_jsonb(s)"),
                Some("declaredFields") => {
                    Some("SELECT jsonb_build_object('ingest_key', s.ingest_key)")
                }
                Some("noRows") => None,
                _ => panic!("unrecognized export projection: {row}"),
            };
            assert_eq!(
                sql.as_ref().and_then(|sql| sql.as_str().lines().next()),
                expected_projection,
                "{row}",
            );
        }
    }

    /// The declared key comes first; the rest of the primary key breaks its
    /// ties, so a non-unique key still gives a total order.
    #[test]
    fn export_order_is_the_key_then_the_rest_of_the_primary_key() {
        let ingest = surface("proxiima_core.ingest_keys");
        let sql = export_statement(&ingest, &pk(&["owner_id", "source_id", "ingest_key"]))
            .expect("generates")
            .expect("ingest keys are exported");
        let sql = sql.as_str();
        assert!(
            sql.contains("ORDER BY s.t, s.owner_id, s.source_id, s.ingest_key"),
            "{sql}"
        );
        assert!(
            export_statement(&ingest, &[]).is_err(),
            "a surface with no primary key has no total order and is refused"
        );
    }

    fn surface(table: &str) -> Surface {
        SPIICE_0
            .all_surfaces()
            .find(|surface| surface.table == table)
            .unwrap_or_else(|| panic!("spiice #0 declares {table}"))
    }

    fn spiice0_surfaces() -> OwnerSurfaces {
        OwnerSurfaces::for_registry(
            &proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests(),
        )
    }

    fn flat(sql: &str) -> String {
        sql.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Every pin column of memory and goal is one `UNION` arm, memory is
    /// read with its forgotten rows, and the order is total and byte-wise.
    #[test]
    fn pins_project_every_declared_pin_column_in_one_ordered_union() {
        let sql = pin_projection_statement(&spiice0_surfaces(), PinsOf::Owner)
            .expect("generates")
            .expect("spiice #0 exports memory and goal");
        let sql = flat(sql.as_str());
        for (column, kind) in [
            ("origins", "origin"),
            ("refs", "reference"),
            ("goal_refs", "reference"),
            ("guided_by", "reference"),
            ("reads", "read"),
        ] {
            assert!(
                sql.contains(&format!(
                    "SELECT r.t AS source_t, pin AS target_t, '{kind}'::text AS kind \
                     FROM proxiima_core.memory_including_forgotten r \
                     CROSS JOIN LATERAL unnest(r.{column}) AS pin \
                     WHERE r.owner_id = $1 AND pin IS NOT NULL"
                )),
                "{column}: {sql}"
            );
        }
        assert!(
            sql.contains(
                "SELECT r.t AS source_t, r.forked_from AS target_t, 'reference'::text AS kind \
                 FROM proxiima_core.memory_including_forgotten r \
                 WHERE r.owner_id = $1 AND r.forked_from IS NOT NULL"
            ),
            "{sql}"
        );
        assert!(
            sql.contains(
                "SELECT r.t AS source_t, pin AS target_t, 'reference'::text AS kind \
                 FROM proxiima_core.goal r CROSS JOIN LATERAL unnest(r.motivated_by) AS pin \
                 WHERE r.owner_id = $1 AND pin IS NOT NULL"
            ),
            "{sql}"
        );
        assert!(
            sql.contains(
                "SELECT r.t AS source_t, pin AS target_t, 'read'::text AS kind \
                 FROM proxiima_core.goal r CROSS JOIN LATERAL unnest(r.evidence_t) AS pin \
                 WHERE r.owner_id = $1 AND pin IS NOT NULL"
            ),
            "{sql}"
        );
        assert!(
            sql.contains(
                "SELECT r.t AS source_t, r.close_fact_t AS target_t, 'reference'::text AS kind \
                 FROM proxiima_core.goal r \
                 WHERE r.owner_id = $1 AND r.close_fact_t IS NOT NULL"
            ),
            "{sql}"
        );
        assert_eq!(sql.matches(" UNION ").count(), 11, "{sql}");
        assert!(!sql.contains("UNION ALL"), "duplicates collapse: {sql}");
        assert!(!sql.contains("FROM proxiima_core.memory r"), "{sql}");
        assert!(
            sql.starts_with("SELECT source_t, target_t, kind FROM (SELECT "),
            "{sql}"
        );
        assert!(
            sql.ends_with(
                ") pins ORDER BY source_t::text COLLATE \"C\", target_t::text COLLATE \"C\", \
                 kind COLLATE \"C\""
            ),
            "{sql}"
        );
    }

    /// A pin column the export does not carry projects no pins, and a
    /// memory surface without `t` or without rows projects none at all.
    #[test]
    fn pins_follow_the_export_allowlist() {
        let surfaces = spiice0_surfaces();
        let narrowed = |memory: ExportRule, goal: ExportRule| {
            let mut declared = surfaces.surfaces().to_vec();
            for surface in &mut declared {
                match surface.table {
                    "proxiima_core.memory" => surface.export = memory,
                    "proxiima_core.goal" => surface.export = goal,
                    _ => {}
                }
            }
            OwnerSurfaces::from_surfaces(declared)
        };

        let sql = pin_projection_statement(
            &narrowed(
                ExportRule::Allowlist(&["t", "refs"]),
                ExportRule::Allowlist(&["t"]),
            ),
            PinsOf::Owner,
        )
        .expect("generates")
        .expect("refs is carried");
        let sql = flat(sql.as_str());
        assert!(sql.contains("unnest(r.refs)"), "{sql}");
        for absent in [
            "origins",
            "goal_refs",
            "guided_by",
            "reads",
            "forked_from",
            "motivated_by",
        ] {
            assert!(!sql.contains(absent), "{absent}: {sql}");
        }
        assert!(!sql.contains("UNION"), "{sql}");
        assert!(
            sql.starts_with(
                "SELECT source_t, target_t, kind FROM (SELECT DISTINCT source_t, target_t, kind FROM ("
            ),
            "{sql}"
        );

        assert!(
            pin_projection_statement(
                &narrowed(
                    ExportRule::Allowlist(&["origins", "refs"]),
                    ExportRule::Excluded { why: "test" },
                ),
                PinsOf::Owner
            )
            .expect("generates")
            .is_none(),
            "without `t` no pin has a source"
        );
    }

    /// Every streamed line is one canonical JSON object: keys sorted at
    /// every depth, one trailing newline, and it parses back to its record.
    #[test]
    fn a_streamed_row_line_is_canonical_and_round_trips() {
        use proxiima_core::owner_inverse::{
            OwnerExportPin, OwnerExportPinKind, OwnerExportRecord, OwnerExportTrailer,
        };
        let records = [
            OwnerExportRecord::Row {
                table: "proxiima_core.memory".into(),
                row: json!({"t": "a", "origins": ["b"], "nested": {"z": 1, "a": null}}),
            },
            OwnerExportRecord::EmptySurface {
                table: "proxiima_core.sketch".into(),
            },
            OwnerExportRecord::Pin(OwnerExportPin {
                source_t: uuid::Uuid::from_u128(2),
                target_t: uuid::Uuid::from_u128(1),
                kind: OwnerExportPinKind::Read,
            }),
            OwnerExportRecord::Trailer(OwnerExportTrailer {
                counts: [
                    ("edges".to_owned(), 1),
                    ("proxiima_core.memory".to_owned(), 1),
                ]
                .into(),
            }),
        ];
        let mut stream = Vec::new();
        for record in &records {
            let line = record.to_jsonl_line().expect("encodes");
            assert_eq!(line.last(), Some(&b'\n'));
            assert_eq!(line.split(|byte| *byte == b'\n').count(), 2);
            stream.extend_from_slice(&line);
        }
        let text = String::from_utf8(stream.clone()).expect("UTF-8");
        let mut lines = text.lines();
        assert_eq!(
            lines.next(),
            Some(
                r#"{"record":"row","row":{"nested":{"a":null,"z":1},"origins":["b"],"t":"a"},"table":"proxiima_core.memory"}"#
            )
        );
        assert_eq!(
            lines.next(),
            Some(r#"{"record":"empty_surface","table":"proxiima_core.sketch"}"#)
        );
        let parsed = stream
            .split_inclusive(|byte| *byte == b'\n')
            .map(|line| serde_json::from_slice::<OwnerExportRecord>(line).expect("parses"))
            .collect::<Vec<_>>();
        assert_eq!(parsed, records);
    }

    /// Pinning the generated text is what keeps an allowlist an allowlist
    /// rather than a comment.
    #[test]
    fn an_allowlisted_surface_generates_exactly_its_declared_fields() {
        let sql = export_statement(&surface("proxiima_core.blob"), &pk(&["blob_id"]))
            .expect("generates")
            .expect("blob is exported");
        let sql = sql.as_str();
        assert!(
            sql.contains(
                "jsonb_build_object('blob_id', s.blob_id, 'schema_id', s.schema_id, \
                 'content_hash', s.content_hash)"
            ),
            "{sql}"
        );
        assert!(sql.contains("ORDER BY s.blob_id"), "{sql}");
    }

    /// A surface with a `None` `owner_column` claims it is reached through its
    /// key's owner, and the generated join is what makes the claim true.
    #[test]
    fn a_keyed_sidecar_reaches_the_owner_through_its_home_table() {
        let sql = export_statement(&surface("proxiima_core.agent_note_v1"), &pk(&["t"]))
            .expect("generates")
            .expect("the note sidecar is exported");
        let sql = sql.as_str();
        assert!(
            sql.contains("JOIN proxiima_core.memory_including_forgotten base"),
            "{sql}"
        );
        assert!(sql.contains("WHERE base.owner_id = $1"), "{sql}");
        assert!(sql.contains("to_jsonb(s)"), "{sql}");
    }

    /// Other-store origins stay with a forgotten memory's row, so the export
    /// finds their owner on `memory` alone (#478, #488).
    #[test]
    fn external_origins_reach_the_owner_through_the_memory_row() {
        let sql = export_statement(
            &surface("proxiima_core.memory_external_origin"),
            &pk(&["t", "memory"]),
        )
        .expect("generates")
        .expect("external origins are exported");
        let sql = sql.as_str();
        let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(
            flat,
            "SELECT to_jsonb(s) FROM proxiima_core.memory_external_origin s \
             JOIN proxiima_core.memory_including_forgotten base ON base.t = s.t \
             WHERE base.owner_id = $1 ORDER BY s.t, s.memory"
        );
    }

    /// `IS NOT DISTINCT FROM` is not indexable, so a generated owner filter
    /// spelled that way reads every owner's rows (#490).
    #[test]
    fn no_export_statement_filters_its_owner_with_is_not_distinct_from() {
        let mut generated = 0;
        for declared in SPIICE_0.all_surfaces() {
            let Some(sql) = export_statement(&declared, &pk(&["t"])).expect("generates") else {
                continue;
            };
            generated += 1;
            let sql = sql.as_str();
            assert!(
                !sql.contains("IS NOT DISTINCT FROM"),
                "{}: {sql}",
                declared.table
            );
            assert!(sql.contains(" = $1"), "{sql}");
        }
        assert!(generated > 1, "spiice #0 exports more than one surface");
    }

    #[test]
    fn a_surface_that_carries_no_rows_generates_nothing() {
        for table in [
            "proxiima_core.owners",
            "proxiima_core.memory_head",
            "proxiima_core.embeddings",
        ] {
            let declared = surface(table);
            assert!(!declared.export.carries_rows());
            assert!(
                export_statement(&declared, &[])
                    .expect("generates")
                    .is_none(),
                "{table} is Excluded or DerivedFrom and must emit no statement"
            );
        }
        // content and blob_uploads were declared gaps; #478 carries them.
        for table in ["proxiima_core.content", "proxiima_core.blob_uploads"] {
            assert!(
                matches!(surface(table).export, ExportRule::Allowlist(_)),
                "{table}"
            );
        }
    }

    /// The collision-safety rule, as a property of every generated
    /// statement.
    #[test]
    fn no_generated_statement_aliases_a_table_t() {
        for surface in SPIICE_0.all_surfaces() {
            let key = surface
                .key
                .columns()
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let Some(sql) = export_statement(&surface, &key).expect("generates") else {
                continue;
            };
            let sql = sql.as_str();
            assert!(
                !sql.contains(" t\n") && !sql.contains("to_jsonb(t)"),
                "{}: an alias of `t` makes to_jsonb resolve the COLUMN, not the row: {sql}",
                surface.table
            );
        }
    }
}
