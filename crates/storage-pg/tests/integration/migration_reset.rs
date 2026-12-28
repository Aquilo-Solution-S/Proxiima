//! Runtime coverage for the migration reset boundary.

use std::collections::{BTreeMap, BTreeSet};

use proxiima_core::{SqlText, StorageError};
use proxiima_pg_testkit::{
    DbGuard, admin_url_or_skip, create_db, split_role_urls, split_role_urls_without_pgvector,
};
use proxiima_storage_pg::{
    PgMigrationStorage, PgPoolConfig, PgTuning, VectorStorage, core_migrator_for, definitions,
    ensure_core_schema_current, test_fixtures::stage_previous_head,
};

const BASELINE: &str = include_str!("../../migrations/0069_baseline.sql");

/// Both store kinds, each with the database its roles are provisioned for.
const KINDS: [VectorStorage; 2] = [VectorStorage::Local, VectorStorage::HostIndex];

/// The definitions text a store of this kind holds, the rendered functions
/// included.
fn definition_files(vectors: VectorStorage) -> Vec<String> {
    let mut files = vec![
        definitions::relation_roles_sql().as_str().to_owned(),
        definitions::FUNCTIONS.to_owned(),
        definitions::POLICIES.to_owned(),
    ];
    if vectors == VectorStorage::Local {
        files.push(definitions::VECTOR.to_owned());
    }
    files
}

fn definitions_record_sql(checksum: &'static str, release: &'static str) -> SqlText {
    let mut sql = SqlText::new(
        "CREATE OR REPLACE FUNCTION proxiima_core.definitions_applied()
         RETURNS TABLE(checksum text, release text) LANGUAGE sql IMMUTABLE
         AS $$ SELECT '",
    );
    sql.push(checksum).push("', '").push(release).push("' $$");
    sql
}

fn declared_names(source: &str, keyword: &str) -> BTreeMap<String, usize> {
    let mut names = BTreeMap::new();
    for mut line in source.lines().map(str::trim) {
        // Generated installers execute dollar-quoted DDL under its owner.
        if let Some(execution) = line.strip_prefix("EXECUTE $")
            && let Some((_, statement)) = execution.split_once('$')
        {
            line = statement;
        }
        let Some(index) = line.find(keyword) else {
            continue;
        };
        if !line.starts_with("CREATE") {
            continue;
        }
        let rest = line[index + keyword.len()..].trim_start();
        let name = rest
            .split(['(', ' ', '\t'])
            .next()
            .unwrap_or_default()
            .trim_start_matches("proxiima_core.");
        if !name.is_empty() {
            *names.entry(name.to_owned()).or_insert(0) += 1;
        }
    }
    names
}

fn declared_goal_reader_tables(source: &str) -> BTreeSet<String> {
    let mut grant = String::new();
    let mut tables = BTreeSet::new();
    for line in source.lines().map(str::trim) {
        if grant.is_empty() && line.starts_with("GRANT SELECT ON ") {
            grant.push_str(line);
        } else if !grant.is_empty() {
            grant.push(' ');
            grant.push_str(line);
        }
        if !grant.ends_with("TO proxiima_goal_reader;") {
            continue;
        }
        let Some(list) = grant.strip_prefix("GRANT SELECT ON ") else {
            grant.clear();
            continue;
        };
        let list = list.trim_end_matches(" TO proxiima_goal_reader;");
        tables.extend(
            list.split(',')
                .map(|table| table.trim().trim_start_matches("proxiima_core.").to_owned()),
        );
        grant.clear();
    }
    tables
}

async fn catalog_snapshot(pool: &sqlx::PgPool) -> Vec<String> {
    let functions: Vec<String> = sqlx::query_scalar(
        "SELECT format('%s|%s|%s|%s', p.proname,
                       pg_get_function_identity_arguments(p.oid), p.prokind,
                       COALESCE(p.proacl::text, '') ||
                       CASE WHEN p.prokind <> 'a' THEN pg_get_functiondef(p.oid) ELSE '' END)
           FROM pg_proc p
           JOIN pg_namespace n ON n.oid = p.pronamespace
          WHERE n.nspname = 'proxiima_core'
          ORDER BY p.proname, pg_get_function_identity_arguments(p.oid), p.prokind",
    )
    .fetch_all(pool)
    .await
    .expect("functions");
    let aggregates: Vec<String> = sqlx::query_scalar(
        "SELECT format('%s|%s|%s|%s', p.proname,
                       pg_get_function_identity_arguments(p.oid),
                       COALESCE(a.aggtransfn::regprocedure::text, ''),
                       COALESCE(p.proacl::text, ''))
           FROM pg_proc p
           JOIN pg_namespace n ON n.oid = p.pronamespace
           JOIN pg_aggregate a ON a.aggfnoid = p.oid
          WHERE n.nspname = 'proxiima_core'
          ORDER BY p.proname, pg_get_function_identity_arguments(p.oid)",
    )
    .fetch_all(pool)
    .await
    .expect("aggregates");
    let triggers: Vec<String> = sqlx::query_scalar(
        "SELECT format('%s|%s|%s', c.relname, t.tgname, pg_get_triggerdef(t.oid))
           FROM pg_trigger t
           JOIN pg_class c ON c.oid = t.tgrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = 'proxiima_core' AND NOT t.tgisinternal
          ORDER BY c.relname, t.tgname",
    )
    .fetch_all(pool)
    .await
    .expect("triggers");
    let policies: Vec<String> = sqlx::query_scalar(
        "SELECT format('%s|%s|%s|%s', c.relname, p.polname,
                       pg_get_expr(p.polqual, p.polrelid),
                       pg_get_expr(p.polwithcheck, p.polrelid))
           FROM pg_policy p
           JOIN pg_class c ON c.oid = p.polrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = 'proxiima_core'
          ORDER BY c.relname, p.polname",
    )
    .fetch_all(pool)
    .await
    .expect("policies");
    [functions, aggregates, triggers, policies].concat()
}

async fn migration_db(
    prefix: &str,
    vectors: VectorStorage,
) -> Option<(String, PgMigrationStorage, DbGuard)> {
    admin_url_or_skip()?;
    let name = format!(
        "proxiima_mig_reset_{prefix}_{}",
        uuid::Uuid::new_v4().simple()
    );
    create_db(&name).await.expect("create test database");
    let (_, platform_url) = match vectors {
        VectorStorage::Local => split_role_urls(&name).await,
        VectorStorage::HostIndex => split_role_urls_without_pgvector(&name).await,
    }
    .expect("split roles");
    let migration = PgMigrationStorage::connect_with_config(
        &platform_url,
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await
    .expect("migration connection")
    .with_vector_storage(vectors);
    Some((name.clone(), migration, DbGuard::adopt(name)))
}

/// Each kind installs exactly its own migrations: the host-index kind into a
/// database with no `vector` extension, the local kind with pgvector and the
/// vector column.
#[tokio::test]
async fn fresh_database_runs_its_kinds_migrations_and_definitions() {
    for vectors in KINDS {
        let Some((_name, migration, _guard)) = migration_db("fresh", vectors).await else {
            return;
        };
        migration.run_migrations().await.expect("fresh migration");
        let pool = migration.clone_pool_for_backend();
        let recorded: Vec<i64> = sqlx::query_scalar(
            "SELECT version FROM public._sqlx_migrations WHERE success ORDER BY version",
        )
        .fetch_all(&pool)
        .await
        .expect("ledger");
        assert_eq!(
            recorded,
            core_migrator_for(vectors)
                .iter()
                .map(|migration| migration.version)
                .collect::<Vec<_>>(),
            "{vectors:?}"
        );
        assert!(
            definitions::current_matches(
                &mut pool.acquire().await.expect("connection").detach(),
                vectors
            )
            .await
            .expect("definitions")
        );
        let (extension, vector_column, vector_functions): (bool, bool, bool) = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'vector'),
                    EXISTS (SELECT 1 FROM information_schema.columns
                             WHERE table_schema = 'proxiima_core'
                               AND table_name = 'embeddings' AND column_name = 'vec'),
                    EXISTS (SELECT 1 FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                             WHERE n.nspname = 'proxiima_core'
                               AND p.proname = 'vector_candidates_d384')",
        )
        .fetch_one(&pool)
        .await
        .expect("vector parts");
        let expected = vectors == VectorStorage::Local;
        assert_eq!(
            (extension, vector_column, vector_functions),
            (expected, expected, expected),
            "{vectors:?}"
        );
    }
}

#[tokio::test]
async fn definitions_pass_is_idempotent() {
    for vectors in KINDS {
        let Some((_name, migration, _guard)) = migration_db("idempotent", vectors).await else {
            return;
        };
        migration.run_migrations().await.expect("first migration");
        let pool = migration.clone_pool_for_backend();
        let before = catalog_snapshot(&pool).await;
        sqlx::raw_sql(definitions_record_sql(
            "deadbeef",
            proxiima_core::RELEASE_VERSION,
        ))
        .execute(&pool)
        .await
        .expect("force definitions pass");
        migration.run_migrations().await.expect("second migration");
        let after = catalog_snapshot(&pool).await;
        assert_eq!(before, after, "{vectors:?}");
    }
}

/// The roles holding EXECUTE on `proxiima_core.vector_candidates_d384`, of
/// every signature, the owner and PUBLIC included.
async fn vector_candidate_executors(pool: &sqlx::PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT COALESCE(r.rolname, 'PUBLIC')
           FROM pg_proc p
           JOIN pg_namespace n ON n.oid = p.pronamespace
          CROSS JOIN LATERAL aclexplode(COALESCE(p.proacl, acldefault('f', p.proowner))) acl
           LEFT JOIN pg_roles r ON r.oid = acl.grantee
          WHERE n.nspname = 'proxiima_core' AND p.proname = 'vector_candidates_d384'
            AND acl.privilege_type = 'EXECUTE'
          ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .expect("executors")
}

async fn assert_guards_accept(platform_url: &str, runtime: &sqlx::PgPool, state: &str) {
    let platform = sqlx::PgPool::connect(platform_url)
        .await
        .expect("platform connection");
    if let Err(error) =
        proxiima_storage_pg::PgPlatformScope::new(platform.clone(), &["proxiima_core"]).await
    {
        panic!("the platform guard refuses {state}: {error}");
    }
    platform.close().await;
    if let Err(error) = proxiima_storage_pg::assert_runtime_rls(runtime, &["proxiima_core"]).await {
        panic!("the runtime guard refuses {state}: {error}");
    }
}

/// Plan a five- or seven-argument call of the d384 candidate function, which
/// resolves it without running it.
async fn explain_vector_candidates(
    pool: &sqlx::PgPool,
    restricted: bool,
) -> Result<(), sqlx::Error> {
    let call = if restricted {
        "EXPLAIN SELECT memory_id
           FROM proxiima_core.vector_candidates_d384($1, $2, $3, $4, $5, $6, $7)"
    } else {
        "EXPLAIN SELECT memory_id
           FROM proxiima_core.vector_candidates_d384($1, $2, $3, $4, $5)"
    };
    let mut query = sqlx::query(call)
        .bind(Vec::<uuid::Uuid>::new())
        .bind("model")
        .bind(pgvector::Vector::from(vec![0.0; 384]))
        .bind(1_i64)
        .bind(true);
    if restricted {
        query = query.bind(vec!["core/agent-note-v1"]).bind(Some("fact"));
    }
    query.execute(pool).await.map(drop)
}

#[tokio::test]
async fn definitions_replace_the_five_argument_vector_candidates() {
    replaces_the_earlier_vector_candidates(
        "vec5",
        "uuid[], text, public.vector, bigint, boolean",
        "uuid[], text, public.vector, bigint, boolean",
    )
    .await;
}

#[tokio::test]
async fn definitions_replace_the_seven_argument_vector_candidates() {
    replaces_the_earlier_vector_candidates(
        "vec7",
        "uuid[], text, public.vector, bigint, boolean, text[] DEFAULT NULL, text DEFAULT NULL",
        "uuid[], text, public.vector, bigint, boolean, text[], text",
    )
    .await;
}

/// A switch to a host index can leave an earlier release's functions in place,
/// which take `arguments`. Both boot guards must accept them. When local
/// definitions run again, only the new function may remain. Runtime grants and
/// calls with any earlier argument count must work after that upgrade.
async fn replaces_the_earlier_vector_candidates(
    label: &str,
    arguments: &'static str,
    types: &'static str,
) {
    let Some((name, migration, _guard)) = migration_db(label, VectorStorage::Local).await else {
        return;
    };
    migration.run_migrations().await.expect("first migration");
    let pool = migration.clone_pool_for_backend();
    let (runtime_url, platform_url) = split_role_urls(&name).await.expect("role urls");
    let runtime = sqlx::PgPool::connect(&runtime_url)
        .await
        .expect("runtime connection");
    sqlx::raw_sql(SqlText::fill(
        "BEGIN;
         GRANT CREATE ON SCHEMA proxiima_core TO proxiima_search;
         SET LOCAL ROLE proxiima_search;
         CREATE FUNCTION proxiima_core.vector_candidates_d384({arguments})
         RETURNS TABLE(memory_id uuid, similarity_score real)
         LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp
         AS $$ SELECT NULL::uuid, NULL::real WHERE false $$;
         REVOKE ALL ON FUNCTION proxiima_core.vector_candidates_d384({types}) FROM PUBLIC;
         RESET ROLE;
         REVOKE CREATE ON SCHEMA proxiima_core FROM proxiima_search;
         COMMIT;",
        &[
            ("{arguments}", &SqlText::new(arguments)),
            ("{types}", &SqlText::new(types)),
        ],
    ))
    .execute(&pool)
    .await
    .expect("the earlier release's function");
    let ambiguous = explain_vector_candidates(&runtime, false)
        .await
        .expect_err("two candidates");
    assert_eq!(
        ambiguous
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code)
            .as_deref(),
        Some("42725"),
        "{ambiguous}"
    );
    sqlx::raw_sql(
        "BEGIN;
         SET LOCAL ROLE proxiima_search;
         DROP FUNCTION proxiima_core.vector_candidates_d384(uuid[], text, public.vector, bigint, boolean, text[], text,
             uuid, uuid, timestamptz, timestamptz, text[], boolean);
         COMMIT;",
    )
    .execute(&pool)
    .await
    .expect("leave only the earlier release's function");
    let earlier = vector_candidate_executors(&pool).await;
    assert!(!earlier.contains(&"PUBLIC".to_owned()), "{earlier:?}");
    assert_guards_accept(&platform_url, &runtime, "only the earlier function").await;
    sqlx::raw_sql(definitions_record_sql(
        "deadbeef",
        proxiima_core::RELEASE_VERSION,
    ))
    .execute(&pool)
    .await
    .expect("force definitions pass");
    migration.run_migrations().await.expect("definitions rerun");
    let arities: Vec<(i16, i16)> = sqlx::query_as(
        "SELECT p.pronargs, p.pronargdefaults
           FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
          WHERE n.nspname = 'proxiima_core' AND p.proname = 'vector_candidates_d384'",
    )
    .fetch_all(&pool)
    .await
    .expect("signatures");
    assert_eq!(
        arities,
        vec![(13, 8)],
        "one function, what narrows a call defaulted"
    );
    assert_eq!(
        vector_candidate_executors(&pool).await,
        earlier,
        "the upgrade neither widens nor drops who may execute"
    );
    explain_vector_candidates(&runtime, false)
        .await
        .expect("an earlier binary's five-argument call resolves");
    explain_vector_candidates(&runtime, true)
        .await
        .expect("the seven-argument call resolves");
    assert_guards_accept(&platform_url, &runtime, "only the current function").await;
    runtime.close().await;
}

#[tokio::test]
async fn definitions_preserve_spiice_trigger() {
    let Some((_name, migration, _guard)) = migration_db("trigger", VectorStorage::Local).await
    else {
        return;
    };
    migration.run_migrations().await.expect("first migration");
    let pool = migration.clone_pool_for_backend();
    sqlx::raw_sql(
        "CREATE FUNCTION proxiima_core.test_spiice_trigger()
         RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
         CREATE TRIGGER test_spiice_trigger
         BEFORE INSERT ON proxiima_core.installation
         FOR EACH ROW EXECUTE FUNCTION proxiima_core.test_spiice_trigger()",
    )
    .execute(&pool)
    .await
    .expect("spiice trigger");
    sqlx::raw_sql(definitions_record_sql(
        "deadbeef",
        proxiima_core::RELEASE_VERSION,
    ))
    .execute(&pool)
    .await
    .expect("force definitions pass");
    migration.run_migrations().await.expect("definitions rerun");
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname='test_spiice_trigger')",
    )
    .fetch_one(&pool)
    .await
    .expect("trigger catalog");
    assert!(exists);
}

#[tokio::test]
async fn core_catalog_has_no_undeclared_objects() {
    for vectors in KINDS {
        census(vectors).await;
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one core-only catalog compares the declared functions, triggers and policies"
)]
async fn census(vectors: VectorStorage) {
    let Some((_name, migration, _guard)) = migration_db("census", vectors).await else {
        return;
    };
    migration.run_migrations().await.expect("migration");
    let pool = migration.clone_pool_for_backend();
    let files = definition_files(vectors);
    let mut declared = declared_names(BASELINE, "FUNCTION");
    for (name, count) in declared_names(BASELINE, "AGGREGATE") {
        *declared.entry(name).or_default() += count;
    }
    for file in &files {
        for keyword in ["FUNCTION", "AGGREGATE"] {
            for (name, count) in declared_names(file, keyword) {
                *declared.entry(name).or_default() += count;
            }
        }
    }
    declared.insert("definitions_applied".into(), 1);
    let live: BTreeMap<String, usize> = sqlx::query_scalar(
        "SELECT p.proname FROM pg_proc p
           JOIN pg_namespace n ON n.oid = p.pronamespace
          WHERE n.nspname = 'proxiima_core'",
    )
    .fetch_all(&pool)
    .await
    .expect("functions")
    .into_iter()
    .fold(BTreeMap::new(), |mut map, name| {
        *map.entry(name).or_default() += 1;
        map
    });
    assert_eq!(live, declared, "{vectors:?}");
    let mut declared_triggers = BTreeSet::new();
    let mut trigger_name = None;
    for line in definitions::TRIGGERS.lines() {
        let tokens: Vec<_> = line.split_whitespace().collect();
        if line.trim_start().starts_with("CREATE")
            && let Some(trigger) = tokens.iter().position(|token| *token == "TRIGGER")
        {
            let name = tokens.get(trigger + 1).copied().unwrap_or_default();
            trigger_name = Some(if name == "IF" {
                tokens.get(trigger + 4).copied().unwrap_or_default()
            } else {
                name
            });
        }
        if let Some(on) = line.find(" ON proxiima_core.")
            && let Some(name) = trigger_name.take()
        {
            let table = line[on + " ON proxiima_core.".len()..]
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .trim_end_matches(';')
                .to_owned();
            declared_triggers.insert((table, name.to_owned()));
        }
    }
    let live_triggers: BTreeSet<(String, String)> = sqlx::query_as(
        "SELECT c.relname, t.tgname FROM pg_trigger t
           JOIN pg_class c ON c.oid = t.tgrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = 'proxiima_core' AND NOT t.tgisinternal",
    )
    .fetch_all(&pool)
    .await
    .expect("triggers")
    .into_iter()
    .collect();
    assert_eq!(live_triggers, declared_triggers);
    let mut declared_policies: BTreeSet<(String, String)> = definitions::POLICIES
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("SELECT proxiima_core.install_core_policy('")?
                .split_once("',")
                .map(|(table, _)| table)
        })
        .flat_map(|table| {
            [
                "proxiima_owner_read",
                "proxiima_owner_write",
                "proxiima_platform",
            ]
            .map(|policy| (table.to_owned(), policy.to_owned()))
        })
        .collect();
    declared_policies.extend(
        files
            .iter()
            .flat_map(|file| file.lines())
            .filter_map(|line| {
                let args = line
                    .trim()
                    .strip_prefix("PERFORM proxiima_core.install_reader_policy('proxiima_core.")?;
                let (table, rest) = args.split_once("', '")?;
                let (policy, _) = rest.split_once("', '")?;
                Some((table.to_owned(), policy.to_owned()))
            }),
    );
    declared_policies.extend(
        declared_goal_reader_tables(definitions::FUNCTIONS)
            .into_iter()
            .map(|table| (table, "proxiima_goal_reader".to_owned())),
    );
    let live_policies: BTreeSet<(String, String)> = sqlx::query_as(
        "SELECT c.relname, p.polname FROM pg_policy p
           JOIN pg_class c ON c.oid = p.polrelid
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = 'proxiima_core'",
    )
    .fetch_all(&pool)
    .await
    .expect("policies")
    .into_iter()
    .collect();
    assert_eq!(live_policies, declared_policies, "{vectors:?}");
}

#[tokio::test]
async fn newer_definitions_release_refuses_run_and_preflight() {
    let Some((_name, migration, _guard)) = migration_db("newer", VectorStorage::Local).await else {
        return;
    };
    migration.run_migrations().await.expect("first migration");
    let pool = migration.clone_pool_for_backend();
    sqlx::query(
        "CREATE OR REPLACE FUNCTION proxiima_core.definitions_applied()
         RETURNS TABLE(checksum text, release text) LANGUAGE sql IMMUTABLE
         AS $$ SELECT 'deadbeef', '99.0.0' $$",
    )
    .execute(&pool)
    .await
    .expect("newer record");
    let run_error = migration
        .run_migrations()
        .await
        .expect_err("newer release refuses run");
    assert!(
        matches!(&run_error, StorageError::Internal(message)
            if message.contains("newer release 99.0.0")),
        "got: {run_error}"
    );
    let preflight_error = ensure_core_schema_current(
        &pool,
        proxiima_storage_pg::MissingMigrationPolicy::Reject,
        VectorStorage::Local,
    )
    .await
    .expect_err("newer release refuses preflight");
    assert!(
        matches!(&preflight_error, StorageError::Internal(message)
            if message.contains("newer release 99.0.0")),
        "got: {preflight_error}"
    );
}

#[tokio::test]
async fn same_release_checksum_drift_reapplies_definitions() {
    let Some((_name, migration, _guard)) = migration_db("checksum", VectorStorage::Local).await
    else {
        return;
    };
    migration.run_migrations().await.expect("first migration");
    let pool = migration.clone_pool_for_backend();
    sqlx::raw_sql(definitions_record_sql(
        "deadbeef",
        proxiima_core::RELEASE_VERSION,
    ))
    .execute(&pool)
    .await
    .expect("drift record");
    migration
        .run_migrations()
        .await
        .expect("reapply definitions");
    let matches = definitions::current_matches(
        &mut pool.acquire().await.expect("connection").detach(),
        VectorStorage::Local,
    )
    .await
    .expect("definitions");
    assert!(matches);
}

/// A store installed before the baseline reset is refused, whichever kind
/// opens it and whatever versions it recorded: nothing is stamped, adopted or
/// created, and the ledger is as it was.
#[tokio::test]
async fn a_pre_reset_ledger_is_refused_and_left_as_it_was() {
    for vectors in KINDS {
        for recorded in [33..=56_i64, 1..=29, 56..=56] {
            let Some((_name, migration, _guard)) = migration_db("refused", vectors).await else {
                return;
            };
            let pool = migration.clone_pool_for_backend();
            for version in recorded.clone() {
                sqlx::query(
                    "INSERT INTO public._sqlx_migrations
                         (version, description, success, checksum, execution_time)
                     VALUES ($1, 'old', true, $2, 0)",
                )
                .bind(version)
                .bind(vec![0_u8; 48])
                .execute(&pool)
                .await
                .expect("ledger row");
            }
            let refusals = [
                migration.run_migrations().await,
                ensure_core_schema_current(
                    &pool,
                    proxiima_storage_pg::MissingMigrationPolicy::Allow,
                    vectors,
                )
                .await,
            ];
            for refusal in refusals {
                assert!(
                    matches!(refusal, Err(StorageError::SchemaResetRequired { .. })),
                    "{vectors:?} {recorded:?}: {refusal:?}"
                );
            }
            let (rows, schema): (i64, bool) = sqlx::query_as(
                "SELECT (SELECT count(*) FROM public._sqlx_migrations),
                        EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = 'proxiima_core')",
            )
            .fetch_one(&pool)
            .await
            .expect("state");
            assert_eq!(
                (rows, schema),
                (i64::try_from(recorded.count()).expect("count"), false),
                "{vectors:?}: the refusal changed nothing"
            );
        }
    }
}

/// A database that holds a schema of an earlier install and no core ledger
/// row is not blank: the run refuses it and installs nothing beside it.
#[tokio::test]
async fn an_earlier_schema_without_a_ledger_is_refused() {
    for vectors in KINDS {
        let Some((_name, migration, _guard)) = migration_db("earlier", vectors).await else {
            return;
        };
        let pool = migration.clone_pool_for_backend();
        sqlx::query("CREATE SCHEMA proxima_core")
            .execute(&pool)
            .await
            .expect("earlier schema");
        let refusal = migration.run_migrations().await;
        assert!(
            matches!(refusal, Err(StorageError::SchemaResetRequired { .. })),
            "{vectors:?}: {refusal:?}"
        );
        let installed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = 'proxiima_core')",
        )
        .fetch_one(&pool)
        .await
        .expect("state");
        assert!(!installed, "{vectors:?}: the refusal installed nothing");
    }
}

/// The core ledger rows, `(version, checksum)`, and whether the column the
/// baseline dropped exists.
async fn core_state(pool: &sqlx::PgPool) -> (Vec<(i64, Vec<u8>)>, bool) {
    let ledger = sqlx::query_as(
        "SELECT version, checksum FROM public._sqlx_migrations
          WHERE version <= 9999 ORDER BY version",
    )
    .fetch_all(pool)
    .await
    .expect("ledger");
    let column = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns
                         WHERE table_schema = 'proxiima_core'
                           AND table_name = 'delegated_authority_grants'
                           AND column_name = 'auth_epoch')",
    )
    .fetch_one(pool)
    .await
    .expect("column");
    (ledger, column)
}

async fn grant_ids(pool: &sqlx::PgPool) -> Vec<uuid::Uuid> {
    let mut transaction = pool.begin().await.expect("transaction");
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *transaction)
        .await
        .expect("platform scope");
    sqlx::query_scalar(
        "SELECT delegation_id FROM proxiima_core.delegated_authority_grants ORDER BY 1",
    )
    .fetch_all(&mut *transaction)
    .await
    .expect("grants")
}

/// The rows `sql` selects, each as one text value, read as the platform.
async fn rows_as_text(pool: &sqlx::PgPool, sql: &'static str) -> Vec<String> {
    let mut transaction = pool.begin().await.expect("transaction");
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *transaction)
        .await
        .expect("platform scope");
    sqlx::query_scalar(sql)
        .fetch_all(&mut *transaction)
        .await
        .expect("rows")
}

/// Every core ledger row, whole.
const LEDGER_ROWS: &str = "SELECT l::text FROM public._sqlx_migrations l
     WHERE version <= 9999 ORDER BY version";
/// Every delegated grant, whole.
const GRANT_ROWS: &str = "SELECT to_jsonb(g)::text
      FROM proxiima_core.delegated_authority_grants g ORDER BY delegation_id";
/// Every delegated grant without the column the baseline drops.
const GRANT_ROWS_OF_THE_BASELINE: &str = "SELECT (to_jsonb(g) - 'auth_epoch')::text
      FROM proxiima_core.delegated_authority_grants g ORDER BY delegation_id";

/// Stage a previous-head store on a fresh install and give it one delegated
/// grant, whose id is returned.
async fn previous_head_with_a_grant(pool: &sqlx::PgPool, vectors: VectorStorage) -> uuid::Uuid {
    stage_previous_head(pool, vectors)
        .await
        .expect("previous head");
    let grant = uuid::Uuid::now_v7();
    let mut transaction = pool.begin().await.expect("transaction");
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *transaction)
        .await
        .expect("platform scope");
    proxiima_storage_pg::test_fixtures::insert_delegated_grant(
        &mut *transaction,
        grant,
        uuid::Uuid::now_v7(),
        uuid::Uuid::now_v7(),
        uuid::Uuid::now_v7(),
        None,
    )
    .await
    .expect("grant");
    transaction.commit().await.expect("commit");
    grant
}

/// A store at the previous head is adopted in place by a migration run, its
/// rows kept; the same store one migration short is refused and left as it
/// was.
#[tokio::test]
async fn a_previous_head_store_is_adopted_and_a_shorter_one_refused() {
    for vectors in KINDS {
        let Some((_name, migration, _guard)) = migration_db("adopt", vectors).await else {
            return;
        };
        migration.run_migrations().await.expect("fresh migration");
        let pool = migration.clone_pool_for_backend();
        let grant = previous_head_with_a_grant(&pool, vectors).await;
        let short = migration_db("short", vectors).await.expect("database");
        short.1.run_migrations().await.expect("fresh migration");
        let short_pool = short.1.clone_pool_for_backend();

        assert!(
            matches!(
                ensure_core_schema_current(
                    &pool,
                    proxiima_storage_pg::MissingMigrationPolicy::Reject,
                    vectors
                )
                .await,
                Err(StorageError::MigrationRequired { .. })
            ),
            "{vectors:?}: an adoptable store is not current before a run"
        );
        let grants = rows_as_text(&pool, GRANT_ROWS_OF_THE_BASELINE).await;
        migration.run_migrations().await.expect("adoption");
        assert_eq!(
            rows_as_text(&pool, GRANT_ROWS_OF_THE_BASELINE).await,
            grants,
            "{vectors:?}: the adoption keeps every other value of the row"
        );
        let (ledger, column) = core_state(&pool).await;
        assert_eq!(
            ledger,
            core_migrator_for(vectors)
                .iter()
                .map(|migration| (migration.version, migration.checksum.to_vec()))
                .collect::<Vec<_>>(),
            "{vectors:?}: the ledger is the baseline's"
        );
        assert!(!column, "{vectors:?}: the adoption drops the column");
        assert_eq!(grant_ids(&pool).await, vec![grant], "{vectors:?}");
        assert!(
            definitions::current_matches(
                &mut pool.acquire().await.expect("connection").detach(),
                vectors
            )
            .await
            .expect("definitions"),
            "{vectors:?}"
        );

        let short_grant = previous_head_with_a_grant(&short_pool, vectors).await;
        sqlx::query(
            "DELETE FROM public._sqlx_migrations
              WHERE version = (SELECT max(version) FROM public._sqlx_migrations)",
        )
        .execute(&short_pool)
        .await
        .expect("drop the newest row");
        let before = (
            core_state(&short_pool).await,
            rows_as_text(&short_pool, LEDGER_ROWS).await,
            rows_as_text(&short_pool, GRANT_ROWS).await,
        );
        let refusal = short.1.run_migrations().await;
        assert!(
            matches!(&refusal, Err(StorageError::SchemaResetRequired { details })
                if details.contains("v0.0.73")),
            "{vectors:?}: {refusal:?}"
        );
        let after = (
            core_state(&short_pool).await,
            rows_as_text(&short_pool, LEDGER_ROWS).await,
            rows_as_text(&short_pool, GRANT_ROWS).await,
        );
        assert_eq!(before, after, "{vectors:?}: the refusal changed nothing");
        assert!(after.0.1, "{vectors:?}: the column stays");
        assert_eq!(
            grant_ids(&short_pool).await,
            vec![short_grant],
            "{vectors:?}: the row stays"
        );
    }
}

/// A Goal key of 2,676 bytes: the longest an earlier release's unique index
/// held, of printable text no compression shortens.
fn near_limit_goal_key() -> String {
    let mut state: u32 = 0x9E37_79B9;
    (0..2_676)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            char::from(b'!' + u8::try_from(state % 94).expect("below 94"))
        })
        .collect()
}

/// `Proxiima.Goals.requestReplay`: migration 0082 gives an edit's key its own
/// space without widening an index tuple, so a store whose create row and
/// declaration hold the longest key the earlier index held is adopted.
#[tokio::test]
async fn a_previous_head_store_with_a_near_limit_goal_key_is_adopted() {
    let vectors = VectorStorage::HostIndex;
    let Some((name, migration, _guard)) = migration_db("long_key", vectors).await else {
        return;
    };
    migration.run_migrations().await.expect("fresh migration");
    let pool = migration.clone_pool_for_backend();
    stage_previous_head(&pool, vectors)
        .await
        .expect("previous head");
    let key = near_limit_goal_key();
    let admin = sqlx::PgPool::connect(&proxiima_pg_testkit::db_url(&name))
        .await
        .expect("admin");
    let mut tx = admin.begin().await.expect("transaction");
    // The rows an earlier release stored, without the triggers and keys of
    // their Goal series, which the index rebuild does not read.
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .expect("replica role");
    let (goal, owner) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
    sqlx::query(
        "INSERT INTO proxiima_core.goal
             (handle, t, owner_id, title, state, \"by\", request_id, schema_id)
         VALUES ($1, $1, $2, 'long key', 'Active',
                 '00000000-0000-0000-0000-000000000509'::uuid, $3, 'core/goal-v1')",
    )
    .bind(goal)
    .bind(owner)
    .bind(&key)
    .execute(&mut *tx)
    .await
    .expect("the earlier index holds the key");
    sqlx::query(
        "INSERT INTO proxiima_core.goal_replay_declaration
             (goal_t, owner_id, request_id, declaration, edge_count)
         VALUES ($1, $2, $3, '{}'::jsonb, 0)",
    )
    .bind(goal)
    .bind(owner)
    .bind(&key)
    .execute(&mut *tx)
    .await
    .expect("the earlier primary key holds the key");
    tx.commit().await.expect("commit");

    migration
        .run_migrations()
        .await
        .expect("adoption through 0082");
    let caller_rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM proxiima_core.goal
                  WHERE owner_id = $1 AND request_id = $2 AND NOT edit_request)
              + (SELECT count(*) FROM proxiima_core.goal_replay_declaration
                  WHERE owner_id = $1 AND request_id = $2 AND NOT edit_request)",
    )
    .bind(owner)
    .bind(&key)
    .fetch_one(&admin)
    .await
    .expect("rows");
    assert_eq!(caller_rows, 2, "both rows stay in the callers' key space");
    admin.close().await;
}

/// A version's stored change columns and the series it follows up.
type StoredChange = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<uuid::Uuid>,
);

/// `Proxiima.Goals.changeRecord`: a store an earlier release left, whose
/// paused Goal version has a change record, is adopted with that version
/// `unrecorded`. The migration reads nothing from change records, whose
/// readers, retention and erasure are a Fact's, so no detail of one reaches
/// the Goal's readers; the change record stays as it was.
#[tokio::test]
async fn an_earlier_releases_change_record_is_not_copied_into_its_version() {
    let vectors = VectorStorage::HostIndex;
    let Some((name, migration, _guard)) = migration_db("chg_record", vectors).await else {
        return;
    };
    migration.run_migrations().await.expect("fresh migration");
    let pool = migration.clone_pool_for_backend();
    stage_previous_head(&pool, vectors)
        .await
        .expect("previous head");
    let admin = sqlx::PgPool::connect(&proxiima_pg_testkit::db_url(&name))
        .await
        .expect("admin");
    let mut tx = admin.begin().await.expect("transaction");
    // The rows an earlier release stored, without the triggers and keys of
    // their Goal series and change Fact, which the migration does not read.
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .expect("replica role");
    let (goal, owner, fact) = (
        uuid::Uuid::now_v7(),
        uuid::Uuid::now_v7(),
        uuid::Uuid::now_v7(),
    );
    sqlx::query(
        "INSERT INTO proxiima_core.goal
             (handle, t, owner_id, title, state, \"by\", request_id, schema_id)
         VALUES ($1, $1, $2, 'paused', 'Paused',
                 '00000000-0000-0000-0000-000000000509'::uuid, 'paused', 'core/goal-v1')",
    )
    .bind(goal)
    .bind(owner)
    .execute(&mut *tx)
    .await
    .expect("an earlier release's Goal version");
    sqlx::query(
        "INSERT INTO proxiima_core.goal_change_v1
             (t, series, goal_t, revision, state, change_kind, pending)
         VALUES ($1, $2, $2, 1, 'Paused', 'pause', 'keep')",
    )
    .bind(fact)
    .bind(goal)
    .execute(&mut *tx)
    .await
    .expect("its change record");
    tx.commit().await.expect("commit");

    migration
        .run_migrations()
        .await
        .expect("adoption through 0097");
    let stored: StoredChange = sqlx::query_as(
        "SELECT change_kind::text, change_pending::text, change_reason, change_note,
                follows_handle
           FROM proxiima_core.goal WHERE t = $1",
    )
    .bind(goal)
    .fetch_one(&admin)
    .await
    .expect("the version");
    assert_eq!(
        stored,
        (None, None, None, None, None),
        "the version is unrecorded"
    );
    let record: (String, Option<String>) = sqlx::query_as(
        "SELECT change_kind::text, pending::text FROM proxiima_core.goal_change_v1 WHERE t = $1",
    )
    .bind(fact)
    .fetch_one(&admin)
    .await
    .expect("the change record stays");
    assert_eq!(record, ("pause".to_owned(), Some("keep".to_owned())));
    // 0110 gives each stored version its search row.
    let words: String = sqlx::query_scalar(
        "SELECT search_tsv::text FROM proxiima_core.goal_projection WHERE memory_id = $1",
    )
    .bind(goal)
    .fetch_one(&admin)
    .await
    .expect("the version's search row");
    assert!(words.contains("paus"), "{words}");
    admin.close().await;
}

/// 0098 adds the reuse mark to upload receipts without rewriting one: every
/// receipt an earlier release left (pending unstaged and staged, aborted,
/// expired, mounted, and two completed copies of one file) and every purge
/// debt read the same after the upgrade, with the mark null. The constraint
/// then refuses the mark on a pending, an unmounted, a not-carried and a
/// digest-less receipt, and a false mark, and takes it on a well-formed
/// mount.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one upgrade: the rows planted, the snapshot and the constraint's refusals"
)]
async fn the_reuse_mark_upgrade_rewrites_no_receipt() {
    let vectors = VectorStorage::HostIndex;
    let Some((name, migration, _guard)) = migration_db("reuse_mark", vectors).await else {
        return;
    };
    migration.run_migrations().await.expect("fresh migration");
    let pool = migration.clone_pool_for_backend();
    stage_previous_head(&pool, vectors)
        .await
        .expect("previous head");
    let admin = sqlx::PgPool::connect(&proxiima_pg_testkit::db_url(&name))
        .await
        .expect("admin");
    let owner = uuid::Uuid::now_v7();
    let blob = uuid::Uuid::now_v7();
    let mut tx = admin.begin().await.expect("transaction");
    // Rows an earlier release stored, without their owner and blob rows,
    // which the migration does not read.
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .expect("replica role");
    let mut planted = BTreeMap::new();
    let mint = uuid::Uuid::now_v7();
    for (label, status, mounted, digests, key_prefix) in [
        ("pending", "pending", false, false, "pending/"),
        ("staged", "pending", false, true, "objects/"),
        ("aborted", "aborted", false, true, "objects/"),
        ("expired", "expired", false, false, "pending/"),
        ("keeper", "completed", false, true, "objects/"),
        ("duplicate", "completed", false, true, "objects/"),
        ("mount", "completed", true, true, "objects/"),
        ("digestless_mount", "completed", true, false, "objects/"),
        ("sha_less_mount", "completed", true, true, "objects/"),
        ("carried_mount", "completed", true, true, "objects/"),
    ] {
        let upload_id = if label == "keeper" {
            mint
        } else {
            uuid::Uuid::now_v7()
        };
        let named = if mounted { mint } else { upload_id };
        sqlx::query(
            "INSERT INTO proxiima_core.blob_uploads
                 (upload_id, owner_id, bucket, object_key, filename, mime, expected_byte_len,
                  status, blob_id, sha256, content_hash, expires_at, completed_at, aborted_at,
                  mounted_from_upload_id, object_store)
             VALUES ($1, $2, 'b', $3 || $4::text, $5, 'text/plain', 3,
                     $6::proxiima_core.blob_upload_status,
                     CASE WHEN $6 = 'completed' THEN $7::uuid END,
                     CASE WHEN $8 THEN sha256('abc'::bytea) END,
                     CASE WHEN $8 THEN sha256('abc'::bytea) END,
                     now() + interval '1 day',
                     CASE WHEN $6 = 'completed' THEN now() END,
                     CASE WHEN $6 IN ('aborted', 'expired') THEN now() END,
                     CASE WHEN $9 THEN $10::uuid END, 'obj:one')",
        )
        .bind(upload_id)
        .bind(owner)
        .bind(key_prefix)
        .bind(named)
        .bind(label)
        .bind(status)
        .bind(blob)
        .bind(digests)
        .bind(mounted)
        .bind(mint)
        .execute(&mut *tx)
        .await
        .expect("an earlier release's receipt");
        planted.insert(label, upload_id);
    }
    sqlx::query(
        "INSERT INTO proxiima_core.cold_purge_pending (object_key, owner_id, object_store)
         VALUES ('objects/' || $1::text, NULL, 'obj:one')",
    )
    .bind(planted["aborted"])
    .execute(&mut *tx)
    .await
    .expect("a debt");
    tx.commit().await.expect("commit");
    let snapshot = |sql: &'static str| {
        let admin = admin.clone();
        async move {
            sqlx::query_scalar::<_, serde_json::Value>(sql)
                .fetch_all(&admin)
                .await
                .expect("snapshot")
        }
    };
    let receipts_before =
        snapshot("SELECT to_jsonb(u) FROM proxiima_core.blob_uploads u ORDER BY upload_id").await;
    let debts_before =
        snapshot("SELECT to_jsonb(p) FROM proxiima_core.cold_purge_pending p ORDER BY object_key")
            .await;

    migration
        .run_migrations()
        .await
        .expect("adoption through 0098");
    let receipts_after = snapshot(
        "SELECT to_jsonb(u) - 'not_carried' - 'reused_here'
           FROM proxiima_core.blob_uploads u ORDER BY upload_id",
    )
    .await;
    let debts_after = snapshot(
        "SELECT to_jsonb(p) - 'import_lease' - 'lease_until' - 'purge_claimed_until'
           FROM proxiima_core.cold_purge_pending p ORDER BY object_key",
    )
    .await;
    assert_eq!(receipts_after, receipts_before, "no receipt is rewritten");
    assert_eq!(debts_after, debts_before, "no debt is rewritten");
    let marked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.blob_uploads WHERE reused_here IS NOT NULL",
    )
    .fetch_one(&admin)
    .await
    .expect("marks");
    assert_eq!(marked, 0, "every existing receipt reads as not reused");

    sqlx::query("UPDATE proxiima_core.blob_uploads SET not_carried = 'lost' WHERE upload_id = $1")
        .bind(planted["carried_mount"])
        .execute(&admin)
        .await
        .expect("a not-carried mount");
    // A BLAKE3 without a SHA-256: the mark needs the SHA-256 on its own.
    sqlx::query("UPDATE proxiima_core.blob_uploads SET sha256 = NULL WHERE upload_id = $1")
        .bind(planted["sha_less_mount"])
        .execute(&admin)
        .await
        .expect("a mount without a SHA-256");
    for (label, mark, refused) in [
        ("pending", true, true),
        ("staged", true, true),
        ("keeper", true, true),
        ("digestless_mount", true, true),
        ("sha_less_mount", true, true),
        ("carried_mount", true, true),
        ("mount", false, true),
        ("mount", true, false),
    ] {
        let mut tx = admin.begin().await.expect("transaction");
        let outcome = sqlx::query(
            "UPDATE proxiima_core.blob_uploads SET reused_here = $2 WHERE upload_id = $1",
        )
        .bind(planted[label])
        .bind(mark)
        .execute(&mut *tx)
        .await;
        match (refused, outcome) {
            (true, Err(sqlx::Error::Database(error))) => {
                assert_eq!(error.code().as_deref(), Some("23514"), "{label}");
                assert_eq!(
                    error.constraint(),
                    Some("blob_uploads_reused_here_chk"),
                    "{label}"
                );
            }
            (false, Ok(done)) => assert_eq!(done.rows_affected(), 1, "{label}"),
            (refused, outcome) => panic!("{label}: refused {refused}, got {outcome:?}"),
        }
        tx.rollback().await.expect("rollback");
    }
    // A marked receipt keeps its SHA-256.
    let mut tx = admin.begin().await.expect("transaction");
    sqlx::query("UPDATE proxiima_core.blob_uploads SET reused_here = true WHERE upload_id = $1")
        .bind(planted["mount"])
        .execute(&mut *tx)
        .await
        .expect("a marked mount");
    let cleared =
        sqlx::query("UPDATE proxiima_core.blob_uploads SET sha256 = NULL WHERE upload_id = $1")
            .bind(planted["mount"])
            .execute(&mut *tx)
            .await;
    assert!(
        matches!(&cleared, Err(sqlx::Error::Database(error)) if error.constraint() == Some("blob_uploads_reused_here_chk")),
        "{cleared:?}"
    );
    tx.rollback().await.expect("rollback");
    admin.close().await;
}
