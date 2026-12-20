//! Migration ledger and schema names, read as Postgres reads an identifier:
//! the one parser the spiice migration ledger and the host migration runner
//! share, together with the ledger read and preparation SQL.

use proxiima_core::{PgIdent, SqlText};
use sqlx::{Connection, PgConnection};

/// `pg_advisory_xact_lock` key taken by [`crate::PgMigrationSession::lock`]
/// and [`prepare_ledger`]: ASCII `proxmigr`, beside `runtime_grants`'
/// `proxgrnt`. [`crate::PgMigrationSession::begin`] does not take this lock;
/// a direct caller that needs serialization rebinds
/// [`crate::PgMigrationSession::lock`] first, as the facade does.
pub(crate) const MIGRATION_LOCK_KEY: i64 = proxiima_core::ledger!(Proxiima.Migrations.lockKey);

/// One row of a migration ledger, as `SQLx` writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerRow {
    pub version: i64,
    pub checksum: Vec<u8>,
    pub success: bool,
}

/// Whether `table_name` names core's ledger, `public._sqlx_migrations`, by
/// what it resolves to ([`parse_ledger_name`]).
#[must_use]
pub fn is_core_ledger(table_name: &str) -> bool {
    matches!(parse_ledger_name(table_name), Some((schema, table))
        if schema == "public" && table == "_sqlx_migrations")
}

/// Postgres' whitespace between the tokens of a name.
fn is_name_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// The `(schema, table)` a ledger name resolves to, by Postgres' rules for an
/// identifier: parts split on `.` outside double quotes, with whitespace
/// allowed around parts and dots; a quoted part keeps its case, with `""` for
/// `"`; an unquoted part folds to ASCII lower case; each is cut to 63 bytes
/// (`NAMEDATALEN` - 1) on a character boundary; a name without a schema is in
/// `public`, where a run pins `search_path`.
///
/// `None` for a name that is not one or two such parts. That says nothing
/// against the name (SQL accepts more spellings than this reads, comments
/// among them): it is not matched by what it resolves to.
#[must_use]
pub fn parse_ledger_name(name: &str) -> Option<(String, String)> {
    match <[String; 1]>::try_from(parse_name_parts(name)?) {
        Ok([table]) => Some(("public".to_owned(), table)),
        Err(parts) => <[String; 2]>::try_from(parts)
            .ok()
            .map(|[schema, table]| (schema, table)),
    }
}

/// The identifier parts of a dotted name, resolved as
/// [`parse_ledger_name`] describes; `None` for a spelling it does not read.
/// At least one part.
#[must_use]
pub fn parse_name_parts(name: &str) -> Option<Vec<String>> {
    const MAX_IDENTIFIER_BYTES: usize =
        proxiima_core::ledger!(Proxiima.DatabaseAuthority.maxIdentifierBytes);
    let mut parts: Vec<String> = Vec::new();
    let mut chars = name.chars().peekable();
    loop {
        while chars.next_if(|c| is_name_space(*c)).is_some() {}
        let mut part = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next()? {
                    '"' if chars.next_if_eq(&'"').is_some() => part.push('"'),
                    '"' => break,
                    c => part.push(c),
                }
            }
            if part.is_empty() {
                return None;
            }
        } else {
            while let Some(c) = chars.next_if(|c| *c != '.' && !is_name_space(*c)) {
                part.push(c);
            }
            let mut letters = part.chars();
            let starts = letters
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || !c.is_ascii());
            if !starts
                || !letters
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$' || !c.is_ascii())
            {
                return None;
            }
            part.make_ascii_lowercase();
        }
        let mut end = part.len().min(MAX_IDENTIFIER_BYTES);
        while !part.is_char_boundary(end) {
            end -= 1;
        }
        part.truncate(end);
        parts.push(part);
        while chars.next_if(|c| is_name_space(*c)).is_some() {}
        match chars.next() {
            None => break,
            Some('.') => {}
            Some(_) => return None,
        }
    }
    Some(parts)
}

/// `SELECT` of a ledger's rows. The spelling is resolved by
/// [`parse_ledger_name`] and spliced quoted. `None` for a spelling it does
/// not read.
fn ledger_select_sql(ledger: &str) -> Option<SqlText> {
    let (schema, table) = parse_ledger_name(ledger)?;
    let mut sql = SqlText::new("SELECT version, checksum, success FROM ");
    sql.push_ident(&PgIdent::quoted(&schema).ok()?)
        .push(".")
        .push_ident(&PgIdent::quoted(&table).ok()?)
        .push(" ORDER BY version");
    Some(sql)
}

/// Read the rows of `ledger`, ascending by version. A ledger that does not
/// exist holds nothing when `may_be_absent`; the migration run creates every
/// spiice ledger before reading it.
///
/// # Errors
///
/// Refuses a ledger spelling [`parse_ledger_name`] does not read and propagates
/// database errors.
pub async fn read_ledger(
    conn: &mut PgConnection,
    ledger: &str,
    may_be_absent: bool,
) -> Result<Vec<LedgerRow>, sqlx::Error> {
    if may_be_absent {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(ledger)
            .fetch_one(&mut *conn)
            .await?;
        if !exists {
            return Ok(Vec::new());
        }
    }
    // The migrator's table name is resolved by Postgres' identifier rules and
    // spliced quoted; a spelling the parser does not read is refused.
    let select = ledger_select_sql(ledger)
        .ok_or_else(|| sqlx::Error::Protocol(format!("unreadable ledger name: {ledger:?}")))?;
    let rows: Vec<(i64, Vec<u8>, bool)> = sqlx::query_as(select).fetch_all(&mut *conn).await?;
    Ok(rows
        .into_iter()
        .map(|(version, checksum, success)| LedgerRow {
            version,
            checksum,
            success,
        })
        .collect())
}

/// `CREATE SCHEMA IF NOT EXISTS` for a `create_schemas` entry, which is one
/// identifier part in Postgres' spelling rules. `None` for a spelling that is
/// not one such part.
fn create_schema_sql(schema: &str) -> Option<SqlText> {
    let [part] = <[String; 1]>::try_from(parse_name_parts(schema)?).ok()?;
    let mut sql = SqlText::new("CREATE SCHEMA IF NOT EXISTS ");
    sql.push_ident(&PgIdent::quoted(&part).ok()?);
    Some(sql)
}

/// Prepare a spiice's own ledger before its migrator first reads it: create
/// it and leave it read-only for every role but its owner. Runs on every
/// migration run; every step is idempotent. Core's ledger, which `SQLx`
/// creates on core's first run, gets the read-only step alone, after core
/// migrates.
///
/// Begins and commits its own unit (`BEGIN`/`COMMIT` on a connection, or a
/// savepoint inside an enclosing migration session).
///
/// # Errors
///
/// Refuses an unreadable schema name in `create_schemas` and propagates
/// database errors.
// `Proxiima.Migrations.ledgerProtection`
pub async fn prepare_ledger<S: AsRef<str> + Sync>(
    conn: &mut PgConnection,
    table_name: &str,
    create_schemas: &[S],
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    // Prepare the ledger under the same lock as the run and read snapshots.
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .execute(tx.as_mut())
        .await?;
    if !is_core_ledger(table_name) {
        for schema in create_schemas {
            let schema = schema.as_ref();
            // The entry is resolved by Postgres' identifier rules and spliced
            // quoted, so any spelling the parser reads names the schema it names
            // in SQL.
            let create = create_schema_sql(schema).ok_or_else(|| {
                sqlx::Error::Protocol(format!("unreadable schema name: {schema:?}"))
            })?;
            sqlx::query(create).execute(tx.as_mut()).await?;
        }
    }
    sqlx::query("SELECT set_config('proxiima.spiice_ledger', $1, true)")
        .bind(table_name)
        .execute(tx.as_mut())
        .await?;
    sqlx::query(PREPARE_LEDGER).execute(tx.as_mut()).await?;
    tx.commit().await
}

/// [`prepare_ledger`]'s statement. The ledger name arrives through a
/// transaction-local setting, so the statement text is fixed; it is the
/// spiice migrator's compiled-in table name, interpolated as `SQLx` itself
/// interpolates it in `ensure_migrations_table`.
const PREPARE_LEDGER: &str = r"DO $prepare_ledger$
DECLARE
    ledger text := current_setting('proxiima.spiice_ledger');
    ledger_oid regclass;
    grantee oid;
BEGIN
    IF to_regclass('public._sqlx_migrations') IS NULL THEN
        RAISE EXCEPTION 'core ledger public._sqlx_migrations is missing; core migrates first';
    END IF;
    IF to_regclass(ledger) IS DISTINCT FROM 'public._sqlx_migrations'::regclass THEN
        EXECUTE format('CREATE TABLE IF NOT EXISTS %s (LIKE public._sqlx_migrations INCLUDING ALL)', ledger);
    END IF;
    ledger_oid := ledger::regclass;
    FOR grantee IN
        SELECT DISTINCT acl.grantee
          FROM pg_class AS c, aclexplode(c.relacl) AS acl
         WHERE c.oid = ledger_oid AND acl.grantee <> c.relowner
           AND acl.privilege_type IN ('INSERT', 'UPDATE', 'DELETE', 'TRUNCATE')
    LOOP
        EXECUTE format('REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON %s FROM %s CASCADE', ledger_oid,
            CASE WHEN grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(grantee)) END);
    END LOOP;
    IF EXISTS (SELECT 1
                 FROM pg_class AS c, aclexplode(c.relacl) AS acl
                WHERE c.oid = ledger_oid AND pg_has_role(c.relowner, 'USAGE')
                  AND acl.grantee <> c.relowner
                  AND acl.privilege_type IN ('INSERT', 'UPDATE', 'DELETE', 'TRUNCATE')) THEN
        RAISE EXCEPTION 'migration ledger % is still writable by a role other than its owner', ledger_oid;
    END IF;
END
$prepare_ledger$";

#[cfg(test)]
mod tests {
    use super::{create_schema_sql, ledger_select_sql};

    #[test]
    fn a_ledger_select_splices_the_resolved_quoted_name() {
        let sql = |ledger: &str| ledger_select_sql(ledger).map(|s| s.as_str().to_owned());
        let select = |table: &str| {
            Some(format!(
                "SELECT version, checksum, success FROM {table} ORDER BY version"
            ))
        };
        for (ledger, table) in [
            (
                "public._sqlx_migrations_host",
                "\"public\".\"_sqlx_migrations_host\"",
            ),
            ("public.\"Host\"", "\"public\".\"Host\""),
            ("\"a\"\"b\"", "\"public\".\"a\"\"b\""),
            (
                "PUBLIC._SQLX_MIGRATIONS_HOST",
                "\"public\".\"_sqlx_migrations_host\"",
            ),
            ("public . x", "\"public\".\"x\""),
        ] {
            assert_eq!(sql(ledger), select(table), "{ledger:?}");
        }
        for ledger in ["a.b.c", "x y", "", "\"\""] {
            assert_eq!(sql(ledger), None, "{ledger:?}");
        }
    }

    #[test]
    fn a_create_schema_splices_the_resolved_quoted_name() {
        let sql = |schema: &str| create_schema_sql(schema).map(|s| s.as_str().to_owned());
        for (schema, quoted) in [
            ("host", "\"host\""),
            ("Host", "\"host\""),
            ("\"My Schema\"", "\"My Schema\""),
            ("\"Host\"", "\"Host\""),
            ("\"a\"\"b\"", "\"a\"\"b\""),
        ] {
            assert_eq!(
                sql(schema),
                Some(format!("CREATE SCHEMA IF NOT EXISTS {quoted}")),
                "{schema:?}"
            );
        }
        for schema in ["a.b", "", "x y"] {
            assert_eq!(sql(schema), None, "{schema:?}");
        }
    }
}
