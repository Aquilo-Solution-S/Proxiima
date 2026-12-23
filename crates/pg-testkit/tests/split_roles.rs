use proxiima_core::SqlText;
use proxiima_pg_testkit::{
    DbGuard, SplitRoleDb, create_db, db_url, split_role_urls_for, unique_db_name,
};
use sqlx::{Connection, PgConnection};

async fn admin_database() -> (DbGuard, PgConnection) {
    let name = unique_db_name("proxiima_test_split_roles");
    create_db(&name).await.expect("create cutover database");
    let guard = DbGuard::adopt(name);
    let admin = PgConnection::connect(&db_url(guard.name()))
        .await
        .expect("connect as admin");
    (guard, admin)
}

async fn assert_ledger_access(
    ledger: &'static str,
    runtime: &mut PgConnection,
    platform: &mut PgConnection,
) {
    let platform_owns: bool = sqlx::query_scalar(
        "SELECT pg_get_userbyid(relowner) = current_user
           FROM pg_class WHERE oid = $1::regclass",
    )
    .bind(ledger)
    .fetch_one(&mut *platform)
    .await
    .expect("ledger ownership");
    assert!(platform_owns, "platform must own {ledger}");

    let mut preserved = SqlText::new(
        "SELECT version = 17 AND description = 'before split'
                AND installed_on = '2020-01-01 00:00:00+00'::timestamptz
                AND success AND checksum = decode('abcd', 'hex')
                AND execution_time = 42 FROM ",
    );
    preserved.push(ledger);
    let rows: Vec<bool> = sqlx::query_scalar(preserved)
        .fetch_all(&mut *runtime)
        .await
        .expect("runtime reads existing ledger");
    assert_eq!(rows, [true], "cutover must preserve {ledger}");

    let mut insert = SqlText::new("INSERT INTO ");
    insert.push(ledger).push(
        " (version, description, success, checksum, execution_time)
         VALUES (18, 'after split', true, decode('cdef', 'hex'), 43)",
    );
    sqlx::query(insert)
        .execute(&mut *platform)
        .await
        .expect("platform records the next migration");

    let statements = [
        ("INSERT INTO ", " SELECT * FROM ", " WHERE false"),
        ("UPDATE ", " SET description = 'runtime mutation'", ""),
        ("DELETE FROM ", "", ""),
        ("TRUNCATE ", "", ""),
    ];
    for (head, middle, tail) in statements {
        let mut statement = SqlText::new(head);
        statement.push(ledger).push(middle);
        if !tail.is_empty() {
            statement.push(ledger).push(tail);
        }
        let error = sqlx::query(statement)
            .execute(&mut *runtime)
            .await
            .expect_err("runtime ledger writes must be refused");
        assert_eq!(
            error
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code),
            Some("42501".into()),
            "runtime must have read-only access to {ledger}: {error}"
        );
    }
    let mut count = SqlText::new("SELECT count(*) FROM ");
    count.push(ledger);
    let count: i64 = sqlx::query_scalar(count)
        .fetch_one(&mut *runtime)
        .await
        .expect("runtime reads both migrations");
    assert_eq!(count, 2, "runtime writes must not alter {ledger}");
}

#[tokio::test]
async fn split_roles_transfer_all_existing_public_migration_ledgers() {
    // Establish the shared fixture roles before seeding the old runtime grants.
    let _roles = SplitRoleDb::create("proxiima_test_split_role_seed", &[])
        .await
        .expect("provision reusable fixture roles");
    let (guard, mut admin) = admin_database().await;
    sqlx::raw_sql(
        r#"CREATE TABLE public._sqlx_migrations_custom (
               version bigint PRIMARY KEY, description text NOT NULL,
               installed_on timestamptz NOT NULL DEFAULT now(), success boolean NOT NULL,
               checksum bytea NOT NULL, execution_time bigint NOT NULL
           );
           INSERT INTO public._sqlx_migrations_custom
               VALUES (17, 'before split', '2020-01-01 00:00:00+00', true, decode('abcd', 'hex'), 42);
           CREATE TABLE public."_sqlx_migrations_custom""quoted"
               (LIKE public._sqlx_migrations_custom INCLUDING ALL);
           INSERT INTO public."_sqlx_migrations_custom""quoted"
               SELECT * FROM public._sqlx_migrations_custom;
           CREATE TABLE public._sqlx_migrations
               (LIKE public._sqlx_migrations_custom INCLUDING ALL);
           INSERT INTO public._sqlx_migrations SELECT * FROM public._sqlx_migrations_custom;
           CREATE TABLE public._sqlx_migrations_proxiima_example
               (LIKE public._sqlx_migrations_custom INCLUDING ALL);
           INSERT INTO public._sqlx_migrations_proxiima_example SELECT * FROM public._sqlx_migrations_custom;
           GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON
               public._sqlx_migrations_custom, public."_sqlx_migrations_custom""quoted",
               public._sqlx_migrations, public._sqlx_migrations_proxiima_example
               TO proxiima_test_runtime"#,
    )
    .execute(&mut admin)
    .await
    .expect("seed admin-owned ledgers with existing runtime grants");
    admin.close().await.expect("close admin");

    let (runtime_url, platform_url) = split_role_urls_for(guard.name(), &["proxiima_example"])
        .await
        .expect("cut over existing spiice ledgers");
    let mut runtime = PgConnection::connect(&runtime_url).await.expect("runtime");
    let mut platform = PgConnection::connect(&platform_url)
        .await
        .expect("platform");
    for ledger in [
        "public._sqlx_migrations",
        "public._sqlx_migrations_proxiima_example",
        "public._sqlx_migrations_custom",
        r#"public."_sqlx_migrations_custom""quoted""#,
    ] {
        assert_ledger_access(ledger, &mut runtime, &mut platform).await;
    }
    runtime.close().await.expect("close runtime");
    platform.close().await.expect("close platform");
}

#[tokio::test]
async fn split_roles_only_transfer_public_tables_with_the_literal_ledger_prefix() {
    let (guard, mut admin) = admin_database().await;
    sqlx::raw_sql(
        "CREATE TABLE public.xsqlx_migrations_lookalike (id integer);
         CREATE TABLE public._sqlxXmigrations_lookalike (id integer);
         CREATE TABLE public._sqlx_migration (id integer);
         CREATE VIEW public._sqlx_migrations_view AS SELECT 1 AS id;
         CREATE SEQUENCE public._sqlx_migrations_sequence;
         CREATE SCHEMA other_spiice;
         CREATE TABLE other_spiice._sqlx_migrations_custom (id integer);
         CREATE TABLE public._sqlx_migrations_partitioned (version bigint)
             PARTITION BY RANGE (version)",
    )
    .execute(&mut admin)
    .await
    .expect("seed discovery boundaries");
    split_role_urls_for(guard.name(), &[])
        .await
        .expect("provision around non-ledger objects");

    for relation in [
        "public.xsqlx_migrations_lookalike",
        "public._sqlxXmigrations_lookalike",
        "public._sqlx_migration",
        "public._sqlx_migrations_view",
        "public._sqlx_migrations_sequence",
        "other_spiice._sqlx_migrations_custom",
    ] {
        let admin_owns: bool = sqlx::query_scalar(
            "SELECT pg_get_userbyid(relowner) = current_user
               FROM pg_class WHERE oid = $1::regclass",
        )
        .bind(relation)
        .fetch_one(&mut admin)
        .await
        .expect("non-ledger ownership");
        assert!(admin_owns, "fixture must leave {relation} with admin");
    }
    let platform_owns_partitioned: bool = sqlx::query_scalar(
        "SELECT pg_get_userbyid(relowner) = 'proxiima_test_platform'
           FROM pg_class WHERE oid = 'public._sqlx_migrations_partitioned'::regclass",
    )
    .fetch_one(&mut admin)
    .await
    .expect("partitioned ledger ownership");
    assert!(platform_owns_partitioned);
    admin.close().await.expect("close admin");
}

/// A passed spiice schema gets its ledger pre-created and handed to the
/// platform role; no other spiice's ledger appears.
#[tokio::test]
async fn a_passed_spiice_schema_gets_its_ledger_and_no_other_does() {
    let (guard, admin) = admin_database().await;
    admin.close().await.expect("close admin");
    let (runtime_url, platform_url) = split_role_urls_for(guard.name(), &["proxiima_example"])
        .await
        .expect("split roles");
    let runtime = PgConnection::connect(&runtime_url).await.expect("runtime");
    let mut platform = PgConnection::connect(&platform_url)
        .await
        .expect("platform");
    let (platform_owns, runtime_reads, runtime_writes): (bool, bool, bool) = sqlx::query_as(
        "SELECT pg_get_userbyid(relowner) = current_user,
                has_table_privilege('proxiima_test_runtime', oid, 'SELECT'),
                has_table_privilege('proxiima_test_runtime', oid,
                                    'INSERT, UPDATE, DELETE, TRUNCATE')
           FROM pg_class WHERE oid = 'public._sqlx_migrations_proxiima_example'::regclass",
    )
    .fetch_one(&mut platform)
    .await
    .expect("the passed schema's ledger exists");
    assert!(platform_owns, "platform owns the pre-created ledger");
    assert!(runtime_reads && !runtime_writes, "runtime reads it only");
    let other_ledger: bool = sqlx::query_scalar(
        "SELECT to_regclass('public._sqlx_migrations_proxiima_notes') IS NOT NULL",
    )
    .fetch_one(&mut platform)
    .await
    .expect("ledger probe");
    assert!(!other_ledger, "a schema nobody passed gets no ledger");
    runtime.close().await.expect("close runtime");
    platform.close().await.expect("close platform");
}

/// With no spiice schema passed, only `proxiima_core` is prepared: a schema
/// already in the database that nobody passed stays with its owner, and the
/// runtime role gets nothing on it.
#[tokio::test]
async fn no_spiice_schema_passed_grants_only_core() {
    let (guard, mut admin) = admin_database().await;
    sqlx::raw_sql("CREATE SCHEMA proxiima_notes; CREATE SCHEMA proxiima_core")
        .execute(&mut admin)
        .await
        .expect("seed schemas");
    admin.close().await.expect("close admin");
    let (_runtime_url, platform_url) = split_role_urls_for(guard.name(), &[])
        .await
        .expect("split roles");
    let mut platform = PgConnection::connect(&platform_url)
        .await
        .expect("platform");
    let owners: Vec<(String, bool, bool)> = sqlx::query_as(
        "SELECT nspname,
                pg_get_userbyid(nspowner) = current_user,
                has_schema_privilege('proxiima_test_runtime', oid, 'USAGE')
           FROM pg_namespace WHERE nspname IN ('proxiima_core', 'proxiima_notes')
          ORDER BY nspname",
    )
    .fetch_all(&mut platform)
    .await
    .expect("schema owners");
    assert_eq!(
        owners,
        vec![
            ("proxiima_core".to_owned(), true, true),
            ("proxiima_notes".to_owned(), false, false),
        ]
    );
    platform.close().await.expect("close platform");
}

/// What the platform role creates later is open to the runtime role on a
/// `create` database and closed on a `create_ungranted` one.
#[tokio::test]
async fn an_ungranted_database_gives_later_platform_objects_to_nobody_else() {
    let granted = SplitRoleDb::create("proxiima_test_split_granted", &[])
        .await
        .expect("granted database");
    let ungranted = SplitRoleDb::create_ungranted("proxiima_test_split_ungranted")
        .await
        .expect("ungranted database");

    for (db, open) in [(&granted, true), (&ungranted, false)] {
        let mut platform = PgConnection::connect(db.platform_url())
            .await
            .expect("platform");
        sqlx::raw_sql(
            "CREATE TABLE public.later_table (id integer);
             CREATE SEQUENCE public.later_sequence",
        )
        .execute(&mut platform)
        .await
        .expect("platform creates later objects");
        platform.close().await.expect("close platform");

        let mut runtime = PgConnection::connect(db.runtime_url())
            .await
            .expect("runtime");
        // A comma list asks for any one of the privileges.
        let reach: (bool, bool, bool, bool, bool) = sqlx::query_as(
            "SELECT has_table_privilege('public.later_table',
                        'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER'),
                    has_sequence_privilege('public.later_sequence', 'USAGE, SELECT, UPDATE'),
                    has_schema_privilege('public', 'USAGE'),
                    has_schema_privilege('public', 'CREATE'),
                    has_database_privilege(current_database(), 'CREATE')",
        )
        .fetch_one(&mut runtime)
        .await
        .expect("runtime reach");
        runtime.close().await.expect("close runtime");
        assert_eq!(
            reach,
            (open, open, true, false, false),
            "{}: (table, sequence, public USAGE, public CREATE, database CREATE)",
            db.name()
        );
    }

    let mut admin = PgConnection::connect(&ungranted.admin_url())
        .await
        .expect("admin");
    let default_acls: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_default_acl")
        .fetch_one(&mut admin)
        .await
        .expect("default privilege census");
    assert_eq!(default_acls, 0, "no default privileges at all");
    admin.close().await.expect("close admin");
}
