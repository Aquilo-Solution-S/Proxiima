//! The columns a surface names, checked against the catalog.

use proxiima_core::StorageError;
use proxiima_core::spiice::{EraseRule, SpiiceContract, Surface, TransferRule};

/// Refuse surfaces that name an owner column their table does not have.
///
/// Owner erase runs one statement for each surface it owns, so one wrong name
/// would block every owner. The freeze has refused a name that is no
/// identifier; only the database knows the columns.
///
/// Reads `pg_catalog` alone: `information_schema.columns` hides the columns a
/// role has no privilege on.
///
/// # Errors
///
/// [`StorageError::Internal`] naming each spiice, table and column that is not
/// there, and the storage error of a failed catalog read.
pub async fn ensure_owner_columns(
    pool: &sqlx::PgPool,
    contracts: &[&'static SpiiceContract],
) -> Result<(), StorageError> {
    let declared: Vec<(&str, Surface, &str)> = contracts
        .iter()
        .flat_map(|contract| {
            contract
                .owner_columns()
                .map(|(surface, column)| (contract.spiice_id, surface, column))
        })
        .collect();
    let (mut numbers, mut schemas, mut tables, mut columns) = (vec![], vec![], vec![], vec![]);
    for ((_, surface, column), number) in declared.iter().zip(0_i64..) {
        for (schema, table, column) in spellings(surface, column) {
            numbers.push(number);
            schemas.push(schema);
            tables.push(table);
            columns.push(column);
        }
    }
    // A name without a schema resolves on the search path of this role.
    let found: Vec<i64> = sqlx::query_scalar(
        "SELECT d.number
           FROM unnest($1::bigint[], $2::text[], $3::text[], $4::text[])
                AS d(number, schema_name, table_name, column_name)
          WHERE EXISTS (
                SELECT 1
                  FROM pg_catalog.pg_class c
                  JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                  JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid
                 WHERE c.relname = d.table_name
                   AND CASE WHEN d.schema_name IS NULL
                            THEN pg_catalog.pg_table_is_visible(c.oid)
                            ELSE n.nspname = d.schema_name
                       END
                   AND a.attname = d.column_name
                   AND a.attnum > 0
                   AND NOT a.attisdropped
          )",
    )
    .bind(&numbers)
    .bind(&schemas)
    .bind(&tables)
    .bind(&columns)
    .fetch_all(pool)
    .await
    .map_err(crate::error::map_err)?;
    let named = declared
        .iter()
        .zip(0_i64..)
        .filter(|(_, number)| !found.contains(number))
        .map(|((spiice, surface, column), _)| {
            format!(
                "spiice {spiice}: table {} is missing or has no column {column:?}",
                surface.table
            )
        })
        .collect::<Vec<_>>();
    if named.is_empty() {
        return Ok(());
    }
    Err(StorageError::Internal(format!(
        "surfaces name an owner column the database does not have: {}; correct the surface, \
         or apply the migration that creates the table and column",
        named.join("; ")
    )))
}

/// The `(schema, table, column)` names in the catalog that satisfy one
/// declaration.
///
/// Statements write both names unquoted, so PostgreSQL folds them to lower
/// case. The host's callbacks erase and export a host-state surface and may
/// quote the names, so there the exact spelling counts too. Not where a
/// transfer moves the rows (`Follow`): Proxiima writes that statement.
fn spellings(surface: &Surface, column: &str) -> Vec<(Option<String>, String, String)> {
    let mut tables = vec![surface.table.to_ascii_lowercase()];
    let mut columns = vec![column.to_ascii_lowercase()];
    if matches!(surface.erase, EraseRule::HostState { .. })
        && !matches!(surface.transfer, TransferRule::Follow)
    {
        tables.push(surface.table.to_owned());
        columns.push(column.to_owned());
    }
    let mut spellings = Vec::new();
    for table in &tables {
        let (schema, relation) = match table.split_once('.') {
            Some((schema, relation)) => (Some(schema), relation),
            None => (None, table.as_str()),
        };
        for column in &columns {
            spellings.push((
                schema.map(str::to_owned),
                relation.to_owned(),
                column.clone(),
            ));
        }
    }
    spellings
}
