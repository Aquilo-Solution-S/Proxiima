//! Rows given as JSON objects, inserted into a table by its own column
//! types: the one channel an owner import and a goal-head recording write
//! through.

use proxiima_core::{PgIdent, SqlText};
use serde_json::{Map, Value};

/// Insert `rows` into `table` in their order, each with exactly `columns`
/// (a key a row lacks is NULL). Reads no table: INSERT is the only right it
/// needs. Answers the rows the database reports inserted.
pub(crate) async fn insert(
    conn: &mut sqlx::PgConnection,
    table: &PgIdent,
    columns: &[PgIdent],
    rows: &[Map<String, Value>],
) -> Result<u64, sqlx::Error> {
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
    // The element's position orders the insert; `j.idx` names no column of
    // `table`, so a column called `ordinality` keeps its own values.
    sql.push(
        " FROM jsonb_array_elements($1) WITH ORDINALITY AS j(elem, idx) \
         CROSS JOIN LATERAL jsonb_populate_record(NULL::",
    )
    .push_ident(table)
    .push(", j.elem) AS r ORDER BY j.idx");
    let rows = Value::Array(rows.iter().cloned().map(Value::Object).collect());
    let done = sqlx::query(sql).bind(rows).execute(conn).await?;
    Ok(done.rows_affected())
}

/// Insert one row of `table`'s defaults.
pub(crate) async fn insert_defaults(
    conn: &mut sqlx::PgConnection,
    table: &PgIdent,
) -> Result<u64, sqlx::Error> {
    let mut sql = SqlText::new("INSERT INTO ");
    sql.push_ident(table).push(" DEFAULT VALUES");
    let done = sqlx::query(sql).execute(conn).await?;
    Ok(done.rows_affected())
}
