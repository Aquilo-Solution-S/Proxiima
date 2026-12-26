//! Postgres test harness for clone-per-test isolation.
//!
//! Locks and clone records are shared when test processes name the same admin database.

use std::fmt;
use std::future::Future;
use std::ops::Deref;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use proxiima_core::{PgIdent, SqlText};
use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgConnection, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

/// SQL for "somebody is connected to the database `$datname` names".
///
/// An autovacuum worker is nobody: the server sends one into any database
/// unasked, and `DROP DATABASE` ends it by itself. A backend whose type the
/// looking role may not read is somebody.
macro_rules! database_in_use {
    ($datname:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM pg_stat_activity a WHERE a.datname = ",
            $datname,
            " AND a.backend_type IS DISTINCT FROM 'autovacuum worker')"
        )
    };
}

const ADMIN_URL_VAR: &str = "PROXIIMA_TEST_PG_URL";
/// The one message for an unconfigured admin URL: the panic of [`admin_url`]
/// and the `sqlx::Error::Configuration` of every async entry point. It names
/// the variable and never a URL, so it cannot carry a credential.
const ADMIN_URL_UNSET: &str = concat!(
    "PROXIIMA_TEST_PG_URL is not set (or is empty): point it at the admin URL of a disposable ",
    "Postgres, postgres://USER:PASSWORD@HOST:PORT/DATABASE; there is no default server",
);
const DROP_RETRIES: usize = proxiima_core::ledger!(Proxiima.Repository.databaseAttempts);
const DROP_RETRY_DELAY: Duration = Duration::from_millis(proxiima_core::ledger!(
    Proxiima.Repository.databaseRetryMillis
));
const SQLSTATE_DATABASE_ACCESSED: &str = "55006";
const SQLSTATE_UNDEFINED_DATABASE: &str = "3D000";
/// The first `server_version_num` whose `CREATE DATABASE` takes a `STRATEGY`.
const FIRST_VERSION_WITH_STRATEGY: i32 = 150_000;
/// Untracked leftovers (pre-harness leaks) older than this are swept at boot.
const UNTRACKED_GRACE: time::Duration = time::Duration::seconds(proxiima_core::ledger!(
    Proxiima.Repository.cloneGraceSeconds
));
/// The fixture role names as macros, so SQL text that mentions them stays one
/// program literal (`concat!`).
macro_rules! split_platform_role {
    () => {
        "proxiima_test_platform"
    };
}
macro_rules! split_runtime_role {
    () => {
        "proxiima_test_runtime"
    };
}
/// The schemas `split_roles` prepares, read from the session setting it
/// sets on the target connection.
macro_rules! prepared_schemas {
    () => {
        "string_to_array(current_setting('proxiima_test.schemas'), ',')"
    };
}
/// The extensions of a split-role database that keeps its vectors itself.
const SPLIT_EXTENSIONS: [&str; 3] = ["vector", "btree_gin", "pg_trgm"];
const SPLIT_PLATFORM_ROLE: &str = split_platform_role!();
const SPLIT_RUNTIME_ROLE: &str = split_runtime_role!();
const SPLIT_ROLE_PASSWORD: &str = "proxiima_test_fixture_password";
/// The SCRAM-SHA-256 verifier of [`SPLIT_ROLE_PASSWORD`] with a fixed salt
/// (`proxiima-fixture!`, 4096 iterations). Fixture provisioning sets the
/// roles' password to this exact verifier: a plaintext
/// `PASSWORD` would be re-salted each time, and a pooler that cached the
/// previous verifier's SCRAM keys (`PgBouncer` with `auth_query`) would then
/// fail the next server login with "password authentication failed".
const SPLIT_ROLE_SCRAM_VERIFIER: &str = "SCRAM-SHA-256$4096:cHJveGlpbWEtZml4dHVyZSE=$5GgD4bG97/TD4E8Rqin26RxBqAcJb1mDe8s9pLOr9M8=:P1SQ61g2MGGjKCBbb3vsDwaAX8KrlGyk435ssw8E4Wc=";
/// The query parameters `sqlx` lets override the authority's credentials.
const QUERY_USER: &str = "user";
const QUERY_PASSWORD: &str = "password";
const TEMPLATE_HASH_DIGITS: usize = proxiima_core::ledger!(Proxiima.Repository.templateHashDigits);
/// `PostgreSQL` identifiers hold 63 bytes; a family prefix leaves room for the hash.
const MAX_FAMILY_PREFIX_BYTES: usize = 63 - TEMPLATE_HASH_DIGITS;
/// The built-in template families, collected by [`ensure_template`] and
/// [`drop_stale_templates`].
const BUILTIN_FAMILIES: [&str; 2] = ["proxiima_tmpl_core_", "proxiima_tmpl_split_"];
/// Every prefix a [`TemplateFamily`] must keep clear of: the built-in
/// families and the staging databases of a template build.
const RESERVED_PREFIXES: [&str; 3] = [
    BUILTIN_FAMILIES[0],
    BUILTIN_FAMILIES[1],
    "proxiima_tmpl_build_",
];
/// The starting state of a 64-bit FNV-1a hash: the `hash` to begin
/// [`fnv1a64_extend`] with.
pub const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

static PROCESS_START: OnceLock<OffsetDateTime> = OnceLock::new();
static SWEEP_DONE: AtomicBool = AtomicBool::new(false);
static CATALOG_READY: AtomicBool = AtomicBool::new(false);

// `Proxiima.Repository.adminConfiguration`.
fn configured_admin_url() -> Option<String> {
    trimmed_url(std::env::var(ADMIN_URL_VAR).ok())
}

fn trimmed_url(raw: Option<String>) -> Option<String> {
    raw.map(|raw| raw.trim().to_string())
        .filter(|url| !url.is_empty())
}

const POOLER_URL_VAR: &str = "PROXIIMA_TEST_PGBOUNCER_URL";

/// Return the trimmed `PROXIIMA_TEST_PGBOUNCER_URL` when set and nonblank.
/// The transaction-mode pooler fronts the `PROXIIMA_TEST_PG_URL` server.
/// `Proxiima.Repository.usesTestPooler`.
#[must_use]
pub fn test_pooler_url() -> Option<String> {
    trimmed_url(std::env::var(POOLER_URL_VAR).ok())
}

/// Replace the host and port with the configured pooler endpoint, or return the original URL when unset.
/// `Proxiima.Repository.usesTestPooler`.
///
/// # Panics
///
/// Panics when either URL does not parse or the pooler URL names no host.
#[must_use]
pub fn through_test_pooler(url: &str) -> String {
    let Some(pooler) = test_pooler_url() else {
        return url.to_owned();
    };
    let pooler =
        url::Url::parse(&pooler).unwrap_or_else(|_| panic!("{POOLER_URL_VAR} is not a URL"));
    let mut routed = url::Url::parse(url).expect("a fixture database URL parses");
    routed
        .set_host(Some(
            pooler
                .host_str()
                .unwrap_or_else(|| panic!("{POOLER_URL_VAR} names no host")),
        ))
        .expect("a postgres URL takes a host");
    routed
        .set_port(pooler.port())
        .expect("a postgres URL takes a port");
    routed.into()
}

/// [`configured_admin_url`] as the error every async entry point returns.
fn try_admin_url() -> Result<String, sqlx::Error> {
    configured_admin_url().ok_or_else(|| sqlx::Error::Configuration(ADMIN_URL_UNSET.into()))
}

/// Explicit admin URL for strict callers. Use [`admin_url_or_skip`] for a local test
/// that may skip. The sweep spans matching databases on the selected server.
///
/// # Panics
///
/// Panics when the variable is unset, empty or whitespace-only. The message
/// names the variable and carries no URL.
#[must_use]
pub fn admin_url() -> String {
    configured_admin_url().unwrap_or_else(|| panic!("{ADMIN_URL_UNSET}"))
}

/// [`admin_url`] for a test that may skip: `None` after one line on stderr
/// when `PROXIIMA_TEST_PG_URL` is unset, empty or whitespace-only.
///
/// # Panics
///
/// Panics under `CI=true` instead of skipping: a CI run that silently ran no
/// Postgres test would report green having tested nothing.
/// `Proxiima.Repository.adminConfiguration`.
#[must_use]
pub fn admin_url_or_skip() -> Option<String> {
    let url = configured_admin_url();
    if url.is_none() {
        assert!(
            std::env::var("CI").as_deref() != Ok("true"),
            "{ADMIN_URL_UNSET}; a CI run does not skip its Postgres tests"
        );
        eprintln!("proxiima-pg-testkit: skipping this Postgres test, {ADMIN_URL_VAR} is unset");
    }
    url
}

/// URL for one test database, retaining the admin endpoint configuration.
///
/// # Panics
///
/// Panics if `PROXIIMA_TEST_PG_URL` is unset ([`admin_url`]) or not a valid
/// URL. The diagnostic does not include the URL or its credentials.
#[must_use]
pub fn db_url(name: &str) -> String {
    db_url_from_admin(&admin_url(), name)
        .expect("PROXIIMA_TEST_PG_URL must be a valid database URL")
        .into()
}

fn db_url_from_admin(admin: &str, name: &str) -> Result<url::Url, url::ParseError> {
    let mut url = url::Url::parse(admin)?;
    url.path_segments_mut()
        .map_err(|()| url::ParseError::RelativeUrlWithCannotBeABaseBase)?
        .clear()
        .push(name);
    let parameters: Vec<_> = url
        .query_pairs()
        .filter(|(key, _)| key != "dbname")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    // SQLx gives dbname precedence over the path. Keep exactly one target
    // override, including names (such as ".") that URL paths normalize.
    url.query_pairs_mut()
        .extend_pairs(parameters)
        .append_pair("dbname", name);
    Ok(url)
}

/// Owns one ephemeral test database.
///
/// Dropping a guard after a **passing** test deletes the database with
/// `DROP DATABASE … WITH (FORCE)`. Dropping during unwind keeps the
/// database and prints a redacted `psql` URL, same as `#[sqlx::test]`.
///
/// Keep the guard alive for the whole test. `let (pg, _) = fresh_pg(…)`
/// drops the clone before the body runs.
#[derive(Debug)]
#[must_use = "dropping DbGuard deletes the test database (kept if the test is panicking)"]
pub struct DbGuard {
    name: String,
    drop_on_success: bool,
}

impl DbGuard {
    /// Take ownership of an already-created clone.
    ///
    /// The name must already have been recorded by [`create_db`] or
    /// [`create_db_from_template`].
    pub fn adopt(name: String) -> Self {
        Self {
            name,
            drop_on_success: true,
        }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Leave the database in place even if the test passes.
    pub fn keep(&mut self) {
        self.drop_on_success = false;
    }
}

impl Deref for DbGuard {
    type Target = str;

    fn deref(&self) -> &str {
        &self.name
    }
}

impl AsRef<str> for DbGuard {
    fn as_ref(&self) -> &str {
        &self.name
    }
}

impl fmt::Display for DbGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

impl Drop for DbGuard {
    // `Proxiima.Repository.cloneGuard`.
    fn drop(&mut self) {
        if !self.drop_on_success {
            return;
        }
        if std::thread::panicking() {
            eprintln!(
                "proxiima-pg-testkit: keeping test database `{}` after panic\n  psql '{}'",
                self.name,
                redacted_db_url(&self.name)
            );
            return;
        }
        let name = self.name.clone();
        match std::thread::Builder::new()
            .name("proxiima-pg-testkit-drop".into())
            .spawn(move || drop_db_blocking(&name))
        {
            Ok(handle) => {
                if handle.join().is_err() {
                    tracing::warn!("proxiima-pg-testkit drop thread panicked");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "failed to spawn test database drop thread");
            }
        }
    }
}

fn drop_db_blocking(name: &str) {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => {
            if let Err(error) = runtime.block_on(drop_db(name)) {
                tracing::warn!(database = name, %error, "failed to drop test database");
            }
        }
        Err(error) => {
            tracing::warn!(%error, "failed to build runtime to drop test database");
        }
    }
}

/// `parsed` with every password masked: the authority's, and the `password`
/// query parameter `sqlx` accepts in its place.
fn redacted_url(mut parsed: url::Url) -> url::Url {
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("****"));
    }
    if parsed.query_pairs().any(|(key, _)| key == QUERY_PASSWORD) {
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(key, value)| {
                let value = if key == QUERY_PASSWORD {
                    "****".to_owned()
                } else {
                    value.into_owned()
                };
                (key.into_owned(), value)
            })
            .collect();
        parsed.set_query(None);
        parsed.query_pairs_mut().extend_pairs(pairs);
    }
    parsed
}

/// Never panics: it runs while a panicking test unwinds, where a second
/// panic aborts the process. An unconfigured or invalid admin URL falls back
/// to the bare database name.
fn redacted_db_url(name: &str) -> String {
    match configured_admin_url().map(|admin| db_url_from_admin(&admin, name)) {
        Some(Ok(parsed)) => redacted_url(parsed).to_string(),
        Some(Err(_)) | None => name.to_owned(),
    }
}

/// Append a `UUIDv7` to a prefix bounded by PostgreSQL's identifier limit.
/// The sweep reads the UUID timestamp.
#[must_use]
pub fn unique_db_name(prefix: &str) -> String {
    const UUID_BYTES: usize = 32;
    let room = 63 - UUID_BYTES - 1;
    let mut end = prefix.len().min(room);
    while !prefix.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}_{}", &prefix[..end], Uuid::now_v7().simple())
}

/// Feed `bytes` into the 64-bit FNV-1a state `hash`, starting from
/// [`FNV_OFFSET_BASIS`]. A template's fingerprint is built this way.
#[must_use]
pub fn fnv1a64_extend(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

#[must_use]
fn fnv1a64(bytes: &[u8]) -> u64 {
    fnv1a64_extend(FNV_OFFSET_BASIS, bytes)
}

/// # Errors
///
/// Returns any database connection or `CREATE DATABASE` error.
pub async fn create_db(name: &str) -> Result<(), sqlx::Error> {
    let mut conn = connect_admin().await?;
    let mut sql = SqlText::new("CREATE DATABASE ");
    sql.push_ident(&ident(name)?);
    sqlx::raw_sql(sql).execute(&mut conn).await?;
    record_new_db(&mut conn, name).await?;
    conn.close().await?;
    Ok(())
}

/// Provision the shared, non-escalating roles used by split-role PG tests and
/// return URLs for the target database.
///
/// The roles are intentionally reusable across disposable databases. Their
/// password is a local fixture value and must never be used outside tests.
/// Existing objects move to the platform role except candidate functions,
/// which keep their dedicated owner, before runtime grants are applied.
///
/// # Errors
/// Returns admin, target-database, catalog, or role-attribute errors.
pub async fn split_role_urls(database: &str) -> Result<(String, String), sqlx::Error> {
    split_role_urls_for(database, &[]).await
}

/// [`split_role_urls`] for a database that also holds out-of-tree spiice
/// schemas: objects already in `spiice_schemas` move to the platform role
/// and the runtime role gets the same grants it gets on `proxiima_core`.
/// Each passed spiice schema also gets its migration ledger pre-created as
/// `public._sqlx_migrations_<schema>`: the ledger a spiice's
/// `NamedMigrator::spiice` records into when the spiice id's `-` maps to
/// the schema's `_` (`proxiima-notes` → `proxiima_notes`). Existing
/// public tables whose names start with `_sqlx_migrations` also move to the
/// platform role, with read-only access for the runtime role.
///
/// Only the first call on a database prepares it; a schema the platform
/// role creates later (the usual case: the migrate step runs as platform) is
/// covered by the platform role's default privileges instead.
///
/// # Errors
/// Returns admin, target-database, catalog, or role-attribute errors, and a
/// protocol error for a schema name that is not a plain lowercase
/// identifier.
pub async fn split_role_urls_for(
    database: &str,
    spiice_schemas: &[&str],
) -> Result<(String, String), sqlx::Error> {
    split_roles(
        database,
        spiice_schemas,
        &SPLIT_EXTENSIONS,
        &try_admin_url()?,
    )
    .await
}

/// [`split_role_urls`] for the database of a store whose vectors live in a
/// host index: the same roles and grants, without the `vector` extension, so
/// installing the schema there proves it needs none.
///
/// # Errors
/// As [`split_role_urls`].
pub async fn split_role_urls_without_pgvector(
    database: &str,
) -> Result<(String, String), sqlx::Error> {
    split_roles(database, &[], &["btree_gin", "pg_trgm"], &try_admin_url()?).await
}

// The fixture gives table ownership to the platform role and serves through owner RLS.
async fn split_roles(
    database: &str,
    spiice_schemas: &[&str],
    extensions: &[&str],
    admin: &str,
) -> Result<(String, String), sqlx::Error> {
    let database = database.trim();
    if database.is_empty() {
        return Err(sqlx::Error::Protocol("database name is empty".into()));
    }
    if let Some(schema) = spiice_schemas.iter().find(|schema| {
        schema.is_empty()
            || !schema.as_bytes()[0].is_ascii_lowercase()
            || !schema
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    }) {
        return Err(sqlx::Error::Protocol(format!(
            "spiice schema {schema:?} is not a plain lowercase identifier"
        )));
    }
    let mut schemas: Vec<&str> = vec!["proxiima_core"];
    for schema in spiice_schemas {
        if !schemas.contains(schema) {
            schemas.push(schema);
        }
    }
    ensure_split_roles(admin).await?;
    let mut conn = connect_target(admin, database).await?;
    // The readiness read must see the previous lock holder's commit.
    let mut target = conn
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    prepare_split_database(&mut target, database, &schemas, extensions).await?;
    target.commit().await?;
    conn.close().await?;
    split_role_url_pair(admin, database)
}

/// [`split_roles`] for a fresh database on which the runtime role gets no
/// privilege beyond `USAGE` on `public`: no default privileges, and no
/// ledger made in advance.
async fn split_roles_ungranted(
    database: &str,
    admin: &str,
) -> Result<(String, String), sqlx::Error> {
    ensure_split_roles(admin).await?;
    let mut conn = connect_target(admin, database).await?;
    grant_platform_create(&mut conn, database).await?;
    prepare_extensions_and_public(&mut conn, &SPLIT_EXTENSIONS).await?;
    conn.close().await?;
    split_role_url_pair(admin, database)
}

/// An admin connection to `database`.
async fn connect_target(admin: &str, database: &str) -> Result<PgConnection, sqlx::Error> {
    let url = db_url_from_admin(admin, database)
        .map_err(|error| sqlx::Error::Configuration(Box::new(error)))?;
    PgConnection::connect(url.as_str()).await
}

/// The runtime and platform URLs of `database`.
fn split_role_url_pair(admin: &str, database: &str) -> Result<(String, String), sqlx::Error> {
    let runtime = role_url_from_admin(admin, database, SPLIT_RUNTIME_ROLE)?;
    let platform = role_url_from_admin(admin, database, SPLIT_PLATFORM_ROLE)?;
    Ok((runtime.to_string(), platform.to_string()))
}

/// Let the platform role create schemas in `database`.
async fn grant_platform_create(
    target: &mut PgConnection,
    database: &str,
) -> Result<(), sqlx::Error> {
    let mut statement = SqlText::new("GRANT CREATE ON DATABASE ");
    statement
        .push_ident(&ident(database)?)
        .push(" TO ")
        .push_ident(&ident(SPLIT_PLATFORM_ROLE)?);
    sqlx::raw_sql(statement).execute(target).await?;
    Ok(())
}

/// Install `extensions` and open the schema `public`: to every fixture role,
/// and for new objects to the platform role.
async fn prepare_extensions_and_public(
    target: &mut PgConnection,
    extensions: &[&str],
) -> Result<(), sqlx::Error> {
    for extension in extensions.iter().copied() {
        let mut statement = SqlText::new("CREATE EXTENSION IF NOT EXISTS ");
        statement.push_ident(&ident(extension)?);
        sqlx::raw_sql(statement).execute(&mut *target).await?;
    }
    let public_grants = SqlText::fill(
        "GRANT USAGE ON SCHEMA public TO {runtime}, {platform}, proxiima_search, proxiima_goal_reader;
         GRANT CREATE ON SCHEMA public TO {platform}",
        &[
            ("{runtime}", &SqlText::from(&ident(SPLIT_RUNTIME_ROLE)?)),
            ("{platform}", &SqlText::from(&ident(SPLIT_PLATFORM_ROLE)?)),
        ],
    );
    sqlx::raw_sql(public_grants).execute(target).await?;
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "isolated split-role fixture provisioning"
)]
async fn prepare_split_database(
    target: &mut PgConnection,
    database: &str,
    schemas: &[&str],
    extensions: &[&str],
) -> Result<(), sqlx::Error> {
    let platform = ident(SPLIT_PLATFORM_ROLE)?;
    let runtime = ident(SPLIT_RUNTIME_ROLE)?;
    let schema_names = schemas.join(",");
    let spiice_names = schemas[1..].join(",");
    // Only calls preparing the same database need to serialize. A clone
    // inherits the readiness table, but it still needs its own database ACL.
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(advisory_lock_key("_proxiima_test.prepare_split_roles"))
        .execute(&mut *target)
        .await?;
    grant_platform_create(target, database).await?;

    sqlx::query(
        "SELECT set_config('proxiima_test.schemas', $1, true),
                set_config('proxiima_test.spiice_schemas', $2, true)",
    )
    .bind(&schema_names)
    .bind(&spiice_names)
    .execute(&mut *target)
    .await?;
    // Several HTTP test binaries share one isolated database. Once its
    // grants/defaults are prepared, never repeat ownership DDL alongside
    // a host's migration transaction (SQLx's ledger lock has another order).
    let prepared: bool =
        sqlx::query_scalar("SELECT to_regclass('_proxiima_test.split_roles_ready') IS NOT NULL")
            .fetch_one(&mut *target)
            .await?;
    if prepared {
        // Reconcile grants on templates prepared before GoalReader was
        // introduced. This preserves the existing template path while
        // making the runtime EXECUTE contract deterministic.
        sqlx::raw_sql(concat!(
            "DO $$ DECLARE function_row record; BEGIN
               FOR function_row IN
                 SELECT n.nspname, p.proname,
                        pg_get_function_identity_arguments(p.oid) AS args
                   FROM pg_proc p
                   JOIN pg_namespace n ON n.oid = p.pronamespace
                   JOIN pg_roles owner_role ON owner_role.oid = p.proowner
                  WHERE n.nspname = ANY(",
            prepared_schemas!(),
            ")
                    AND owner_role.rolname IN ('proxiima_search', 'proxiima_goal_reader')
                    AND p.prosecdef
               LOOP
                 EXECUTE format('GRANT EXECUTE ON FUNCTION %I.%I(%s) TO %I',
                                function_row.nspname, function_row.proname,
                                function_row.args, '",
            split_runtime_role!(),
            "');
               END LOOP;
             END $$"
        ))
        .execute(&mut *target)
        .await?;
        return Ok(());
    }
    prepare_extensions_and_public(target, extensions).await?;
    let global_defaults = SqlText::fill(
        "ALTER DEFAULT PRIVILEGES FOR ROLE {platform}
           GRANT USAGE ON SCHEMAS TO {runtime};
         ALTER DEFAULT PRIVILEGES FOR ROLE {platform}
           REVOKE CREATE ON SCHEMAS FROM PUBLIC;
         ALTER DEFAULT PRIVILEGES FOR ROLE {platform}
           GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {runtime};
         ALTER DEFAULT PRIVILEGES FOR ROLE {platform}
           GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO {runtime};
         ALTER DEFAULT PRIVILEGES FOR ROLE proxiima_search
           GRANT EXECUTE ON FUNCTIONS TO {runtime};
         ALTER DEFAULT PRIVILEGES FOR ROLE proxiima_goal_reader
           GRANT EXECUTE ON FUNCTIONS TO {runtime}",
        &[
            ("{runtime}", &SqlText::from(&runtime)),
            ("{platform}", &SqlText::from(&platform)),
        ],
    );
    sqlx::raw_sql(global_defaults).execute(&mut *target).await?;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS public._sqlx_migrations (
             version bigint PRIMARY KEY,
             description text NOT NULL,
             installed_on timestamptz NOT NULL DEFAULT now(),
             success boolean NOT NULL,
             checksum bytea NOT NULL,
             execution_time bigint NOT NULL
         )",
    )
    .execute(&mut *target)
    .await?;
    sqlx::raw_sql(concat!(
        "DO $$ DECLARE r record; s text; BEGIN
           FOREACH s IN ARRAY string_to_array(current_setting('proxiima_test.spiice_schemas'), ',') LOOP
             EXECUTE format('CREATE TABLE IF NOT EXISTS public.%I (
                 version bigint PRIMARY KEY,
                 description text NOT NULL,
                 installed_on timestamptz NOT NULL DEFAULT now(),
                 success boolean NOT NULL,
                 checksum bytea NOT NULL,
                 execution_time bigint NOT NULL
               )', '_sqlx_migrations_' || s);
           END LOOP;
           FOR r IN SELECT n.nspname FROM pg_namespace n
              WHERE n.nspname = ANY(", prepared_schemas!(), ") LOOP
             EXECUTE format('ALTER SCHEMA %I OWNER TO %I', r.nspname, '", split_platform_role!(), "');
           END LOOP;
           FOR r IN SELECT n.nspname, c.relname, c.relkind
               FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE n.nspname = ANY(", prepared_schemas!(), ")
                AND c.relkind IN ('r','p','v','S') LOOP
             IF r.relkind = 'S' THEN
               EXECUTE format('ALTER SEQUENCE %I.%I OWNER TO %I', r.nspname, r.relname, '", split_platform_role!(), "');
             ELSIF r.relkind = 'v' THEN
               EXECUTE format('ALTER VIEW %I.%I OWNER TO %I', r.nspname, r.relname, '", split_platform_role!(), "');
             ELSE
               EXECUTE format('ALTER TABLE %I.%I OWNER TO %I', r.nspname, r.relname, '", split_platform_role!(), "');
             END IF;
           END LOOP;
           FOR r IN SELECT n.nspname, t.typname
               FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
              WHERE n.nspname = ANY(", prepared_schemas!(), ") AND t.typtype IN ('e','d') LOOP
             EXECUTE format('ALTER TYPE %I.%I OWNER TO %I', r.nspname, r.typname, '", split_platform_role!(), "');
           END LOOP;
           FOR r IN SELECT n.nspname, p.proname,
                            pg_get_function_identity_arguments(p.oid) AS args
               FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
               JOIN pg_roles owner_role ON owner_role.oid = p.proowner
              WHERE n.nspname = ANY(", prepared_schemas!(), ")
                AND owner_role.rolname NOT IN ('proxiima_search', 'proxiima_goal_reader') LOOP
             EXECUTE format('ALTER FUNCTION %I.%I(%s) OWNER TO %I',
                            r.nspname, r.proname, r.args, '", split_platform_role!(), "');
           END LOOP;
           FOR r IN SELECT n.nspname, p.proname,
                            pg_get_function_identity_arguments(p.oid) AS args
               FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
               JOIN pg_roles owner_role ON owner_role.oid = p.proowner
              WHERE n.nspname = ANY(", prepared_schemas!(), ")
                AND owner_role.rolname IN ('proxiima_search', 'proxiima_goal_reader') AND p.prosecdef LOOP
             EXECUTE format('GRANT EXECUTE ON FUNCTION %I.%I(%s) TO %I',
                            r.nspname, r.proname, r.args, '", split_runtime_role!(), "');
           END LOOP;
           FOR r IN SELECT n.nspname, c.relname
               FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE n.nspname = 'public' AND c.relkind IN ('r','p')
                AND starts_with(c.relname, '_sqlx_migrations') LOOP
             EXECUTE format('ALTER TABLE %I.%I OWNER TO %I', r.nspname, r.relname, '", split_platform_role!(), "');
             EXECUTE format('REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON %I.%I FROM %I',
                            r.nspname, r.relname, '", split_runtime_role!(), "');
             EXECUTE format('GRANT SELECT ON %I.%I TO %I', r.nspname, r.relname, '", split_runtime_role!(), "');
           END LOOP;
         END $$"
    ))
    .execute(&mut *target)
    .await?;
    for schema in schemas {
        // The blanket grant below also covers core views, which are read-only.
        let restrict_core_views = if *schema == "proxiima_core" {
            "IF to_regprocedure('proxiima_core.restrict_view_grants()') IS NOT NULL THEN
                   PERFORM proxiima_core.restrict_view_grants();
                 END IF;"
        } else {
            ""
        };
        let schema = ident(schema)?;
        let statement = SqlText::fill(
            "DO $$ BEGIN
               IF to_regnamespace('{schema}') IS NOT NULL THEN
                 EXECUTE 'GRANT USAGE ON SCHEMA {schema} TO {runtime}';
                 EXECUTE 'REVOKE CREATE ON SCHEMA {schema} FROM PUBLIC';
                 EXECUTE 'REVOKE CREATE ON SCHEMA {schema} FROM {runtime}';
                 EXECUTE 'GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {schema} TO {runtime}';
                 {restrict_core_views}
                 EXECUTE 'GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA {schema} TO {runtime}';
                 EXECUTE 'ALTER DEFAULT PRIVILEGES FOR ROLE {platform} IN SCHEMA {schema} GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {runtime}';
                 EXECUTE 'ALTER DEFAULT PRIVILEGES FOR ROLE {platform} IN SCHEMA {schema} GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO {runtime}';
               END IF;
             END $$",
            &[
                ("{restrict_core_views}", &SqlText::new(restrict_core_views)),
                ("{schema}", &SqlText::from(&schema)),
                ("{runtime}", &SqlText::from(&runtime)),
                ("{platform}", &SqlText::from(&platform)),
            ],
        );
        sqlx::raw_sql(statement).execute(&mut *target).await?;
    }
    sqlx::raw_sql(
        "CREATE SCHEMA IF NOT EXISTS _proxiima_test;
         CREATE TABLE _proxiima_test.split_roles_ready (singleton boolean PRIMARY KEY);
         INSERT INTO _proxiima_test.split_roles_ready VALUES (true)",
    )
    .execute(&mut *target)
    .await?;
    Ok(())
}

macro_rules! goal_reader_invalid_attributes {
    () => {
        "(rolcanlogin OR rolsuper OR rolbypassrls OR rolcreatedb OR rolcreaterole OR rolinherit OR rolreplication)"
    };
}

async fn split_roles_ready(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(concat!(
        "SELECT
           (SELECT count(*) = 2 FROM pg_authid
              WHERE rolname IN ($1, $2) AND rolcanlogin AND rolpassword = $3
                AND NOT (rolsuper OR rolbypassrls OR rolcreaterole OR rolcreatedb OR rolinherit))
           AND EXISTS (
             SELECT 1 FROM pg_roles WHERE rolname = 'proxiima_goal_reader' AND NOT ",
        goal_reader_invalid_attributes!(),
        ")
           AND
           (SELECT count(DISTINCT granted.oid) = 2 FROM pg_auth_members m
              JOIN pg_roles granted ON granted.oid = m.roleid
              JOIN pg_roles member ON member.oid = m.member
              WHERE member.rolname = $1
                AND granted.rolname IN ('proxiima_search', 'proxiima_goal_reader')
                AND NOT (m.admin_option OR m.inherit_option) AND m.set_option)
           AND NOT EXISTS (
             SELECT 1 FROM pg_auth_members m
              JOIN pg_roles granted ON granted.oid = m.roleid
              JOIN pg_roles member ON member.oid = m.member
              WHERE (member.rolname = $2
                      AND granted.rolname IN ($1, 'proxiima_search', 'proxiima_goal_reader'))
                 OR (member.rolname = $1 AND granted.rolname = $2))",
    ))
    .bind(SPLIT_PLATFORM_ROLE)
    .bind(SPLIT_RUNTIME_ROLE)
    .bind(SPLIT_ROLE_SCRAM_VERIFIER)
    .fetch_one(conn)
    .await
}

async fn ensure_split_roles(admin: &str) -> Result<(), sqlx::Error> {
    let mut conn = PgConnection::connect(admin).await?;
    if split_roles_ready(&mut conn).await? {
        return Ok(());
    }

    maybe_sweep(&mut conn).await?;
    ensure_split_roles_locked(&mut conn).await
}

async fn lock_role_catalog(
    conn: &mut PgConnection,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, sqlx::Error> {
    let mut transaction = conn
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    // Roles and this relation lock are shared across all databases in the cluster.
    sqlx::query("LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *transaction)
        .await?;
    Ok(transaction)
}

async fn ensure_split_roles_locked(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    let mut control = lock_role_catalog(conn).await?;
    // A concurrent caller may have committed the complete role setup.
    if !split_roles_ready(&mut control).await? {
        provision_split_roles(&mut control).await?;
    }
    control.commit().await
}

async fn provision_split_roles(control: &mut PgConnection) -> Result<(), sqlx::Error> {
    let platform = ident(SPLIT_PLATFORM_ROLE)?;
    let runtime = ident(SPLIT_RUNTIME_ROLE)?;
    for role in [SPLIT_PLATFORM_ROLE, SPLIT_RUNTIME_ROLE] {
        let mut statement = SqlText::new(
            "DO $$ BEGIN
               IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '",
        );
        statement
            .push(role)
            .push("') THEN\n                     CREATE ROLE ")
            .push_ident(&ident(role)?)
            .push(" LOGIN PASSWORD '")
            .push(SPLIT_ROLE_SCRAM_VERIFIER)
            .push(
                "'
                   NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOBYPASSRLS;
               ELSE
                 ALTER ROLE ",
            )
            .push_ident(&ident(role)?)
            .push(" LOGIN PASSWORD '")
            .push(SPLIT_ROLE_SCRAM_VERIFIER)
            .push(
                "'
                   NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOBYPASSRLS;
               END IF;
             END $$",
            );
        sqlx::raw_sql(statement).execute(&mut *control).await?;
    }
    ensure_goal_reader_role(control).await?;
    let search_membership = SqlText::fill(
        "GRANT proxiima_search TO {platform} WITH ADMIN FALSE, INHERIT FALSE, SET TRUE;
         REVOKE proxiima_search FROM {runtime};
         GRANT proxiima_goal_reader TO {platform} WITH ADMIN FALSE, INHERIT FALSE, SET TRUE;
         REVOKE proxiima_goal_reader FROM {runtime}",
        &[
            ("{platform}", &SqlText::from(&platform)),
            ("{runtime}", &SqlText::from(&runtime)),
        ],
    );
    sqlx::raw_sql(search_membership)
        .execute(&mut *control)
        .await?;
    // Neither fixture role may inherit membership from the other.
    for (member, role) in [(&runtime, &platform), (&platform, &runtime)] {
        let mut statement = SqlText::new("REVOKE ");
        statement.push_ident(role).push(" FROM ").push_ident(member);
        sqlx::raw_sql(statement).execute(&mut *control).await?;
    }
    Ok(())
}

/// `admin` retargeted at `database`, signing in as the fixture `role`.
///
/// `sqlx` gives a `user=` or `password=` query parameter precedence over the
/// authority, so an admin URL that carries its credentials there would turn
/// the "role" URL back into an admin connection and defeat the split. Both
/// parameters are dropped from the query before the role is set; every other
/// parameter (`sslmode`, `host`, `port`, `dbname`) stays.
fn role_url_from_admin(admin: &str, database: &str, role: &str) -> Result<url::Url, sqlx::Error> {
    let mut url = db_url_from_admin(admin, database)
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != QUERY_USER && key != QUERY_PASSWORD)
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    url.query_pairs_mut().extend_pairs(kept);
    url.set_username(role)
        .map_err(|()| sqlx::Error::Protocol("invalid fixture role".into()))?;
    url.set_password(Some(SPLIT_ROLE_PASSWORD))
        .map_err(|()| sqlx::Error::Protocol("invalid fixture password".into()))?;
    Ok(url)
}

/// A fresh database with the split platform/runtime roles, dropped on a
/// successful drop (kept after a panic, like [`DbGuard`]).
///
/// Boot the host with [`Self::runtime_url`] as its database URL and
/// [`Self::platform_url`] as its platform URL: migrations then run as the
/// NOSUPERUSER NOBYPASSRLS platform role, which owns every schema and ledger
/// it creates. On a database of [`Self::create`] or [`Self::from_template`]
/// the runtime role reaches them through the platform role's default
/// privileges — the shape the runtime RLS guard requires. On one of
/// [`Self::create_ungranted`] it reaches them once the migrate step grants it.
#[derive(Debug)]
#[must_use]
pub struct SplitRoleDb {
    guard: DbGuard,
    runtime_url: String,
    platform_url: String,
}

impl SplitRoleDb {
    /// Create `<prefix>_<uuid>` and provision the split roles on it
    /// ([`split_role_urls_for`] with `spiice_schemas`).
    ///
    /// # Errors
    /// Returns database creation or role provisioning errors; a database
    /// created before the failure is dropped.
    pub async fn create(prefix: &str, spiice_schemas: &[&str]) -> Result<Self, sqlx::Error> {
        let name = unique_db_name(prefix);
        create_db(&name).await?;
        let guard = DbGuard::adopt(name);
        let (runtime_url, platform_url) = split_role_urls_for(guard.name(), spiice_schemas).await?;
        Ok(Self {
            guard,
            runtime_url,
            platform_url,
        })
    }

    /// [`Self::create`] without the default privileges, to test a host's
    /// grant step (`runtime_grants(true)`): until the migrate step grants it,
    /// the runtime role may use the schema `public` and nothing else. The
    /// migration ledgers and spiice schemas are the migrate step's to make.
    ///
    /// # Errors
    /// Returns database creation or role provisioning errors; a database
    /// created before the failure is dropped.
    pub async fn create_ungranted(prefix: &str) -> Result<Self, sqlx::Error> {
        let name = unique_db_name(prefix);
        create_db(&name).await?;
        let guard = DbGuard::adopt(name);
        let (runtime_url, platform_url) =
            split_roles_ungranted(guard.name(), &try_admin_url()?).await?;
        Ok(Self {
            guard,
            runtime_url,
            platform_url,
        })
    }

    /// Clone `<prefix>_<uuid>` from the leased `template` and assert the split
    /// roles on the clone ([`split_role_urls_for`] with `spiice_schemas`).
    ///
    /// The clone half of a migrated, split-role template: build the template
    /// with the roles provisioned on its staging database
    /// ([`ensure_template_in`]), and the clone arrives with them prepared, so
    /// the call here re-asserts the shared roles and the database grant and
    /// returns early. A template built without the roles gets them
    /// provisioned on the clone, as [`Self::create`] does.
    ///
    /// Taking the [`TemplateLease`] rather than a name is what keeps the
    /// template from being collected between its build and this clone.
    ///
    /// ```compile_fail,E0308
    /// // A template name is not a lease.
    /// async fn clone() -> Result<(), sqlx::Error> {
    ///     let _ = proxiima_pg_testkit::SplitRoleDb::from_template("p", "a_template", &[]).await?;
    ///     Ok(())
    /// }
    /// ```
    ///
    /// # Errors
    /// Returns clone creation, role provisioning or schema-name errors; a
    /// clone created before the failure is dropped.
    pub async fn from_template(
        prefix: &str,
        template: &TemplateLease,
        spiice_schemas: &[&str],
    ) -> Result<Self, sqlx::Error> {
        let guard = DbGuard::adopt(create_db_from_template(prefix, template.name()).await?);
        let (runtime_url, platform_url) = split_role_urls_for(guard.name(), spiice_schemas).await?;
        Ok(Self {
            guard,
            runtime_url,
            platform_url,
        })
    }

    /// Database name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.guard.name()
    }

    /// URL for the runtime role: DML only, never an owner.
    #[must_use]
    pub fn runtime_url(&self) -> &str {
        &self.runtime_url
    }

    /// URL for the platform role: migrations and platform-scope maintenance.
    #[must_use]
    pub fn platform_url(&self) -> &str {
        &self.platform_url
    }

    /// Superuser URL for fixture setup and assertions outside RLS.
    #[must_use]
    pub fn admin_url(&self) -> String {
        db_url(self.guard.name())
    }

    /// Keep the database after drop, for inspection.
    pub fn keep(&mut self) {
        self.guard.keep();
    }
}

/// A host-selected family of templates for [`ensure_template_in`].
/// Families have no global registry.
///
/// ```compile_fail,E0451
/// // `new` is the only way in: a family is validated or it does not exist.
/// let _ = proxiima_pg_testkit::TemplateFamily { prefix: "proxiima_tmpl_core_".to_owned() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateFamily {
    prefix: String,
}

impl TemplateFamily {
    /// Validate a lowercase ASCII identifier prefix that starts with a letter
    /// and ends with an underscore.
    /// The prefix is at most 47 bytes and must be disjoint from the built-in families.
    ///
    /// # Errors
    ///
    /// Returns the first [`TemplateFamilyError`] `prefix` earns.
    pub fn new(prefix: &str) -> Result<Self, TemplateFamilyError> {
        if prefix.is_empty() {
            return Err(TemplateFamilyError::Empty);
        }
        if prefix.len() > MAX_FAMILY_PREFIX_BYTES {
            return Err(TemplateFamilyError::TooLong { len: prefix.len() });
        }
        if let Some(found) = prefix
            .chars()
            .find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_'))
        {
            return Err(TemplateFamilyError::InvalidCharacter { found });
        }
        if !prefix.starts_with(|c: char| c.is_ascii_lowercase()) {
            return Err(TemplateFamilyError::MustStartWithLetter);
        }
        if !prefix.ends_with('_') {
            return Err(TemplateFamilyError::MustEndWithUnderscore);
        }
        if let Some(reserved) = RESERVED_PREFIXES
            .into_iter()
            .find(|reserved| reserved.starts_with(prefix) || prefix.starts_with(reserved))
        {
            return Err(TemplateFamilyError::ReservedOverlap { reserved });
        }
        Ok(Self {
            prefix: prefix.to_owned(),
        })
    }

    /// The prefix every template of this family starts with.
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// Build the template name. The hash suffix keeps it outside the clone sweep.
    #[must_use]
    pub fn template_name(&self, hash: u64) -> String {
        format!("{}{hash:0TEMPLATE_HASH_DIGITS$x}", self.prefix)
    }

    /// An exact suffix also separates nested families.
    fn owns(&self, name: &str) -> bool {
        name.strip_prefix(self.prefix.as_str()).is_some_and(|hash| {
            hash.len() == TEMPLATE_HASH_DIGITS
                && hash
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
    }
}

/// Why [`TemplateFamily::new`] refused a prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateFamilyError {
    Empty,
    /// The prefix and hash would exceed the PostgreSQL identifier limit.
    TooLong {
        len: usize,
    },
    /// Not a lowercase ASCII letter, a digit or `_`.
    InvalidCharacter {
        found: char,
    },
    MustStartWithLetter,
    /// The trailing `_` keeps the prefix a whole name segment: the hash
    /// never fuses with the last word of it.
    MustEndWithUnderscore,
    /// Equal to, prefixed by, or a prefix of a family `ensure_template`
    /// collects (or of the staging prefix of a build).
    ReservedOverlap {
        reserved: &'static str,
    },
}

impl fmt::Display for TemplateFamilyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("template family prefix is empty"),
            Self::TooLong { len } => write!(
                f,
                "template family prefix is {len} bytes; at most {MAX_FAMILY_PREFIX_BYTES} fit \
                 beside the {TEMPLATE_HASH_DIGITS} hash digits in a 63-byte database name"
            ),
            Self::InvalidCharacter { found } => write!(
                f,
                "template family prefix holds {found:?}; only lowercase ASCII letters, digits and `_` are allowed"
            ),
            Self::MustStartWithLetter => {
                f.write_str("template family prefix must start with a lowercase ASCII letter")
            }
            Self::MustEndWithUnderscore => f.write_str("template family prefix must end with `_`"),
            Self::ReservedOverlap { reserved } => write!(
                f,
                "template family prefix overlaps the built-in prefix `{reserved}`: it must be neither equal to, prefixed by, nor a prefix of it"
            ),
        }
    }
}

impl std::error::Error for TemplateFamilyError {}

/// Ensure a pre-migrated template database exists.
///
/// Serialized by a session-scoped advisory lock on the admin DB. `build`
/// runs only when `template` did not already exist, against a
/// max-one-connection pool to a staging database. The template name becomes
/// visible only after the build succeeds, so failed or interrupted builds
/// cannot be reused as complete templates.
///
/// A success then drops the idle templates of `template`'s built-in family
/// (`proxiima_tmpl_{core,split}_`) other than `template`; a name in no
/// built-in family collects nothing. A host names its templates with
/// [`ensure_template_in`] instead, so that they are collected too.
///
/// # Errors
///
/// Returns admin connection/query errors, template creation errors,
/// template connection errors, or errors returned by `build`.
pub async fn ensure_template<F, Fut>(template: &str, build: F) -> Result<(), sqlx::Error>
where
    F: FnOnce(PgPool) -> Fut,
    Fut: Future<Output = Result<(), sqlx::Error>>,
{
    ensure_template_collecting(template, None, build)
        .await?
        .release()
        .await
}

/// [`ensure_template`] for the template `family` names `hash`:
/// `<prefix><hash:016x>`, returned inside a [`TemplateLease`]. Builds it at
/// most once per server; after a success the idle templates of `family` other
/// than this one are dropped, and no other family's.
///
/// The lease keeps the template from being collected until the caller has
/// cloned it ([`SplitRoleDb::from_template`]) and released the lease.
///
/// A template is a function of what built it, so the host derives `hash` from
/// everything `build` consumes (`proxiima::testkit::HostTemplate` does this
/// for migrators) and a changed input is a new template. The old one is
/// dropped once nothing is connected to it; two checkouts with different
/// hashes in one family evict each other's idle template, and the loser
/// rebuilds.
///
/// ```compile_fail,E0308
/// // The family is a validated type, never a raw prefix.
/// let _ = proxiima_pg_testkit::ensure_template_in("proxiima_tmpl_core_", 1, |_| async { Ok(()) });
/// ```
///
/// # Errors
///
/// As [`ensure_template`].
pub async fn ensure_template_in<F, Fut>(
    family: &TemplateFamily,
    hash: u64,
    build: F,
) -> Result<TemplateLease, sqlx::Error>
where
    F: FnOnce(PgPool) -> Fut,
    Fut: Future<Output = Result<(), sqlx::Error>>,
{
    ensure_template_collecting(&family.template_name(hash), Some(family), build).await
}

/// A hold on a template database, from the call that ensured it until its
/// clone exists.
///
/// The collection that [`ensure_template_in`] and [`drop_stale_templates_in`]
/// run drops every idle template of a family but one, so a template that was
/// just ensured is a candidate until it is cloned. The lease is a shared
/// session advisory lock on the template, taken before the template is looked
/// for and kept on the admin connection stored here. Collection takes the same
/// key exclusively and skips a template it cannot lock; it drops without
/// `FORCE`, so a session that connected after its idle check keeps the
/// database too.
///
/// [`Self::release`] gives the lock up at once. Dropping the lease closes the
/// connection, and Postgres releases the lock when it notices.
///
/// Like the build lock, the lease is an advisory lock in the admin database:
/// a collection run through an admin URL that names another database on the
/// same server does not see it.
///
/// ```compile_fail,E0451
/// // A lease exists only because a template was ensured: none is forged.
/// let _ = proxiima_pg_testkit::TemplateLease { name: String::new(), conn: todo!() };
/// ```
#[derive(Debug)]
#[must_use = "the template may be collected as soon as the lease is gone"]
pub struct TemplateLease {
    name: String,
    conn: PgConnection,
}

impl TemplateLease {
    /// The leased template database.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Give the lease up: the template is a collection candidate again.
    ///
    /// # Errors
    ///
    /// Returns the unlock or close error of the admin connection.
    pub async fn release(mut self) -> Result<(), sqlx::Error> {
        let unlocked = sqlx::query("SELECT pg_advisory_unlock_shared($1)")
            .bind(lease_key(&self.name))
            .execute(&mut self.conn)
            .await;
        let closed = self.conn.close().await;
        unlocked?;
        closed
    }
}

/// The advisory-lock key of a template's lease: distinct from the build lock
/// (`advisory_lock_key(template)`), which only serializes builds.
fn lease_key(template: &str) -> i64 {
    advisory_lock_key(&format!("_proxiima_test.lease:{template}"))
}

/// Drop the idle templates of `family` other than the one `keep` names,
/// without building: [`ensure_template_in`]'s collection, for a process that
/// wants it alone. Never touches a database outside `family`.
///
/// # Errors
///
/// Returns admin connection or catalog errors. Individual drop failures
/// are logged and skipped.
pub async fn drop_stale_templates_in(
    family: &TemplateFamily,
    keep: u64,
) -> Result<usize, sqlx::Error> {
    let mut conn = connect_admin().await?;
    let dropped = drop_stale_in_family_on(&mut conn, family, &family.template_name(keep)).await?;
    conn.close().await?;
    Ok(dropped)
}

/// The body of [`ensure_template`] and [`ensure_template_in`]. `family` is
/// `None` for a template named by hand, whose built-in family (if any) is
/// read off its name. The returned lease is held on `conn`.
// Build in staging under a lock. Publish only on success and keep a lease until the clone exists.
async fn ensure_template_collecting<F, Fut>(
    template: &str,
    family: Option<&TemplateFamily>,
    build: F,
) -> Result<TemplateLease, sqlx::Error>
where
    F: FnOnce(PgPool) -> Fut,
    Fut: Future<Output = Result<(), sqlx::Error>>,
{
    let mut conn = connect_admin().await?;
    let lock_key = advisory_lock_key(template);

    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(lock_key)
        .execute(&mut conn)
        .await?;

    let result = async {
        // The lease comes before the look: a collection that is dropping this
        // very template holds the key until it is gone, and then the template
        // is built again instead of being found and lost.
        sqlx::query("SELECT pg_advisory_lock_shared($1)")
            .bind(lease_key(template))
            .execute(&mut conn)
            .await?;
        let exists = database_exists_on(&mut conn, template).await?;

        if exists {
            return Ok(());
        }

        let staging = unique_db_name("proxiima_tmpl_build");
        let mut create = SqlText::new("CREATE DATABASE ");
        create.push_ident(&ident(&staging)?);
        sqlx::raw_sql(create).execute(&mut conn).await?;
        record_new_db(&mut conn, &staging).await?;

        let build_result: Result<(), sqlx::Error> = async {
            let pool = PgPoolOptions::new()
                .max_connections(1)
                .connect(&db_url(&staging))
                .await?;
            let outcome = build(pool.clone()).await;
            pool.close().await;
            outcome?;
            let mut rename = SqlText::new("ALTER DATABASE ");
            rename
                .push_ident(&ident(&staging)?)
                .push(" RENAME TO ")
                .push_ident(&ident(template)?);
            sqlx::raw_sql(rename).execute(&mut conn).await?;
            unrecord_db(&mut conn, &staging).await?;
            Ok(())
        }
        .await;
        if build_result.is_err()
            && let Err(error) = drop_db_on(&mut conn, &staging).await
        {
            tracing::warn!(database = staging, %error, "failed to clean up incomplete test template");
        }
        build_result
    }
    .await;

    if result.is_ok() {
        let collected = match family {
            Some(family) => drop_stale_in_family_on(&mut conn, family, template).await,
            None => drop_stale_templates_on(&mut conn, template).await,
        };
        if let Err(error) = collected {
            tracing::warn!(template, %error, "failed to drop stale test templates");
        }
    }

    let unlocked = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(lock_key)
        .execute(&mut conn)
        .await
        .map(|_| ());

    match result.and(unlocked) {
        Ok(()) => Ok(TemplateLease {
            name: template.to_owned(),
            conn,
        }),
        Err(error) => {
            // Closing the connection also gives up the lease.
            let _ = conn.close().await;
            Err(error)
        }
    }
}

/// Drop idle `proxiima_tmpl_{core,split}_*` databases of `keep`'s
/// family other than `keep`.
///
/// No-op when `keep` is not a core/split template name. Called from
/// [`ensure_template`]; exposed so a process can GC without rebuilding.
///
/// # Errors
///
/// Returns admin connection or catalog errors. Individual drop failures
/// are logged and skipped.
pub async fn drop_stale_templates(keep: &str) -> Result<usize, sqlx::Error> {
    let mut conn = connect_admin().await?;
    let dropped = drop_stale_templates_on(&mut conn, keep).await?;
    conn.close().await?;
    Ok(dropped)
}

/// How the server copies a template into a clone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloneCopy {
    /// The server's own choice: since `PostgreSQL` 15 block by block through
    /// the WAL.
    ServerDefault,
    /// Whole files, between two forced checkpoints.
    Files,
}

impl CloneCopy {
    /// A checkpoint writes what every test has unwritten. With `fsync` on it
    /// then waits for the disk, and the other tests with it.
    const fn for_server(fsync: bool, version_num: i32) -> Self {
        if !fsync && version_num >= FIRST_VERSION_WITH_STRATEGY {
            Self::Files
        } else {
            Self::ServerDefault
        }
    }

    async fn on(conn: &mut PgConnection) -> Result<Self, sqlx::Error> {
        let (fsync, version_num) = sqlx::query_as(
            "SELECT current_setting('fsync')::boolean,
                    current_setting('server_version_num')::integer",
        )
        .fetch_one(conn)
        .await?;
        Ok(Self::for_server(fsync, version_num))
    }

    fn statement(self, name: &str, template: &str) -> Result<SqlText, sqlx::Error> {
        let mut statement = SqlText::new("CREATE DATABASE ");
        statement
            .push_ident(&ident(name)?)
            .push(" TEMPLATE ")
            .push_ident(&ident(template)?);
        match self {
            Self::ServerDefault => {}
            Self::Files => {
                statement.push(" STRATEGY FILE_COPY");
            }
        }
        Ok(statement)
    }
}

/// Create a unique database cloned from `template`.
///
/// Retries the transient `55006` source-template-accessed error raised
/// when concurrent test processes clone the same template.
///
/// # Errors
///
/// Returns admin connection errors, non-retryable `CREATE DATABASE`
/// errors, or the last retryable error after retries are exhausted.
pub async fn create_db_from_template(prefix: &str, template: &str) -> Result<String, sqlx::Error> {
    let name = unique_db_name(prefix);
    create_named_db_from_template(&name, template).await?;
    Ok(name)
}

/// [`create_db_from_template`] under a caller-chosen `name`: the drop-in
/// for [`create_db`] when the caller already holds the name.
///
/// # Errors
///
/// As [`create_db_from_template`].
pub async fn create_named_db_from_template(name: &str, template: &str) -> Result<(), sqlx::Error> {
    let mut conn = connect_admin().await?;
    let statement = CloneCopy::on(&mut conn).await?.statement(name, template)?;
    let mut last_error = None;

    for _ in 0..DROP_RETRIES {
        match sqlx::raw_sql(statement.clone()).execute(&mut conn).await {
            Ok(_) => {
                record_new_db(&mut conn, name).await?;
                conn.close().await?;
                return Ok(());
            }
            Err(err) if is_sqlstate(&err, SQLSTATE_DATABASE_ACCESSED) => {
                last_error = Some(err);
                tokio::time::sleep(DROP_RETRY_DELAY).await;
            }
            Err(err) => return Err(err),
        }
    }

    let _ = conn.close().await;
    Err(last_error.unwrap_or_else(|| {
        sqlx::Error::Protocol(
            "create_db_from_template exhausted retries with no recorded error".into(),
        )
    }))
}

/// Whether the server holds a database named `name`.
///
/// # Errors
///
/// Returns admin connection or query errors.
pub async fn database_exists(name: &str) -> Result<bool, sqlx::Error> {
    let mut conn = connect_admin().await?;
    let exists = database_exists_on(&mut conn, name).await?;
    conn.close().await?;
    Ok(exists)
}

/// Wait until nobody is connected to `name`, as collection sees it.
///
/// `PgConnection::close` can return before Postgres drops the session from
/// the catalog, so collection that keys off idle detection must wait here
/// rather than sleep a fixed interval.
///
/// # Errors
///
/// Returns admin connection or query errors, or a protocol error if a
/// session is still listed after five seconds.
pub async fn wait_until_database_idle(name: &str) -> Result<(), sqlx::Error> {
    let mut conn = connect_admin().await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let live: bool = sqlx::query_scalar(concat!("SELECT ", database_in_use!("$1")))
            .bind(name)
            .fetch_one(&mut conn)
            .await?;
        if !live {
            conn.close().await?;
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            conn.close().await?;
            return Err(sqlx::Error::Protocol(format!(
                "database {name} still has a backend after close"
            )));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn database_exists_on(conn: &mut PgConnection, name: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)")
        .bind(name)
        .fetch_one(conn)
        .await
}

/// Drop one test database, terminating leftover backends.
///
/// Uses `DROP DATABASE … WITH (FORCE)` (Postgres 13+). A missing database
/// is success. The tracking row is removed whether or not the catalog
/// still had the name.
///
/// # Errors
///
/// Returns admin connection errors, non-`IF EXISTS` drop errors, or
/// connection close errors.
pub async fn drop_db(name: &str) -> Result<(), sqlx::Error> {
    let mut conn = connect_admin().await?;
    drop_db_on(&mut conn, name).await?;
    conn.close().await?;
    Ok(())
}

/// Sweep clones left by earlier test processes.
///
/// Called automatically from the first admin operation. Safe to invoke
/// by hand. Idle `psql` sessions keep a database (it is visible in
/// `pg_stat_activity`). Tracked rows younger than five minutes
/// are kept even with nobody connected: nextest starts many binaries against
/// one Postgres, and `created_at < this_process_start` would otherwise
/// `DROP DATABASE` a sibling's clone in the window between
/// [`create_db`] and its first connection.
///
/// # Errors
///
/// Returns admin connection or catalog errors. Individual drop failures
/// are logged and skipped.
pub async fn sweep_stale_test_dbs() -> Result<usize, sqlx::Error> {
    let mut conn = connect_admin().await?;
    let dropped = sweep_stale_on(&mut conn).await?;
    conn.close().await?;
    Ok(dropped)
}

async fn connect_admin() -> Result<PgConnection, sqlx::Error> {
    let mut conn = PgConnection::connect(&try_admin_url()?).await?;
    maybe_sweep(&mut conn).await?;
    Ok(conn)
}

async fn maybe_sweep(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    if SWEEP_DONE.load(Ordering::Acquire) {
        return Ok(());
    }
    let dropped = sweep_stale_on(conn).await?;
    if dropped > 0 {
        tracing::info!(dropped, "swept leftover test databases");
    }
    SWEEP_DONE.store(true, Ordering::Release);
    Ok(())
}

async fn process_start(conn: &mut PgConnection) -> Result<OffsetDateTime, sqlx::Error> {
    if let Some(start) = PROCESS_START.get() {
        return Ok(*start);
    }
    let now: OffsetDateTime = sqlx::query_scalar("SELECT now()")
        .fetch_one(&mut *conn)
        .await?;
    Ok(*PROCESS_START.get_or_init(|| now))
}

async fn ensure_catalog(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    if CATALOG_READY.load(Ordering::Acquire) {
        return Ok(());
    }
    let lock_key = advisory_lock_key("_proxiima_test.catalog");
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(lock_key)
        .execute(&mut *conn)
        .await?;
    let result: Result<(), sqlx::Error> = async {
        ensure_search_role(conn).await?;
        sqlx::query("CREATE SCHEMA IF NOT EXISTS _proxiima_test")
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS _proxiima_test.databases (
                db_name text PRIMARY KEY,
                created_at timestamptz NOT NULL DEFAULT now()
            )",
        )
        .execute(&mut *conn)
        .await?;
        Ok(())
    }
    .await;
    let unlock = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(lock_key)
        .execute(&mut *conn)
        .await;
    result?;
    unlock?;
    CATALOG_READY.store(true, Ordering::Release);
    Ok(())
}

async fn ensure_search_role(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    if search_roles_ready(conn).await? {
        return Ok(());
    }

    let mut roles = lock_role_catalog(conn).await?;
    if !search_roles_ready(&mut roles).await? {
        provision_search_roles(&mut roles).await?;
    }
    roles.commit().await
}

async fn search_roles_ready(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'proxiima_search'
                   AND NOT (rolcanlogin OR rolsuper OR rolbypassrls OR rolcreatedb OR rolcreaterole OR rolinherit))
            AND EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'proxiima_goal_reader' AND NOT ",
        goal_reader_invalid_attributes!(),
        ")"
    ))
    .fetch_one(conn)
    .await
}

async fn provision_search_roles(roles: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'proxiima_search') THEN
             CREATE ROLE proxiima_search NOLOGIN NOSUPERUSER NOBYPASSRLS
               NOCREATEDB NOCREATEROLE NOINHERIT;
           ELSE
             ALTER ROLE proxiima_search NOLOGIN NOSUPERUSER NOBYPASSRLS
               NOCREATEDB NOCREATEROLE NOINHERIT;
           END IF;
         END $$",
    )
    .execute(&mut *roles)
    .await?;
    ensure_goal_reader_role(roles).await
}

/// Provision the fixed, read-only role used by goal-read security-definer
/// functions. The caller remains responsible for granting it only to the
/// platform role; runtime roles must never receive this membership.
///
/// # Errors
///
/// Returns the `PostgreSQL` error from role creation or normalization.
async fn ensure_goal_reader_role(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query(concat!(
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'proxiima_goal_reader') THEN
               CREATE ROLE proxiima_goal_reader NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION;
           ELSIF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'proxiima_goal_reader' AND ",
        goal_reader_invalid_attributes!(),
        ") THEN
               ALTER ROLE proxiima_goal_reader NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION;
           END IF;
         END $$"
    ))
    .execute(&mut *conn)
    .await
    .map(|_| ())
}

/// Grant `proxiima_goal_reader` to one platform fixture role with explicit,
/// non-inheriting `SET ROLE` membership. Runtime roles must never receive this
/// membership.
///
/// # Errors
///
/// Returns the `PostgreSQL` error from role provisioning or membership grant.
pub async fn provision_goal_reader(
    target: &PgPool,
    platform_role: &str,
    runtime_role: &str,
) -> Result<(), sqlx::Error> {
    let mut conn = connect_admin().await?;
    let mut roles = lock_role_catalog(&mut conn).await?;
    ensure_goal_reader_role(&mut roles).await?;
    let mut statement = SqlText::new("GRANT proxiima_goal_reader TO ");
    statement
        .push_ident(&ident(platform_role)?)
        .push(" WITH ADMIN FALSE, INHERIT FALSE, SET TRUE");
    sqlx::raw_sql(statement).execute(&mut *roles).await?;
    roles.commit().await?;
    let mut target_connection = target.acquire().await?;
    let runtime = ident(runtime_role)?;
    let mut defaults = SqlText::new(
        "ALTER DEFAULT PRIVILEGES FOR ROLE proxiima_goal_reader
           GRANT EXECUTE ON FUNCTIONS TO ",
    );
    defaults
        .push_ident(&runtime)
        .push(
            ";
         DO $grant_goal_reader$ DECLARE reader_function regprocedure;
         BEGIN
           FOR reader_function IN
             SELECT oid FROM pg_proc WHERE proowner = 'proxiima_goal_reader'::regrole
           LOOP
             EXECUTE format('GRANT EXECUTE ON FUNCTION %s TO ",
        )
        .push_ident(&runtime)
        .push(
            "', reader_function);
           END LOOP;
         END $grant_goal_reader$",
        );
    sqlx::raw_sql(defaults)
        .execute(&mut *target_connection)
        .await
        .map(|_| ())
}

async fn record_db(conn: &mut PgConnection, name: &str) -> Result<(), sqlx::Error> {
    ensure_catalog(conn).await?;
    sqlx::query(
        "INSERT INTO _proxiima_test.databases (db_name) VALUES ($1)
         ON CONFLICT (db_name) DO NOTHING",
    )
    .bind(name)
    .execute(&mut *conn)
    .await?;
    let mut target = PgConnection::connect(&db_url(name)).await?;
    sqlx::query("GRANT USAGE ON SCHEMA public TO proxiima_search, proxiima_goal_reader")
        .execute(&mut target)
        .await?;
    target.close().await?;
    Ok(())
}

/// Clean up a clone if registration fails. The UUID sweep covers surviving untracked fixture names.
async fn record_new_db(conn: &mut PgConnection, name: &str) -> Result<(), sqlx::Error> {
    if let Err(error) = record_db(conn, name).await {
        if let Err(cleanup_error) = drop_db_on(conn, name).await {
            tracing::warn!(database = name, %cleanup_error, "failed to clean up an unregistered test clone");
        }
        return Err(error);
    }
    Ok(())
}

async fn unrecord_db(conn: &mut PgConnection, name: &str) -> Result<(), sqlx::Error> {
    ensure_catalog(conn).await?;
    sqlx::query("DELETE FROM _proxiima_test.databases WHERE db_name = $1")
        .bind(name)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn drop_db_on(conn: &mut PgConnection, name: &str) -> Result<(), sqlx::Error> {
    let mut drop = SqlText::new("DROP DATABASE IF EXISTS ");
    drop.push_ident(&ident(name)?).push(" WITH (FORCE)");
    match sqlx::raw_sql(drop).execute(&mut *conn).await {
        Ok(_) => {}
        Err(err) if is_sqlstate(&err, SQLSTATE_UNDEFINED_DATABASE) => {}
        Err(err) => return Err(err),
    }
    unrecord_db(conn, name).await?;
    Ok(())
}

// `Proxiima.Repository.staleCloneCollectible`. Sweep tracked clones and untracked fixture names.
// PostgreSQL rechecks for live clients when dropping each candidate.
async fn sweep_stale_on(conn: &mut PgConnection) -> Result<usize, sqlx::Error> {
    ensure_catalog(conn).await?;
    let start = process_start(conn).await?;
    let now: OffsetDateTime = sqlx::query_scalar("SELECT now()")
        .fetch_one(&mut *conn)
        .await?;
    let tracked_cutoff = now - UNTRACKED_GRACE;
    let cutoff = start - UNTRACKED_GRACE;
    let tracked: Vec<String> = sqlx::query_scalar(concat!(
        "SELECT d.db_name FROM _proxiima_test.databases d
         WHERE d.created_at < $1
           AND NOT ",
        database_in_use!("d.db_name")
    ))
    .bind(tracked_cutoff)
    .fetch_all(&mut *conn)
    .await?;
    let untracked: Vec<String> = sqlx::query_scalar(concat!(
        "SELECT datname FROM pg_database
         WHERE datistemplate = false
           AND datname <> current_database()
           AND (
             datname LIKE 'proxiima\\_%' ESCAPE '\\'
             OR datname LIKE 'pub\\_%' ESCAPE '\\'
           )
           AND NOT ",
        database_in_use!("pg_database.datname")
    ))
    .fetch_all(&mut *conn)
    .await?;

    let mut names = tracked;
    for name in untracked {
        if name_is_stale_clone(&name, cutoff) && !names.contains(&name) {
            names.push(name);
        }
    }

    let mut dropped = 0;
    for name in names {
        match drop_unused_db_on(conn, &name).await {
            Ok(true) => dropped += 1,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(database = name, %error, "sweep failed to drop leftover test database");
            }
        }
    }
    Ok(dropped)
}

async fn drop_stale_templates_on(
    conn: &mut PgConnection,
    keep: &str,
) -> Result<usize, sqlx::Error> {
    let Some(family) = template_family(keep) else {
        return Ok(0);
    };
    drop_idle_templates_on(conn, family, |_| true, keep).await
}

async fn drop_stale_in_family_on(
    conn: &mut PgConnection,
    family: &TemplateFamily,
    keep: &str,
) -> Result<usize, sqlx::Error> {
    drop_idle_templates_on(conn, family.prefix(), |name| family.owns(name), keep).await
}

/// Drop every idle database starting with `prefix` that `owned` accepts,
/// except `keep`. The `LIKE` narrows the catalog scan; `owned` is the
/// family's own definition of a member.
async fn drop_idle_templates_on(
    conn: &mut PgConnection,
    prefix: &str,
    owned: impl Fn(&str) -> bool,
    keep: &str,
) -> Result<usize, sqlx::Error> {
    let pattern = format!("{}%", prefix.replace('_', r"\_"));
    let stale: Vec<String> = sqlx::query_scalar(concat!(
        "SELECT datname FROM pg_database
         WHERE datname LIKE $1 ESCAPE '\\'
           AND datname <> $2
           AND datistemplate = false
           AND NOT ",
        database_in_use!("pg_database.datname")
    ))
    .bind(&pattern)
    .bind(keep)
    .fetch_all(&mut *conn)
    .await?;

    let mut dropped = 0;
    for name in stale.into_iter().filter(|name| owned(name)) {
        match drop_unleased_on(conn, &name).await {
            Ok(true) => dropped += 1,
            // Leased or in use: someone is about to clone it, or is using it.
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(database = name, %error, "failed to drop stale test template");
            }
        }
    }
    if dropped > 0 {
        tracing::info!(keep, dropped, "dropped stale test templates");
    }
    Ok(dropped)
}

/// Drop the template `name` unless it is leased ([`TemplateLease`]) or in
/// use. `false` is a skip, not a failure.
// `Proxiima.Repository.collectTemplate`.
async fn drop_unleased_on(conn: &mut PgConnection, name: &str) -> Result<bool, sqlx::Error> {
    let key = lease_key(name);
    let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(key)
        .fetch_one(&mut *conn)
        .await?;
    if !free {
        return Ok(false);
    }
    let dropped = drop_unused_db_on(conn, name).await;
    let unlocked = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .execute(&mut *conn)
        .await;
    let dropped = dropped?;
    unlocked?;
    Ok(dropped)
}

/// `DROP DATABASE` without `FORCE`: a database somebody is connected to is
/// kept (`false`), also when they connected after the caller looked.
async fn drop_unused_db_on(conn: &mut PgConnection, name: &str) -> Result<bool, sqlx::Error> {
    let mut drop = SqlText::new("DROP DATABASE IF EXISTS ");
    drop.push_ident(&ident(name)?);
    match sqlx::raw_sql(drop).execute(&mut *conn).await {
        Ok(_) => {}
        Err(err) if is_sqlstate(&err, SQLSTATE_DATABASE_ACCESSED) => return Ok(false),
        Err(err) if is_sqlstate(&err, SQLSTATE_UNDEFINED_DATABASE) => {}
        Err(err) => return Err(err),
    }
    unrecord_db(conn, name).await?;
    Ok(true)
}

fn template_family(name: &str) -> Option<&'static str> {
    BUILTIN_FAMILIES
        .into_iter()
        .find(|prefix| name.starts_with(prefix))
}

fn name_is_stale_clone(name: &str, older_than: OffsetDateTime) -> bool {
    let Some(suffix) = name.rsplit('_').next() else {
        return false;
    };
    let Ok(uuid) = Uuid::parse_str(suffix) else {
        return false;
    };
    let Some(timestamp) = uuid.get_timestamp() else {
        return false;
    };
    let (seconds, nanos) = timestamp.to_unix();
    let Ok(seconds) = i64::try_from(seconds) else {
        return false;
    };
    let Ok(created) = OffsetDateTime::from_unix_timestamp(seconds) else {
        return false;
    };
    let created = created + time::Duration::nanoseconds(i64::from(nanos));
    created < older_than
}

/// `name` as a quoted identifier, or the protocol error that refuses it.
fn ident(name: &str) -> Result<PgIdent, sqlx::Error> {
    PgIdent::quoted(name).map_err(|error| sqlx::Error::Protocol(error.to_string()))
}

fn advisory_lock_key(input: &str) -> i64 {
    let hash = fnv1a64(input.as_bytes());
    i64::from_be_bytes(hash.to_be_bytes())
}

fn is_sqlstate(err: &sqlx::Error, expected: &str) -> bool {
    match err {
        sqlx::Error::Database(db_err) => db_err.code().is_some_and(|code| code == expected),
        _ => false,
    }
}

/// The test server's connection slots and how many are in use.
///
/// Every test process nextest runs at once shares one server's
/// `max_connections`, less the slots reserved for superusers. A test whose
/// pool cannot open a connection sees `PoolTimedOut` after the acquire
/// timeout, because the pool retries a refused connect (SQLSTATE 53300)
/// until then. [`describe_connection_error`] attaches this to such an error
/// so the failure names the resource instead of only the timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectionBudget {
    /// `max_connections`.
    pub max_connections: i64,
    /// `superuser_reserved_connections`.
    pub superuser_reserved: i64,
    /// `reserved_connections` (Postgres 16+, otherwise 0).
    pub reserved: i64,
    /// Client backends connected to the server, every database included.
    pub client_backends: i64,
    /// The client backends of roles that are not superusers: the ones the
    /// reserved slots are not kept for.
    pub non_superuser_backends: i64,
}

impl fmt::Display for ConnectionBudget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "max_connections={} (superuser_reserved_connections={}, reserved_connections={}); \
             {} client backends connected, {} of them non-superuser",
            self.max_connections,
            self.superuser_reserved,
            self.reserved,
            self.client_backends,
            self.non_superuser_backends
        )
    }
}

/// Read the test server's [`ConnectionBudget`] over one admin connection.
///
/// # Errors
///
/// Returns the admin URL's configuration error, or the connection or query
/// error.
pub async fn connection_budget() -> Result<ConnectionBudget, sqlx::Error> {
    let mut conn = PgConnection::connect(&try_admin_url()?).await?;
    let (max_connections, superuser_reserved, reserved, client_backends, non_superuser_backends) =
        sqlx::query_as::<_, (i64, i64, i64, i64, i64)>(
            "SELECT current_setting('max_connections')::bigint,
                    current_setting('superuser_reserved_connections')::bigint,
                    coalesce(current_setting('reserved_connections', true), '0')::bigint,
                    count(*)::bigint,
                    count(*) FILTER (WHERE NOT coalesce(r.rolsuper, false))::bigint
               FROM pg_stat_activity AS a LEFT JOIN pg_roles AS r ON r.oid = a.usesysid
              WHERE a.backend_type = 'client backend'",
        )
        .fetch_one(&mut conn)
        .await?;
    conn.close().await?;
    Ok(ConnectionBudget {
        max_connections,
        superuser_reserved,
        reserved,
        client_backends,
        non_superuser_backends,
    })
}

/// Whether an error's text reads as the server or a pool running out of
/// connections: a pool timeout, or a connect refused for lack of slots.
#[must_use]
pub fn is_connection_exhaustion(message: &str) -> bool {
    [
        "pool timed out while waiting for an open connection",
        "too many clients already",
        "remaining connection slots are reserved",
        "too many connections for",
        "53300",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// `context: error`, followed by the server's [`ConnectionBudget`] when the
/// error reads as connection exhaustion ([`is_connection_exhaustion`]).
///
/// For a fixture's panic message: a boot that timed out on its pool then
/// says how full the server was, which separates a server out of
/// connections from an operation that stalled for another reason. The
/// budget is read over a superuser admin connection, which the reserved
/// slots normally still admit; when even that fails, the message says so.
pub async fn describe_connection_error(context: &str, error: &dyn fmt::Display) -> String {
    let message = format!("{context}: {error}");
    if !is_connection_exhaustion(&message) {
        return message;
    }
    match connection_budget().await {
        Ok(budget) => format!("{message}; test server: {budget}"),
        Err(budget_error) => {
            format!("{message}; test server connection budget unavailable: {budget_error}")
        }
    }
}

#[cfg(test)]
mod tests;
