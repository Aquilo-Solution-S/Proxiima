use std::num::NonZeroU16;

use sqlx::postgres::PgArguments;

use super::{
    MemoryId, PgIdent, PgMemoryPayload, Postgres, SidecarInsertPermit, SqlText, StorageError,
    Transaction,
};

/// Convert a byte slice into a fixed 32-byte array.
///
/// # Errors
///
/// Returns `StorageError::Internal` when the input is not exactly 32 bytes.
pub fn bytes32(bytes: &[u8], column: &str) -> Result<[u8; 32], StorageError> {
    <[u8; 32]>::try_from(bytes).map_err(|_| {
        StorageError::Internal(format!(
            "{column} must be exactly 32 bytes, got {}",
            bytes.len()
        ))
    })
}

/// Convert a signed SQL `integer` value into `u32`.
///
/// # Errors
///
/// Returns `StorageError::Internal` when the database value is negative.
pub fn int_to_u32(value: i32, column: &str) -> Result<u32, StorageError> {
    u32::try_from(value).map_err(|err| StorageError::Internal(format!("invalid {column}: {err}")))
}

/// Convert a signed SQL `bigint` value into `u64`.
///
/// # Errors
///
/// Returns `StorageError::Internal` when the database value is negative.
pub fn int_to_u64(value: i64, column: &str) -> Result<u64, StorageError> {
    u64::try_from(value).map_err(|err| StorageError::Internal(format!("invalid {column}: {err}")))
}

/// Build a memory sidecar insert statement.
///
/// `stamp_owner` stamps the row with the owner that WROTE it, read out of
/// `proxiima_core.memory` in the same statement — so the value is the acting
/// owner at write time and no caller can supply it. Both [`super::SidecarOwnerMode::Pinned`]
/// and [`super::SidecarOwnerMode::Follows`] pass `true` and share this SELECT
/// arm: Pinned rows then stay with that owner across transfer, while Follows
/// rows are later rehomed by the existing `TransferLeg::Rehomed` path.
///
/// # Errors
///
/// Returns `StorageError::Internal` when the table, key column, or payload
/// column identifiers are not valid Postgres identifiers.
pub fn memory_insert_sql(
    table: &str,
    key_column: &str,
    columns: &[(&str, Option<&str>)],
    stamp_owner: bool,
) -> Result<SqlText, StorageError> {
    if !stamp_owner {
        return memory_insert_rows_sql(table, key_column, columns, 1);
    }
    let table = PgIdent::table(table)?;
    let key_column = PgIdent::column(key_column)?;
    let columns = checked_columns(columns)?;
    let mut sql = SqlText::new("INSERT INTO ");
    sql.push_ident(&table)
        .push(" (")
        .push_ident(&key_column)
        .push(", owner_id");
    for (column, _) in &columns {
        sql.push(", ").push_ident(column);
    }
    sql.push(") SELECT $1, m.owner_id");
    push_values(&mut sql, &columns, 2)?;
    sql.push(" FROM proxiima_core.memory_including_forgotten m WHERE m.t = $1");
    Ok(sql)
}

/// The insert of `rows` memories' payloads, for a sidecar that stamps no
/// owner: each row binds its memory and then its columns.
fn memory_insert_rows_sql(
    table: &str,
    key_column: &str,
    columns: &[(&str, Option<&str>)],
    rows: usize,
) -> Result<SqlText, StorageError> {
    let table = PgIdent::table(table)?;
    let key_column = PgIdent::column(key_column)?;
    let columns = checked_columns(columns)?;
    let mut sql = SqlText::new("INSERT INTO ");
    sql.push_ident(&table).push(" (").push_ident(&key_column);
    for (column, _) in &columns {
        sql.push(", ").push_ident(column);
    }
    sql.push(") VALUES ");
    for row in 0..rows {
        let first = row * (columns.len() + 1) + 1;
        sql.push(if row == 0 { "(" } else { ", (" })
            .push_param(placeholder(first)?);
        push_values(&mut sql, &columns, first + 1)?;
        sql.push(")");
    }
    Ok(sql)
}

type CheckedColumn<'a> = (PgIdent, Option<&'a str>);

fn checked_columns<'a>(
    columns: &[(&str, Option<&'a str>)],
) -> Result<Vec<CheckedColumn<'a>>, StorageError> {
    columns
        .iter()
        .map(|(column, cast)| Ok((PgIdent::column(column)?, *cast)))
        .collect()
}

fn placeholder(index: usize) -> Result<NonZeroU16, StorageError> {
    u16::try_from(index)
        .ok()
        .and_then(NonZeroU16::new)
        .ok_or_else(|| StorageError::Internal("too many sidecar columns".into()))
}

/// `, $first, $first+1::type, …`: one placeholder per column.
fn push_values(
    sql: &mut SqlText,
    columns: &[CheckedColumn<'_>],
    first: usize,
) -> Result<(), StorageError> {
    for (index, (_, cast)) in columns.iter().enumerate() {
        sql.push(", ").push_param(placeholder(first + index)?);
        if let Some(pg_type) = cast {
            // The cast target is a (possibly schema-qualified) Postgres type
            // name supplied via `pg_sidecar_cast!`; validate it as an identifier
            // so a spiice author cannot splice arbitrary SQL through `$pg_type`.
            sql.push("::").push_ident(&PgIdent::table(pg_type)?);
        }
    }
    Ok(())
}

/// The statement [`insert_memory_sidecar_row`] hands its `bind` step: `$1`
/// is already bound, and each payload column takes the next placeholder.
pub type SidecarRowQuery = sqlx::query::Query<'static, Postgres, PgArguments>;

/// Insert one row of `P`'s memory sidecar, from a hand-written
/// [`PgMemorySidecar::insert_memory_sidecar`](super::PgMemorySidecar::insert_memory_sidecar).
///
/// The statement names `table`, `P::MEMORY_KEY_COLUMN` and `columns` as
/// checked identifiers, and binds the memory as `$1`. `bind` adds the payload
/// values in the order of `columns` (`$2`, `$3`, …); the optional cast of a
/// column is a type name, also checked as an identifier. When `P::OWNER`
/// stamps the owner (`Pinned`, `Follows`), the statement writes the owner of
/// the row's memory into `owner_id`, so no caller supplies it, and a memory
/// the transaction cannot see is refused instead of writing nothing. The
/// permit is the one the registry passed in: the row is written only where
/// the registry writes its search projection.
///
/// # Errors
///
/// `StorageError::Internal` for a name that is not a plain identifier,
/// `StorageError::ConstraintViolation` for an owner-stamping row whose
/// memory is absent, what `bind` returns, and the database's refusal.
pub async fn insert_memory_sidecar_row<P: PgMemoryPayload + ?Sized>(
    tx: &mut Transaction<'_, Postgres>,
    memory_id: MemoryId,
    _permit: SidecarInsertPermit,
    table: &str,
    columns: &[(&str, Option<&str>)],
    bind: impl FnOnce(SidecarRowQuery) -> Result<SidecarRowQuery, StorageError>,
) -> Result<(), StorageError> {
    let stamp_owner = P::OWNER.stamps_owner_at_insert();
    let sql = memory_insert_sql(table, P::MEMORY_KEY_COLUMN, columns, stamp_owner)?;
    let result = bind(sqlx::query(sql).bind(memory_id.into_inner()))?
        .execute(tx.as_mut())
        .await
        .map_err(crate::error::map_err)?;
    // A stamping insert reads the owner out of the memory row, so a missing
    // memory writes nothing instead of tripping the foreign key. Refuse
    // rather than lose the row.
    if stamp_owner && result.rows_affected() != 1 {
        return Err(StorageError::ConstraintViolation(format!(
            "owner-stamping sidecar {table} has no Memory row to take its owner from"
        )));
    }
    Ok(())
}

/// Insert the rows of several memories: [`insert_memory_sidecar_row`] for
/// each of `rows`, in one statement unless `P` stamps the owner, which reads
/// each row's memory. `pg_sidecar!` calls it.
///
/// # Errors
///
/// As [`insert_memory_sidecar_row`].
pub async fn insert_memory_sidecar_rows<P: PgMemoryPayload>(
    tx: &mut Transaction<'_, Postgres>,
    rows: &[(MemoryId, &P)],
    permit: SidecarInsertPermit,
    table: &str,
    columns: &[(&str, Option<&str>)],
    bind: impl Fn(SidecarRowQuery, &P) -> Result<SidecarRowQuery, StorageError>,
) -> Result<(), StorageError> {
    if P::OWNER.stamps_owner_at_insert() {
        for (memory_id, row) in rows {
            insert_memory_sidecar_row::<P>(tx, *memory_id, permit, table, columns, |query| {
                bind(query, row)
            })
            .await?;
        }
        return Ok(());
    }
    for rows in rows.chunks(usize::from(u16::MAX) / (columns.len() + 1)) {
        let sql = memory_insert_rows_sql(table, P::MEMORY_KEY_COLUMN, columns, rows.len())?;
        // The text follows the number of rows, so only the one-row statement
        // is worth a place in the connection's statement cache.
        let mut query = sqlx::query(sql).persistent(rows.len() == 1);
        for (memory_id, row) in rows {
            query = bind(query.bind(memory_id.into_inner()), row)?;
        }
        query
            .execute(tx.as_mut())
            .await
            .map_err(crate::error::map_err)?;
    }
    Ok(())
}

/// Build a batched memory sidecar select statement.
///
/// # Errors
///
/// Returns `StorageError::Internal` when the table or key column are not valid
/// Postgres identifiers. The `columns` entries are compile-time SELECT
/// projection expressions emitted by `pg_sidecar_select_col!` from
/// `$column:ident` tokens — bare `col` for most kinds, `col::text AS col` for
/// enum columns. Rust's identifier grammar makes them injection-safe, and
/// because the enum form is a projection expression (not a bare identifier) it
/// must NOT be routed through `PgIdent::column`.
pub fn memory_select_batch_sql(
    table: &str,
    key_column: &str,
    columns: &[&'static str],
) -> Result<SqlText, StorageError> {
    let table = PgIdent::table(table)?;
    let key_column = PgIdent::column(key_column)?;
    let mut sql = SqlText::new("SELECT ");
    sql.push_ident(&key_column);
    for column in columns {
        sql.push(", ").push(column);
    }
    sql.push(" FROM ")
        .push_ident(&table)
        .push(" WHERE ")
        .push_ident(&key_column)
        .push(" = ANY($1)");
    Ok(sql)
}

/// The owner-pinned variant of [`memory_select_batch_sql`].
///
/// Hydrates a row only while the Memory it hangs off is still held by the
/// owner that WROTE the row. That is the whole difference an owner-pinned
/// sidecar makes: an ordinary sidecar is a column on the Memory and follows
/// it, while this one records an act and stays with its actor. After a
/// transfer the two owners differ, the join drops the row, and the
/// destination's `get_memory`/`get_memories`/`query_memories` never sees
/// the prior owner's actor identities.
///
/// The predicate is the Memory's owner rather than the reader's, which is
/// stricter: a caller that can read BOTH owners still gets the row only
/// where it belongs.
///
/// # Errors
///
/// Returns `StorageError::Internal` when the table or key column are not
/// valid Postgres identifiers. `columns` are the same compile-time
/// projection expressions [`memory_select_batch_sql`] documents.
pub fn memory_select_batch_owner_pinned_sql(
    table: &str,
    key_column: &str,
    columns: &[&'static str],
) -> Result<SqlText, StorageError> {
    let table = PgIdent::table(table)?;
    let key_column = PgIdent::column(key_column)?;
    let mut sql = SqlText::new("SELECT s.");
    sql.push_ident(&key_column);
    for column in columns {
        // `s.` prefixes both projection shapes the macro emits: `col` and
        // the enum form `col::text AS col`.
        sql.push(", s.").push(column);
    }
    sql.push(" FROM ")
        .push_ident(&table)
        .push(
            " s \
           JOIN proxiima_core.memory_including_forgotten m \
             ON m.t = s.",
        )
        .push_ident(&key_column)
        .push(" AND m.owner_id = s.owner_id WHERE s.")
        .push_ident(&key_column)
        .push(" = ANY($1)");
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::{int_to_u32, int_to_u64};
    use proxiima_core::StorageError;

    /// `count(*)` arrives as a signed `bigint`; a negative one is refused as
    /// a backend fault, naming the column, rather than wrapped or clamped.
    #[test]
    fn a_negative_database_count_is_refused_not_wrapped() {
        assert_eq!(int_to_u64(0, "rows").expect("zero"), 0);
        assert_eq!(int_to_u64(412, "rows").expect("positive"), 412);
        assert_eq!(int_to_u32(7, "attempts").expect("positive"), 7);
        for error in [
            int_to_u64(-1, "rows").expect_err("negative"),
            int_to_u32(-1, "rows").map(u64::from).expect_err("negative"),
        ] {
            assert!(
                matches!(&error, StorageError::Internal(message) if message.contains("rows")),
                "{error:?}"
            );
        }
    }
}
