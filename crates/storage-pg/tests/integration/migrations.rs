//! The fresh CREATE set of the core migration. Requires local PG.

use std::collections::BTreeSet;
use std::path::Path;

use proxiima_core::{GroupId, OwnerId, PgIdent, SqlText, UserId};
use proxiima_pg_testkit::{create_db, db_url, drop_db};
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::{
    TestGoal, TestMemory, create_content, create_group, create_user, insert_delegated_grant,
    repoint_content,
};
use uuid::Uuid;

#[test]
fn vector_lane_selection_matches_ledger_vectors() {
    use std::borrow::Cow;

    use proxiima_storage_pg::VectorStorage;
    use sqlx::SqlSafeStr;
    use sqlx::migrate::{Migration, MigrationType};

    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json")).unwrap();
    for row in vectors["Proxiima.Migrations.appliesCoreMigration"]
        .as_array()
        .unwrap()
    {
        let lane = match row["in"][0].as_str().unwrap() {
            "local" => VectorStorage::Local,
            "hostIndex" => VectorStorage::HostIndex,
            value => panic!("unknown vector lane {value}"),
        };
        let description = if row["in"][1].as_bool().unwrap() {
            "pgvector local vectors"
        } else {
            "baseline"
        };
        let migration = Migration::new(
            1,
            Cow::Borrowed(description),
            MigrationType::Simple,
            "SELECT 1".into_sql_str(),
            false,
        );
        assert_eq!(row["out"], lane.applies(&migration), "{row}");
    }
}

#[tokio::test]
async fn recency_upgrade_reuses_existing_core_index_names() -> Result<(), Box<dyn std::error::Error>>
{
    let (pg, _database) =
        proxiima_storage_pg::test_fixtures::fresh_pg("core_recency_upgrade").await;
    let mut tx = pg.pool_for_tests().begin().await?;
    let indexes = "SELECT indexrelid::bigint FROM pg_index
                    WHERE indrelid = 'proxiima_core.projection'::regclass ORDER BY indexrelid";
    let original: Vec<i64> = sqlx::query_scalar(indexes).fetch_all(tx.as_mut()).await?;
    for rename in [
        "ALTER INDEX proxiima_core.projection_owner_id_schema_id_memory_id_idx RENAME TO projection_owner_schema_t_idx",
        "ALTER INDEX proxiima_core.projection_owner_schema_t_idx RENAME TO existing_recency",
    ] {
        sqlx::query(proxiima_core::SqlText::new(rename))
            .execute(tx.as_mut())
            .await?;
        sqlx::raw_sql(include_str!(
            "../../migrations/0084_projection_owner_schema_recency.sql"
        ))
        .execute(tx.as_mut())
        .await?;
        let upgraded: Vec<i64> = sqlx::query_scalar(indexes).fetch_all(tx.as_mut()).await?;
        assert_eq!(upgraded, original);
    }
    tx.rollback().await?;
    Ok(())
}

/// A store with search rows filed under another schema than their memory's,
/// beside the right row and alone, gets the memory key and keeps the right row.
#[tokio::test]
async fn the_memory_key_upgrade_drops_misfiled_search_rows()
-> Result<(), Box<dyn std::error::Error>> {
    let (pg, _database) = proxiima_storage_pg::test_fixtures::fresh_pg("core_memory_key").await;
    let pool = pg.pool_for_tests();
    let user = proxiima_core::UserId::new(uuid::Uuid::now_v7());
    proxiima_storage_pg::test_fixtures::create_user(pool, user).await?;
    let person = proxiima_core::OwnerId::from(user);
    let mut memories = Vec::new();
    for _ in 0..2 {
        let fact = proxiima_storage_pg::test_fixtures::TestMemory::fact();
        memories.push(fact.create(&pg, person).await?.memory_id.into_inner());
    }
    let mut before = pool.begin().await?;
    sqlx::raw_sql(
        "ALTER TABLE proxiima_core.projection
             DROP CONSTRAINT projection_pkey, ADD PRIMARY KEY (memory_id, schema_id);
         DELETE FROM public._sqlx_migrations WHERE version = 108;",
    )
    .execute(&mut *before)
    .await?;
    let [doubled, alone] = memories[..] else {
        unreachable!("two memories")
    };
    for (memory, schema) in [
        (doubled, "core/test-fact-v1"),
        (doubled, "core/utterance-v1"),
        (alone, "core/utterance-v1"),
    ] {
        sqlx::query(
            "INSERT INTO proxiima_core.projection (memory_id, schema_id, owner_id, search_tsv)
             VALUES ($1, $2, $3, to_tsvector('simple', 'words'))",
        )
        .bind(memory)
        .bind(schema)
        .bind(person.into_inner())
        .execute(&mut *before)
        .await?;
    }
    before.commit().await?;

    apply_current_migrations(&pg).await?;

    let kept: Vec<(uuid::Uuid, String)> = sqlx::query_as(
        "SELECT memory_id, schema_id FROM proxiima_core.projection ORDER BY memory_id",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(kept, [(doubled, "core/test-fact-v1".to_owned())]);
    let key: i32 = sqlx::query_scalar(
        "SELECT cardinality(conkey) FROM pg_constraint
          WHERE conrelid = 'proxiima_core.projection'::regclass AND contype = 'p'",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(key, 1);
    Ok(())
}

trait DatabaseFixture {
    fn pool_for_tests(&self) -> &sqlx::PgPool;
}

impl DatabaseFixture for PgStorage {
    fn pool_for_tests(&self) -> &sqlx::PgPool {
        self.pool_for_tests()
    }
}

async fn apply_current_migrations(
    pg: &impl DatabaseFixture,
) -> Result<(), proxiima_core::StorageError> {
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pg.pool_for_tests())
        .await
        .map_err(|error| proxiima_core::StorageError::Unavailable(error.to_string()))?;
    let (_, platform_url) = proxiima_pg_testkit::split_role_urls(&database)
        .await
        .map_err(|error| proxiima_core::StorageError::Unavailable(error.to_string()))?;
    let migration = proxiima_storage_pg::PgMigrationStorage::connect_with_config(
        &platform_url,
        proxiima_storage_pg::PgPoolConfig::default(),
        proxiima_storage_pg::PgTuning::default(),
    )
    .await?;
    migration.run_migrations().await
}

async fn table_exists(pg: &impl DatabaseFixture, table_name: &str) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
             SELECT 1
               FROM information_schema.tables
              WHERE table_schema = 'proxiima_core'
                AND table_name = $1
         )",
    )
    .bind(table_name)
    .fetch_one(pg.pool_for_tests())
    .await
    .expect("table inventory query should succeed")
}

async fn column_exists(pg: &impl DatabaseFixture, table: &str, column: &str) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
             SELECT 1
               FROM information_schema.columns
              WHERE table_schema = 'proxiima_core'
                AND table_name = $1
                AND column_name = $2
         )",
    )
    .bind(table)
    .bind(column)
    .fetch_one(pg.pool_for_tests())
    .await
    .expect("column inventory query should succeed")
}

async fn index_exists(pg: &impl DatabaseFixture, index_name: &str) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
             SELECT 1
               FROM pg_indexes
              WHERE schemaname = 'proxiima_core'
                AND indexname = $1
         )",
    )
    .bind(index_name)
    .fetch_one(pg.pool_for_tests())
    .await
    .expect("index inventory query should succeed")
}

/// SQL keywords a relation name can follow. An identifier reached any other
/// way (a column, a function call, prose) is not a relation reference.
const RELATION_KEYWORDS: [&str; 5] = ["FROM", "INTO", "UPDATE", "JOIN", "TABLE"];

/// Every `proxiima_core.<relation>` named by a keyword-led SQL fragment under
/// `crates/storage-pg/src`.
fn core_relations_named_in_storage_sql() -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    collect_relations(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src").as_path(),
        &mut found,
    );
    // These relations were removed in an earlier release; their historical
    // source references are intentionally retained only in release history.
    for retired in ["announce", "mcp_call_logged_v1", "wake_config"] {
        found.remove(retired);
    }
    assert!(
        found.len() > 10,
        "the scan found only {found:?}; it stopped reading the sources it exists to read"
    );
    found
}

fn collect_relations(dir: &Path, found: &mut BTreeSet<String>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|err| panic!("read {}: {err}", dir.display()));
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            collect_relations(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
            let mut named = BTreeSet::new();
            collect_relations_in_source(&source, &mut named);
            // A file that CREATEs a relation is that relation's source, so
            // the migration is not required to be. This is how the in-crate
            // PG suites' fixture tables stay out of the claim without
            // pardoning the files that hold them: every other relation they
            // name is still checked.
            for created in relations_created_in_source(&source) {
                named.remove(&created);
            }
            found.extend(named);
        }
    }
}

/// Relations this source itself creates (`CREATE TABLE proxiima_core.<name>`,
/// with or without `IF NOT EXISTS`).
fn relations_created_in_source(source: &str) -> BTreeSet<String> {
    let mut created = BTreeSet::new();
    let mut rest = source;
    while let Some(at) = rest.find("CREATE TABLE ") {
        let tail = &rest[at + "CREATE TABLE ".len()..];
        rest = tail;
        let tail = tail
            .trim_start()
            .strip_prefix("IF NOT EXISTS ")
            .unwrap_or(tail);
        let Some(qualified) = tail.trim_start().strip_prefix("proxiima_core.") else {
            continue;
        };
        let name: String = qualified
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
            .collect();
        if !name.is_empty() {
            created.insert(name);
        }
    }
    created
}

fn collect_relations_in_source(source: &str, found: &mut BTreeSet<String>) {
    for keyword in RELATION_KEYWORDS {
        let mut rest = source;
        while let Some(at) = rest.find(keyword) {
            let tail = &rest[at + keyword.len()..];
            rest = tail;
            if !tail.starts_with(|ch: char| ch.is_whitespace()) {
                continue;
            }
            let Some(qualified) = tail.trim_start().strip_prefix("proxiima_core.") else {
                continue;
            };
            let name: String = qualified
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                .collect();
            // `FROM proxiima_core.lexical_tsv(...)` is a set-returning call,
            // not a relation.
            let suffix = &qualified[name.len()..];
            let function = suffix.starts_with('(')
                || suffix
                    .strip_prefix("{}")
                    .is_some_and(|rest| rest.starts_with('('));
            if !name.is_empty() && !function {
                found.insert(name);
            }
        }
    }
}

/// A relation this crate's SQL names but the migration does not create fails at
/// run time with 42P01 and nowhere else: the Rust surface compiles, and the
/// first caller to reach it is the one that finds out.
#[tokio::test]
async fn every_core_relation_named_in_storage_sql_exists() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;

        let mut missing = Vec::new();
        for relation in core_relations_named_in_storage_sql() {
            let exists: bool =
                sqlx::query_scalar("SELECT to_regclass('proxiima_core.' || $1::text) IS NOT NULL")
                    .bind(&relation)
                    .fetch_one(pg.pool_for_tests())
                    .await?;
            if !exists {
                missing.push(relation);
            }
        }
        assert!(
            missing.is_empty(),
            "storage-pg SQL names proxiima_core relations the migration does not create: {missing:?}"
        );
        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("core relation inventory test failed");
}

/// `body` with each `--` and `/* */` comment outside a single-quoted string
/// replaced by a space, so a comment neither hides a raise nor supplies an
/// option.
fn without_comments(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    let mut quoted = false;
    while let Some(character) = rest.chars().next() {
        if !quoted && rest.starts_with("--") {
            rest = rest.find('\n').map_or("", |end| &rest[end..]);
            out.push(' ');
        } else if !quoted && rest.starts_with("/*") {
            rest = rest.find("*/").map_or("", |end| &rest[end + 2..]);
            out.push(' ');
        } else {
            quoted ^= character == '\'';
            out.push(character);
            rest = &rest[character.len_utf8()..];
        }
    }
    out
}

/// Every statement in `body` that raises an error: each `RAISE` up to the
/// first `;` outside a single-quoted string, whitespace collapsed. A message
/// level below an error and the bare re-raise of a handler raise nothing new.
fn raise_statements(body: &str) -> Vec<String> {
    const NOT_AN_ERROR: [&str; 5] = ["DEBUG", "LOG", "INFO", "NOTICE", "WARNING"];
    let body = without_comments(body);
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let upper = body.to_ascii_uppercase();
    let mut statements = Vec::new();
    for (start, _) in upper.match_indices("RAISE") {
        let word_starts = start == 0 || !upper.as_bytes()[start - 1].is_ascii_alphanumeric();
        let rest = &upper[start + "RAISE".len()..];
        let word_ends = rest.starts_with([' ', ';']);
        if !(word_starts && word_ends) {
            continue;
        }
        let level = rest.trim_start().split([' ', ';']).next().unwrap_or("");
        if level.is_empty() || NOT_AN_ERROR.contains(&level) {
            continue;
        }
        let mut quoted = false;
        let mut end = body.len();
        for (offset, character) in body[start..].char_indices() {
            match character {
                '\'' => quoted = !quoted,
                ';' if !quoted => {
                    end = start + offset;
                    break;
                }
                _ => {}
            }
        }
        statements.push(body[start..end].trim_end().to_owned());
    }
    statements
}

#[test]
fn the_raise_scanner_finds_every_error_form() {
    let body = "BEGIN\n  RAISE\n   EXCEPTION 'a; b' USING ERRCODE = 'PX002';\n  \
                raise  'bare';\n  RAISE unique_violation;\n  RAISE NOTICE 'n';\n  \
                RAISE/* c */EXCEPTION 'x -- y' /* ERRCODE = 'PX002' */;\n  \
                -- RAISE EXCEPTION 'in a comment';\n  \
                PERFORM praise();\n  EXCEPTION WHEN OTHERS THEN RAISE;\nEND";
    let found = raise_statements(body);
    assert_eq!(
        found,
        [
            "RAISE EXCEPTION 'a; b' USING ERRCODE = 'PX002'",
            "raise 'bare'",
            "RAISE unique_violation",
            "RAISE EXCEPTION 'x -- y'",
        ]
    );
    assert_eq!(using_value(&found[3], "ERRCODE"), None);
}

/// The quoted value after `key = '` in a `RAISE ... USING` statement.
fn using_value<'a>(statement: &'a str, key: &str) -> Option<&'a str> {
    let marker = format!("{key} = '");
    let from = statement.find(&marker)? + marker.len();
    let length = statement[from..].find('\'')?;
    Some(&statement[from..from + length])
}

/// Core SQL refuses with two SQLSTATEs and nothing else: `PX001` names a
/// storage rule through its CONSTRAINT, `PX002` is a backstop. One raise is
/// control flow of its own function and keeps its code.
#[tokio::test]
async fn every_core_raise_carries_a_refusal_code() {
    use proxiima_core::StorageRule;

    const BACKSTOP: &str = proxiima_core::ledger!(Proxiima.DatabaseAuthority.backstopSqlstate);
    const RULE: &str = proxiima_core::ledger!(Proxiima.DatabaseAuthority.ruleSqlstate);
    const CONTROL_FLOW: [(&str, &str); 1] = [("live_memory_owners_as", "P7677")];
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;
        let functions: Vec<(String, String)> = sqlx::query_as(
            "SELECT p.proname::text, p.prosrc
               FROM pg_proc p
               JOIN pg_namespace n ON n.oid = p.pronamespace
              WHERE n.nspname = 'proxiima_core' AND p.prolang = (
                    SELECT oid FROM pg_language WHERE lanname = 'plpgsql')
              ORDER BY p.proname, p.oid",
        )
        .fetch_all(pg.pool_for_tests())
        .await?;

        let mut raised = BTreeSet::new();
        let mut unclassified = Vec::new();
        for (function, body) in &functions {
            for statement in raise_statements(body) {
                let errcode = using_value(&statement, "ERRCODE");
                let constraint = using_value(&statement, "CONSTRAINT");
                let classified = match (errcode, constraint) {
                    (Some(BACKSTOP), None) => true,
                    (Some(RULE), Some(name)) => {
                        let known = !matches!(StorageRule::parse(name), StorageRule::Unknown(_));
                        if known {
                            raised.insert(name.to_owned());
                        }
                        known
                    }
                    (Some(code), None) => CONTROL_FLOW.contains(&(function.as_str(), code)),
                    _ => false,
                };
                if !classified {
                    unclassified.push(format!("{function}: {statement}"));
                }
            }
        }
        assert!(
            unclassified.is_empty(),
            "RAISE EXCEPTION without PX002, or PX001 with a known rule:\n{}",
            unclassified.join("\n")
        );
        let unraised: Vec<&str> = StorageRule::ALL
            .iter()
            .map(StorageRule::name)
            .filter(|name| !raised.contains(*name))
            .collect();
        assert!(
            unraised.is_empty(),
            "storage rules no core function raises: {unraised:?}"
        );
        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("core raise catalog test failed");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn migrations_apply_to_fresh_db() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());

    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }

    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;

        for table in [
            "owners",
            "memory",
            "memory_head",
            "ingest_keys",
            "cold_purge_pending",
            "erased_pin_target",
            "delegated_authority_grants",
            "source_cursors",
        ] {
            assert!(
                table_exists(&pg, table).await,
                "empty apply must create proxiima_core.{table}"
            );
        }
        for dead in [
            "compliance_audit_log",
            "owner_fact_retention",
            "owner_legal_holds",
            "edges",
            "fact_entities",
            "fact_receipts",
            "memories",
            "goals",
            "change_event",
            "compliance_suppression_keys",
        ] {
            assert!(
                !table_exists(&pg, dead).await,
                "the migration must not create dead table {dead}"
            );
        }

        assert!(
            !column_exists(&pg, "memory", "owner_kind").await,
            "owner_kind must not live on memory"
        );
        assert!(
            !column_exists(&pg, "embeddings", "owner_kind").await,
            "embeddings carry owner_id only"
        );
        assert!(
            !column_exists(&pg, "embeddings", "entity_kind").await,
            "embeddings carry entity_id only"
        );
        assert!(
            !table_exists(&pg, "cooled").await,
            "0040 drops the cooled table: forget keeps the memory row (#488)"
        );
        assert!(
            !column_exists(&pg, "cold_purge_pending", "compliance_operation_id").await,
            "the purge queue is the debt; it attributes itself to no journal"
        );
        assert!(
            !column_exists(&pg, "erased_pin_target", "owner_id").await,
            "erased pin witnesses are owner-free technical metadata"
        );
        let witness_kinds: Vec<String> = sqlx::query_scalar(
            "SELECT e.enumlabel::text
               FROM pg_enum e
               JOIN pg_type t ON t.oid = e.enumtypid
               JOIN pg_namespace n ON n.oid = t.typnamespace
              WHERE n.nspname = 'proxiima_core' AND t.typname = 'pin_target_kind'
              ORDER BY e.enumsortorder",
        )
        .fetch_all(pg.pool_for_tests())
        .await?;
        assert_eq!(
            witness_kinds,
            vec!["fact", "abstraction", "perspective", "goal"],
            "witness kind is the closed target vocabulary"
        );

        // A COMMENT is not a comment. `COMMENT ON` writes to pg_description,
        // which ships into every deployment's catalog and comes back out of
        // \d+, information_schema and every schema-dump tool an operator
        // points at the database. A statute named there is the substrate
        // asserting a legal position on behalf of a host it has never met —
        // and a migration is the one place a wrong claim is hardest to
        // retract, because it is already applied.
        //
        // Comments that describe the MECHANISM are welcome and there are
        // many. This asks only that none of them argue from a regulation.
        let statute_comments: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint
               FROM pg_description d
               JOIN pg_class c ON c.oid = d.objoid
               JOIN pg_namespace n ON n.oid = c.relnamespace
              WHERE n.nspname LIKE 'proxiima%'
                AND (d.description ~* '(Art\\.|Article)\\s+[0-9]+'
                  OR d.description ~* '\\m(GDPR|DSGVO)\\M')",
        )
        .fetch_one(pg.pool_for_tests())
        .await
        .expect("pg_description scan");
        assert_eq!(
            statute_comments, 0,
            "no shipped catalog comment may name a statute; found {statute_comments}"
        );
        assert!(
            column_exists(&pg, "memory", "schema_id").await,
            "schema_id is on each memory row (same value as the handle)"
        );
        assert!(
            column_exists(&pg, "memory", "sidecar_tables").await,
            "forget dumps the per-t stamp, not the registry"
        );
        assert!(
            column_exists(&pg, "agent_note_v1", "embed_text").await,
            "drain reads stored sidecar embed_text"
        );
        assert!(
            column_exists(&pg, "goal", "embed_text").await,
            "drain reads a Goal's text from its own row"
        );
        assert!(
            !column_exists(&pg, "memory", "schema_version").await,
            "no schema_version"
        );
        assert!(
            column_exists(&pg, "memory", "owner_id").await,
            "memory.owner_id is required"
        );
        assert!(
            !column_exists(&pg, "group_memberships", "created_at").await,
            "group_memberships has no created_at; list_group_members must not ORDER BY it"
        );
        assert!(
            column_exists(&pg, "goal", "parent_handle").await,
            "a decompose child names its parent series (#514)"
        );

        for index in [
            "memory_owner_handle_t_idx",
            "memory_owner_t_handle_idx",
            "memory_owner_schema_t_idx",
            "memory_forgotten_owner_t_idx",
            "memory_blob_id_idx",
            "memory_origins_gin",
            "memory_refs_gin",
            "memory_head_owner_schema_idx",
            "memory_head_owner_kind_idx",
            "memory_head_owner_fact_t_idx",
            "memory_head_owner_abstraction_t_idx",
            "memory_head_owner_perspective_t_idx",
            "group_memberships_member_user_id_idx",
            "embedding_jobs_pending_claim_idx",
            "owners_kind_idx",
            "embeddings_hnsw_d384",
            "embeddings_hnsw_d768",
            "embeddings_hnsw_d1024",
            "embeddings_hnsw_d1536",
            "embeddings_hnsw_d2048",
            "embeddings_hnsw_d3072",
            "embeddings_owner_model_idx",
            "embedding_heads_owner_model_idx",
            "vector_index_debt_owner_model_idx",
            "goal_owner_state_t_idx",
            "goal_owner_t_handle_idx",
            "goal_parent_handle_idx",
            "sketch_owner_t_idx",
            // ONE composite GIN for the whole spiice, not one per sidecar.
            "core_projection_owner_tsv_gin",
        ] {
            assert!(
                index_exists(&pg, index).await,
                "missing declared index {index}"
            );
        }

        for retired in [
            // One partial index per width lane replaced the fixed-width one.
            "idx_embeddings_vec_hnsw",
            "agent_note_v1_search_tsv_gin",
            "utterance_v1_search_tsv_gin",
            "agent_derivation_v1_search_tsv_gin",
            "interpretation_v1_search_tsv_gin",
            "sketch_search_tsv_gin",
        ] {
            assert!(
                !index_exists(&pg, retired).await,
                "the projection replaced the per-sidecar GIN {retired}"
            );
        }

        assert!(
            table_exists(&pg, "projection").await,
            "spiice #0 declares a projection table"
        );
        for (table, column) in [
            ("agent_note_v1", "search_tsv"),
            ("agent_note_v1", "lexical_language"),
            ("utterance_v1", "search_tsv"),
            ("utterance_v1", "lexical_language"),
            ("agent_derivation_v1", "search_tsv"),
            ("agent_derivation_v1", "lexical_language"),
            ("interpretation_v1", "search_tsv"),
            ("interpretation_v1", "lexical_language"),
            ("sketch", "search_tsv"),
            ("sketch", "lexical_language"),
        ] {
            assert!(
                !column_exists(&pg, table, column).await,
                "the projection took {table}.{column} over"
            );
        }
        for column in [
            "memory_id",
            "schema_id",
            "owner_id",
            "search_tsv",
            "tag",
            "lexical_language",
        ] {
            assert!(
                column_exists(&pg, "projection", column).await,
                "the generator emits projection.{column}"
            );
        }

        // A fresh database applies the embedded core set and nothing else.
        // Derived from the migrator rather than a hardcoded count: the baseline was
        // one file, and every release after it appends one, so a literal here
        // would have to be edited by each additive migration and would say
        // nothing about which versions actually landed.
        let applied: Vec<i64> = sqlx::query_scalar(
            "SELECT version FROM public._sqlx_migrations
              WHERE success ORDER BY version",
        )
        .fetch_all(pg.pool_for_tests())
        .await?;
        let embedded: Vec<i64> = proxiima_storage_pg::core_migrator()
            .iter()
            .map(|migration| migration.version)
            .collect();
        assert_eq!(
            applied, embedded,
            "a fresh database applies exactly the embedded core migration set"
        );

        let grounding_vol: String = sqlx::query_scalar(
            "SELECT provolatile::text
               FROM pg_proc p
               JOIN pg_namespace n ON n.oid = p.pronamespace
              WHERE n.nspname = 'proxiima_core'
                AND p.proname = 'pins_have_grounding_support'",
        )
        .fetch_one(pg.pool_for_tests())
        .await?;
        assert_eq!(
            grounding_vol, "v",
            "pins_have_grounding_support must be VOLATILE so B2 sees post-lock rows"
        );

        // The owners table is seeded by nothing: every owner row is minted
        // by a write (`ensure_owner_row`), including a transfer destination.
        let seeded_owners: i64 =
            sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.owners")
                .fetch_one(pg.pool_for_tests())
                .await?;
        assert_eq!(seeded_owners, 0, "a fresh database seeds no owner rows");
        let owner_kinds: Vec<String> = sqlx::query_scalar(
            "SELECT e.enumlabel::text
               FROM pg_enum e
               JOIN pg_type t ON t.oid = e.enumtypid
               JOIN pg_namespace n ON n.oid = t.typnamespace
              WHERE n.nspname = 'proxiima_core' AND t.typname = 'owner_kind'
              ORDER BY e.enumsortorder",
        )
        .fetch_all(pg.pool_for_tests())
        .await?;
        assert_eq!(
            owner_kinds,
            vec!["personal".to_string(), "group".to_string()],
            "owner_kind carries exactly the two owner kinds"
        );

        let owner_null: (i64,) = sqlx::query_as(
            "SELECT count(*)::bigint FROM information_schema.columns
              WHERE table_schema = 'proxiima_core'
                AND table_name IN ('memory', 'memory_head', 'ingest_keys', 'announce', 'owners')
                AND column_name = 'owner_id'
                AND is_nullable = 'YES'",
        )
        .fetch_one(pg.pool_for_tests())
        .await?;
        assert_eq!(owner_null.0, 0, "owner_id must be NOT NULL");

        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("migrations integration test failed");
}

/// The final embedding lanes reject unsupported dimensions and mismatched
/// vector widths.
#[tokio::test]
async fn embedding_lanes_refuse_unsupported_dimensions_and_widths() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name)
        .await
        .expect("PG is required for migrations tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let owner_id = Uuid::now_v7();
        create_user(pool, UserId::new(owner_id)).await?;
        for (dim, width, check) in [
            (512_i16, 512_i32, "embeddings_dim_lane_chk"),
            (1024, 768, "embeddings_vec_width_chk"),
        ] {
            // Raw INSERT on purpose: the CHECKs under test refuse a lane and a width the embedding
            // write never produces.
            let err = sqlx::query(
                "INSERT INTO proxiima_core.embeddings (entity_id, model_id, dim, vec, owner_id)
                 VALUES ($1, 'legacy-model', $2, array_fill(0.5::real, ARRAY[$3])::vector, $4)",
            )
            .bind(Uuid::now_v7())
            .bind(dim)
            .bind(width)
            .bind(owner_id)
            .execute(pool)
            .await
            .expect_err("the width CHECKs refuse the row");
            assert_eq!(
                err.as_database_error()
                    .and_then(sqlx::error::DatabaseError::code),
                Some("23514".into()),
                "{dim}/{width}: {err}"
            );
            assert!(err.to_string().contains(check), "{dim}/{width}: {err}");
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("embedding lane check test failed");
}

/// A staged upload content hash remains exactly 32 bytes.
#[tokio::test]
async fn blob_upload_content_hash_rejects_noncanonical_length() {
    const MAX_STORE_BYTES: usize =
        proxiima_core::ledger!(Proxiima.ObjectMaintenance.storeIdMaxBytes);
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name)
        .await
        .expect("PG is required for migrations tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let owner = Uuid::now_v7();
        create_user(pool, UserId::new(owner)).await?;
        let upload = Uuid::now_v7();
        // Raw INSERT: no write path for blob_uploads reachable from test fixtures
        sqlx::query(
            "INSERT INTO proxiima_core.blob_uploads
                (upload_id, owner_id, bucket, object_store, object_key, filename, mime,
                 expected_byte_len, expires_at)
             VALUES ($1, $2, 'bucket', 's3:aws/bucket', 'objects/test', 'test',
                     'application/octet-stream', 1, now() + interval '1 day')",
        )
        .bind(upload)
        .bind(owner)
        .execute(pool)
        .await?;
        let store_at_limit = format!("s3:aws/{}", "b".repeat(MAX_STORE_BYTES - "s3:aws/".len()));
        let update_store =
            "UPDATE proxiima_core.blob_uploads SET object_store = $1 WHERE upload_id = $2";
        sqlx::query(update_store)
            .bind(&store_at_limit)
            .bind(upload)
            .execute(pool)
            .await?;
        let too_long = sqlx::query(update_store)
            .bind(format!("{store_at_limit}b"))
            .bind(upload)
            .execute(pool)
            .await
            .expect_err("the upload store identity byte bound");
        assert_eq!(
            too_long
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code),
            Some("23514".into())
        );
        let malformed = sqlx::query(
            "UPDATE proxiima_core.blob_uploads SET content_hash = decode('00', 'hex')
              WHERE upload_id = $1",
        )
        .bind(upload)
        .execute(pool)
        .await
        .expect_err("content identity is exactly 32 bytes");
        assert_eq!(
            malformed
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code),
            Some("23514".into())
        );
        assert!(
            malformed
                .to_string()
                .contains("blob_uploads_content_hash_chk"),
            "{malformed}"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("blob upload content hash test failed");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reference_integrity_migration_enforces_goal_refs() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(pool, user).await?;

        let goal_t = TestGoal::new("reference-goal")
            .title("reference target")
            .create(&pg, owner)
            .await?
            .t;
        let fact_handle = Uuid::now_v7();
        let fact_t = Uuid::now_v7();
        // Raw INSERT: a Fact's Goal reference is admitted by the engine's fact authorization. The
        // builders in the test fixtures write below it, and none fills `goal_refs`. Head and row.
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             VALUES ($1, 'fact', 'test/fact-v1', $2, $3)",
        )
        .bind(fact_handle)
        .bind(user.into_inner())
        .bind(fact_t)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.memory
                 (handle, t, kind, owner_id, schema_id, goal_refs, occurred_at, \"by\", via)
             VALUES ($1, $2, 'fact', $3, 'test/fact-v1', ARRAY[$4]::uuid[], uuid_extract_timestamp($2), '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
        )
        .bind(fact_handle)
        .bind(fact_t)
        .bind(user.into_inner())
        .bind(goal_t)
        .execute(pool)
        .await?;

        // Origins are Memory-only. Include a real Fact origin so the
        // grounding check cannot be the reason this insert is rejected.
        let source_t = TestMemory::fact()
            .create(&pg, owner)
            .await?
            .memory_id
            .into_inner();

        let content_id = create_content(pool, owner, "test/abstraction-v1", [7; 32]).await?;
        let abstraction_handle = Uuid::now_v7();
        let abstraction_t = Uuid::now_v7();
        // Raw INSERT on purpose: the row under test, an Abstraction with a Goal among its origins.
        // Head and row.
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             VALUES ($1, 'abstraction', 'test/abstraction-v1', $2, $3)",
        )
        .bind(abstraction_handle)
        .bind(user.into_inner())
        .bind(abstraction_t)
        .execute(pool)
        .await?;
        let err = sqlx::query(
            "INSERT INTO proxiima_core.memory
                 (handle, t, kind, owner_id, schema_id, origins, content_id, \"by\", via)
             VALUES ($1, $2, 'abstraction', $3, 'test/abstraction-v1',
                     ARRAY[$4, $5]::uuid[], $6, '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
        )
        .bind(abstraction_handle)
        .bind(abstraction_t)
        .bind(user.into_inner())
        .bind(source_t)
        .bind(goal_t)
        .bind(content_id)
        .execute(pool)
        .await
        .expect_err("a Goal cannot be an origin target");
        let err = proxiima_storage_pg::map_err(err);
        assert!(
            matches!(
                err,
                proxiima_core::StorageError::Refused {
                    rule: proxiima_core::StorageRule::OriginPinMissing,
                    ..
                }
            ),
            "a Goal is not a Memory an origin can pin: {err:?}"
        );

        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("reference-integrity migration test failed");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn erased_pin_target_direct_insert_is_rejected_and_delete_records_kind() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        create_user(pool, user).await?;
        let t = TestMemory::fact()
            .create(&pg, OwnerId::from(user))
            .await?
            .memory_id
            .into_inner();

        // Raw INSERT on purpose: the statement under test is a direct witness insert.
        let err = sqlx::query(
            "INSERT INTO proxiima_core.erased_pin_target (t, kind)
             VALUES ($1, 'fact')",
        )
        .bind(t)
        .execute(pool)
        .await
        .expect_err("a direct witness insert must be rejected");
        assert!(
            err.to_string()
                .contains("written only by a target deletion trigger"),
            "direct witness insert must name its trusted writer: {err}"
        );

        sqlx::query("DELETE FROM proxiima_core.memory WHERE t = $1")
            .bind(t)
            .execute(pool)
            .await?;
        let kind: String = sqlx::query_scalar(
            "SELECT kind::text FROM proxiima_core.erased_pin_target WHERE t = $1",
        )
        .bind(t)
        .fetch_one(pool)
        .await?;
        assert_eq!(kind, "fact");

        let err =
            sqlx::query("UPDATE proxiima_core.erased_pin_target SET kind = 'goal' WHERE t = $1")
                .bind(t)
                .execute(pool)
                .await
                .expect_err("witnesses are immutable");
        assert!(err.to_string().contains("append-only"), "got: {err}");

        let err = sqlx::query("DELETE FROM proxiima_core.erased_pin_target WHERE t = $1")
            .bind(t)
            .execute(pool)
            .await
            .expect_err("witnesses are permanent");
        assert!(err.to_string().contains("append-only"), "got: {err}");
        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("erased pin target writer test failed");
}

/// A witness is compatible only with the kind it records.  This deliberately
/// corrupts that metadata inside a rolled-back fixture transaction so the
/// database path is exercised: the attempted hard delete must fail closed and
/// leave the original witness intact.  The same witness must also block Goal
/// identity reuse.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn conflicting_witness_rejects_delete_and_goal_t_reuse() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        let owner = user.into_inner();
        create_user(pool, user).await?;
        let t = TestMemory::fact()
            .create(&pg, OwnerId::from(user))
            .await?
            .memory_id
            .into_inner();
        sqlx::query("DELETE FROM proxiima_core.memory WHERE t = $1")
            .bind(t)
            .execute(pool)
            .await?;
        let witness: String = sqlx::query_scalar(
            "SELECT kind::text FROM proxiima_core.erased_pin_target WHERE t = $1",
        )
        .bind(t)
        .fetch_one(pool)
        .await?;
        assert_eq!(witness, "fact");

        // Goal identity reuse is a whole-transaction refusal: the temporary
        // head must not survive the failed Goal insert.
        let mut tx = pool.begin().await?;
        let goal_handle = Uuid::now_v7();
        // Raw INSERT on purpose: the row under test, a Goal on the `t` of an erased Memory. Head
        // and row.
        sqlx::query(
            "INSERT INTO proxiima_core.goal_head (handle, schema_id, owner_id, t)
             VALUES ($1, 'core/task-v1', $2, $3)",
        )
        .bind(goal_handle)
        .bind(owner)
        .bind(t)
        .execute(&mut *tx)
        .await?;
        let err = sqlx::query(
            "INSERT INTO proxiima_core.goal
                 (handle, t, owner_id, title, state, request_id, \"by\", via)
             VALUES ($1, $2, $3, 'reused', 'Active', 'reused-witness', '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
        )
        .bind(goal_handle)
        .bind(t)
        .bind(owner)
        .execute(&mut *tx)
        .await
        .expect_err("a Goal cannot reuse an erased Memory witness t");
        assert!(
            err.to_string().contains("collides") || err.to_string().contains("erased target"),
            "Goal t reuse must name the witness collision: {err}"
        );
        tx.rollback().await?;
        let goal_rows: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM proxiima_core.goal_head WHERE handle = $1",
        )
        .bind(goal_handle)
        .fetch_one(pool)
        .await?;
        assert_eq!(goal_rows, 0, "failed Goal reuse leaves no head behind");

        let replacement_handle = Uuid::now_v7();
        let mut tx = pool.begin().await?;
        sqlx::query("ALTER TABLE proxiima_core.memory DISABLE TRIGGER memory_pin_checks")
            .execute(&mut *tx)
            .await?;
        // Raw INSERT on purpose: a fixture-only resurrection on an erased `t`, with the pin
        // trigger off, creates a live row solely to drive the hard-delete trigger against a
        // conflicting witness kind. Head and row.
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             VALUES ($1, 'fact', 'core/test-v1', $2, $3)",
        )
        .bind(replacement_handle)
        .bind(owner)
        .bind(t)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.memory (handle, t, kind, owner_id, schema_id, occurred_at, \"by\", via)
             VALUES ($1, $2, 'fact', $3, 'core/test-v1', now(), '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
        )
        .bind(replacement_handle)
        .bind(t)
        .bind(owner)
        .execute(&mut *tx)
        .await?;
        // The insert queued the holder counters, and a table with queued
        // trigger events cannot be altered: run it now.
        sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
            .execute(&mut *tx)
            .await?;
        sqlx::query("ALTER TABLE proxiima_core.memory ENABLE TRIGGER memory_pin_checks")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;

        // Fixture corruption changes only the witness kind; all production
        // append-only protection is restored before the corrupted state is
        // committed, so the following DELETE observes a pre-existing conflict.
        let mut tx = pool.begin().await?;
        sqlx::query(
            "ALTER TABLE proxiima_core.erased_pin_target
             DISABLE TRIGGER erased_pin_target_append_only",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE proxiima_core.erased_pin_target SET kind = 'goal' WHERE t = $1")
            .bind(t)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "ALTER TABLE proxiima_core.erased_pin_target
             ENABLE TRIGGER erased_pin_target_append_only",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let mut tx = pool.begin().await?;
        let err = sqlx::query("DELETE FROM proxiima_core.memory WHERE t = $1")
            .bind(t)
            .execute(&mut *tx)
            .await
            .expect_err("a wrong-kind witness must abort the hard delete");
        assert!(
            err.to_string().contains("already records kind")
                || err.to_string().contains("not fact"),
            "wrong-kind deletion must fail closed: {err}"
        );
        tx.rollback().await?;
        let witness_after: String = sqlx::query_scalar(
            "SELECT kind::text FROM proxiima_core.erased_pin_target WHERE t = $1",
        )
        .bind(t)
        .fetch_one(pool)
        .await?;
        assert_eq!(
            witness_after, "goal",
            "a failed delete leaves the conflicting witness intact"
        );
        let replacement_rows: i64 =
            sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.memory WHERE t = $1")
                .bind(t)
                .fetch_one(pool)
                .await?;
        assert_eq!(
            replacement_rows, 1,
            "a failed delete leaves the pre-existing live row intact"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("conflicting witness rollback test failed");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn memory_is_append_only_and_head_t_only() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        let owner = user.into_inner();
        create_user(pool, user).await?;
        let handle = Uuid::now_v7();
        let t = Uuid::now_v7();
        // Raw INSERT on purpose: the test asserts the writer stamp 0x509 survives a transfer, and
        // the Fact write stamps its permit's subject instead. Head and row.
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             VALUES ($1, 'fact', 'core/test-v1', $2, $3)",
        )
        .bind(handle)
        .bind(owner)
        .bind(t)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.memory (handle, t, kind, owner_id, schema_id, origins, refs, occurred_at, \"by\", via)
             VALUES ($1, $2, 'fact', $3, 'core/test-v1', '{}', '{}', uuid_extract_timestamp($2), '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
        )
        .bind(handle)
        .bind(t)
        .bind(owner)
        .execute(pool)
        .await?;

        let err = sqlx::query("UPDATE proxiima_core.memory SET kind = 'abstraction' WHERE t = $1")
            .bind(t)
            .execute(pool)
            .await
            .expect_err("memory is append-only");
        assert!(err.to_string().contains("append-only"), "got: {err}");

        for query in [
            sqlx::query("UPDATE proxiima_core.memory SET \"by\" = $2 WHERE t = $1"),
            sqlx::query("UPDATE proxiima_core.memory SET via = $2 WHERE t = $1"),
        ] {
            let error = query.bind(t).bind(Uuid::now_v7())
                .execute(pool).await.expect_err("writer attribution is append-only");
            assert!(error.to_string().contains("append-only"), "{error}");
        }

        let later = Uuid::now_v7();
        sqlx::query("UPDATE proxiima_core.memory_head SET t = $2 WHERE handle = $1")
            .bind(handle)
            .bind(later)
            .execute(pool)
            .await
            .expect("memory_head.t may move");

        let err = sqlx::query(
            "UPDATE proxiima_core.memory_head SET kind = 'abstraction' WHERE handle = $1",
        )
        .bind(handle)
        .execute(pool)
        .await
        .expect_err("memory_head kind is frozen");
        assert!(err.to_string().contains("frozen"), "got: {err}");

        let err = sqlx::query(
            "UPDATE proxiima_core.memory_head SET schema_id = 'other' WHERE handle = $1",
        )
        .bind(handle)
        .execute(pool)
        .await
        .expect_err("memory_head schema_id is frozen");
        assert!(err.to_string().contains("frozen"), "got: {err}");

        let destination = Uuid::now_v7();
        create_group(pool, GroupId::new(destination)).await?;
        let mut tx = pool.begin().await?;
        sqlx::query("UPDATE proxiima_core.memory_head SET owner_id = $2 WHERE handle = $1")
            .bind(handle)
            .bind(destination)
            .execute(&mut *tx)
            .await
            .expect("memory_head.owner_id may move for an owner transfer");
        sqlx::query("UPDATE proxiima_core.memory SET owner_id = $2 WHERE t = $1")
            .bind(t)
            .bind(destination)
            .execute(&mut *tx)
            .await
            .expect("memory.owner_id may move for an owner transfer");
        tx.commit().await?;
        let moved: Uuid =
            sqlx::query_scalar("SELECT owner_id FROM proxiima_core.memory WHERE t = $1")
                .bind(t)
                .fetch_one(pool)
                .await?;
        assert_eq!(moved, destination);
        let writer: (Uuid, Option<Uuid>) = sqlx::query_as(
            "SELECT \"by\", via FROM proxiima_core.memory WHERE t = $1",
        ).bind(t).fetch_one(pool).await?;
        assert_eq!(writer, (Uuid::from_u128(0x509), None));

        let delegation_id = Uuid::now_v7();
        insert_delegated_grant(pool, delegation_id, owner, owner, writer.0, Some(Uuid::from_u128(0x510)))
            .await?;
        for query in [
            sqlx::query("UPDATE proxiima_core.delegated_authority_grants SET \"by\" = $2 WHERE delegation_id = $1"),
            sqlx::query("UPDATE proxiima_core.delegated_authority_grants SET via = $2 WHERE delegation_id = $1"),
        ] {
            let error = query.bind(delegation_id).bind(Uuid::now_v7())
                .execute(pool).await.expect_err("delegated writer is immutable");
            assert!(error.to_string().contains("append-only"), "{error}");
        }
        let revoked = sqlx::query(
            "UPDATE proxiima_core.delegated_authority_grants
                SET revoked_at = TIMESTAMPTZ '2027-01-01 00:00:00Z', revoked_by_user_id = $2
              WHERE delegation_id = $1",
        ).bind(delegation_id).bind(owner).execute(pool).await?;
        assert_eq!(revoked.rows_affected(), 1, "writer guard must preserve revocation");
        let grant_writer: (Uuid, Option<Uuid>) = sqlx::query_as(
            "SELECT \"by\", via FROM proxiima_core.delegated_authority_grants WHERE delegation_id = $1",
        ).bind(delegation_id).fetch_one(pool).await?;
        assert_eq!(grant_writer, (writer.0, Some(Uuid::from_u128(0x510))));


        // Raw INSERT on purpose: the row under test, a version whose kind differs from its head.
        let err = sqlx::query(
            "INSERT INTO proxiima_core.memory (handle, t, kind, owner_id, schema_id, \"by\", via)
             VALUES ($1, $3, 'abstraction', $2, 'core/test-v1', '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
        )
        .bind(handle)
        .bind(owner)
        .bind(proxiima_core::new_memory_uuid(1))
        .execute(pool)
        .await
        .expect_err("kind must match head");
        let database = err.as_database_error().expect("database refusal");
        assert_eq!(database.code().as_deref(), Some(proxiima_core::ledger!(Proxiima.DatabaseAuthority.ruleSqlstate)), "got: {err}");
        assert_eq!(database.constraint(), Some("series_identity_fixed"), "got: {err}");
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("append-only / head freeze test failed");
}

/// The reference pins of a row, its fork anchor among them, remain
/// append-only after the migration reset.
#[tokio::test]
async fn memory_reference_pins_remain_append_only() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name)
        .await
        .expect("PG is required for migrations tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        create_user(pool, user).await?;
        let t = TestMemory::fact()
            .create(&pg, OwnerId::from(user))
            .await?
            .memory_id
            .into_inner();
        let target = Uuid::now_v7();
        for (column, query) in [
            (
                "refs",
                sqlx::query(
                    "UPDATE proxiima_core.memory SET refs = ARRAY[$1]::uuid[] WHERE t = $2",
                ),
            ),
            (
                "goal_refs",
                sqlx::query(
                    "UPDATE proxiima_core.memory SET goal_refs = ARRAY[$1]::uuid[] WHERE t = $2",
                ),
            ),
            (
                "forked_from",
                sqlx::query("UPDATE proxiima_core.memory SET forked_from = $1 WHERE t = $2"),
            ),
        ] {
            let err = query
                .bind(target)
                .bind(t)
                .execute(pool)
                .await
                .expect_err("reference pins must remain append-only");
            assert!(
                err.to_string().contains("append-only"),
                "{column} refusal: {err}"
            );
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("memory reference append-only test failed");
}

// `Proxiima.Payloads.contentHashBytes`.
#[tokio::test]
async fn content_hash_width_matches_the_released_constraint() {
    const WIDTH: usize = proxiima_core::ledger!(Proxiima.Payloads.contentHashBytes);
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name)
        .await
        .expect("PG is required for migrations tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let owner = Uuid::now_v7();
        create_user(pool, UserId::new(owner)).await?;
        for length in [WIDTH - 1, WIDTH, WIDTH + 1] {
            let write = sqlx::query(
                "INSERT INTO proxiima_core.content (owner_id, schema_id, content_hash)
                 VALUES ($1, 'core/test-fact-v1', $2)",
            )
            .bind(owner)
            .bind(vec![0_u8; length])
            .execute(pool)
            .await;
            if length == WIDTH {
                write?;
            } else {
                let error = write.expect_err("a noncanonical digest must be refused");
                assert_eq!(
                    error
                        .as_database_error()
                        .and_then(|error| error.constraint()),
                    Some("content_hash_len_chk"),
                );
            }
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("Content hash width matches the deployed constraint");
}

/// A memory row's content is repointed only at a content row with the same
/// schema and hash, whatever the owner.
#[tokio::test]
async fn memory_content_is_repointed_only_at_the_same_payload() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name)
        .await
        .expect("PG is required for migrations tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        let other = UserId::new(Uuid::now_v7());
        create_user(pool, user).await?;
        create_user(pool, other).await?;
        let owner = OwnerId::from(user);
        let t = TestMemory::fact()
            .create(&pg, owner)
            .await?
            .memory_id
            .into_inner();
        let schema = "core/test-fact-v1";
        let x = create_content(pool, owner, schema, [1_u8; 32]).await?;
        let repoint = "UPDATE proxiima_core.memory SET content_id = $1 WHERE t = $2";

        let err = sqlx::query(repoint)
            .bind(x)
            .bind(t)
            .execute(pool)
            .await
            .expect_err("a row without content takes none");
        assert!(err.to_string().contains("append-only"), "attach: {err}");

        repoint_content(pool, "t = ANY($1)", &[t], Some(x)).await?;

        let other_hash = create_content(pool, owner, schema, [2_u8; 32]).await?;
        let err = sqlx::query(repoint)
            .bind(other_hash)
            .bind(t)
            .execute(pool)
            .await
            .expect_err("another hash is refused");
        assert!(err.to_string().contains("append-only"), "other hash: {err}");

        let err = sqlx::query("UPDATE proxiima_core.memory SET content_id = NULL WHERE t = $1")
            .bind(t)
            .execute(pool)
            .await
            .expect_err("detaching content is refused");
        assert!(err.to_string().contains("append-only"), "detach: {err}");

        let same = create_content(pool, OwnerId::from(other), schema, [1_u8; 32]).await?;
        sqlx::query(repoint)
            .bind(same)
            .bind(t)
            .execute(pool)
            .await?;
        let now: Option<Uuid> =
            sqlx::query_scalar("SELECT content_id FROM proxiima_core.memory WHERE t = $1")
                .bind(t)
                .fetch_one(pool)
                .await?;
        assert_eq!(now, Some(same));
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("memory content append-only test failed");
}

/// The final Fact occurrence constraint remains immutable and complete.
#[tokio::test]
async fn fact_occurred_at_is_immutable_and_required() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name)
        .await
        .expect("PG is required for migrations tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        let owner = user.into_inner();
        create_user(pool, user).await?;
        let t = TestMemory::fact()
            .create(&pg, OwnerId::from(user))
            .await?
            .memory_id
            .into_inner();
        let refused = sqlx::query(
            "UPDATE proxiima_core.memory SET occurred_at = occurred_at - interval '1 day'
              WHERE t = $1",
        )
        .bind(t)
        .execute(pool)
        .await
        .expect_err("a Fact's occurrence time must not be rewritable");
        assert!(refused.to_string().contains("append-only"), "{refused}");

        let missing = Uuid::now_v7();
        // Raw INSERT on purpose: the row under test, a Fact without an occurrence time. Head and
        // row.
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             VALUES ($1, 'fact', 'core/test-v1', $2, $1)",
        )
        .bind(missing)
        .bind(owner)
        .execute(pool)
        .await?;
        let refused = sqlx::query(
            "INSERT INTO proxiima_core.memory
                 (handle, t, kind, owner_id, schema_id, \"by\", via)
             VALUES ($1, $1, 'fact', $2, 'core/test-v1', '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
        )
        .bind(missing)
        .bind(owner)
        .execute(pool)
        .await
        .expect_err("a Fact without an occurrence time must be refused");
        assert!(
            refused.to_string().contains("memory_fact_occurred_at_chk"),
            "{refused}"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("Fact occurrence constraint test failed");
}

/// The spiice surface is the registry for the core sidecar contract.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn spiice_surface_is_the_registry_and_the_stamp_must_be_a_subset() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());

    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }

    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;

        let declared: Vec<String> = sqlx::query_scalar(
            "SELECT table_name FROM proxiima_core.spiice_surface
              WHERE spiice_id = 'core' ORDER BY table_name",
        )
        .fetch_all(pg.pool_for_tests())
        .await?;

        let mut contract: Vec<String> = proxiima_core::SPIICE_0
            .schemas
            .iter()
            .filter_map(|schema| schema.sidecar_table)
            .map(str::to_owned)
            .collect();
        contract.sort();
        contract.dedup();

        assert_eq!(
            declared, contract,
            "the migration's spiice #0 rows are the contract's sidecar surfaces"
        );

        let owner_id = Uuid::now_v7();
        let handle = Uuid::now_v7();
        create_user(pg.pool_for_tests(), UserId::new(owner_id)).await?;
        // Raw INSERT on purpose: the row under test, a memory stamped with a table no spiice
        // declares. Head and row.
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             VALUES ($1, 'fact', 'core/agent-note-v1', $2, $3)",
        )
        .bind(handle)
        .bind(owner_id)
        .bind(handle)
        .execute(pg.pool_for_tests())
        .await?;

        let err = sqlx::query(
            "INSERT INTO proxiima_core.memory
                 (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
             VALUES ($1, $1, 'fact', $2, 'core/agent-note-v1',
                     ARRAY['proxiima_core.not_a_declared_surface'], uuid_extract_timestamp($1), '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
        )
        .bind(handle)
        .bind(owner_id)
        .execute(pg.pool_for_tests())
        .await
        .expect_err("an undeclared sidecar stamp must be refused");
        assert!(
            err.to_string().contains("not_a_declared_surface"),
            "the refusal names the offending element: {err}"
        );

        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("spiice_surface subset test failed");
}

/// The migration text IS the generator's output.
///
/// The generator has two consumers (`crates/storage-pg/src/projection.rs`):
/// the migration author, who pastes its output into the baselines, and the
/// boot guardrail, which re-runs it. This is what keeps the first honest —
/// a hand edit to either baseline's projection block, or a change to the
/// generator that the baselines did not follow, fails here rather than at
/// the next boot.
#[test]
fn generator_output_is_the_migration_text() {
    let core = proxiima_storage_pg::projection::projection_artifacts(&proxiima_core::SPIICE_0)
        .expect("core artifacts")
        .expect("spiice #0 declares a projection");
    let baseline = include_str!("../../migrations/0069_baseline.sql");
    for statement in [core.table.forward.as_str(), core.index.forward.as_str()] {
        assert!(
            baseline.contains(statement),
            "0069_baseline.sql does not carry the generator's output verbatim:\n{statement}"
        );
    }
    let definitions = include_str!("../../definitions/triggers.sql");
    assert!(
        definitions.contains(core.language_trigger.forward.as_str()),
        "definitions/triggers.sql does not carry the projection trigger"
    );
    assert!(baseline.contains(core.tag_index.forward.as_str()));
    for artifact in
        proxiima_storage_pg::search_candidates::candidate_artifacts(&proxiima_core::SPIICE_0)
            .expect("core candidates")
            .into_iter()
            .chain(
                proxiima_storage_pg::search_candidates::goal_candidate_artifacts()
                    .expect("Goal candidates"),
            )
    {
        assert!(
            proxiima_storage_pg::definitions::FUNCTIONS.contains(artifact.forward.as_str()),
            "definitions do not carry generated candidate function:\n{}",
            artifact.forward.as_str()
        );
    }
    for artifact in
        proxiima_storage_pg::vector_index::vector_candidate_artifacts().expect("vector candidates")
    {
        assert!(
            proxiima_storage_pg::definitions::VECTOR.contains(artifact.forward.as_str()),
            "definitions/vector.sql does not carry generated vector candidate function:\n{}",
            artifact.forward.as_str()
        );
    }

    // A spiice's baseline is checked from its own crate's tests (the
    // example spiice's `tests/migration_pg.rs`), which is where that file is.
    assert!(
        baseline.contains(proxiima_storage_pg::projection::BTREE_GIN_EXTENSION),
        "the composite GIN needs btree_gin"
    );
}

/// One frozen core registry, for the tests below and nothing else.
fn frozen_core_sidecars() -> proxiima_storage_pg::PgSidecarRegistryFrozen {
    let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
    let mut pg = proxiima_storage_pg::PgSidecarRegistry::new();
    proxiima_storage_pg::register_core_pg_sidecars(&mut pg);
    pg.freeze_against(&registry)
        .expect("the core registration freezes against the core contract")
}

/// The definitions text IS the declaration-integrity generator's output.
///
/// The same pin as `generator_output_is_the_migration_text`, one layer
/// down: `crates/storage-pg/src/integrity.rs` has the same two consumers —
/// the definitions author, who pastes its output into the definitions, and
/// `ensure_declaration_triggers`, which re-runs it against the catalog at
/// boot. A hand edit to the trigger block, or a generator change the
/// migration did not follow, fails here rather than at the next boot.
///
/// The text lives in `definitions/triggers.sql` alongside the other core
/// trigger definitions.
#[test]
fn generated_declaration_triggers_are_the_migration_text() {
    use proxiima_storage_pg::integrity::DECLARATION_TRIGGER_FUNCTION;

    let migration = include_str!("../../definitions/triggers.sql");
    let functions = include_str!("../../definitions/functions.sql");
    assert!(
        functions.contains(DECLARATION_TRIGGER_FUNCTION),
        "definitions/functions.sql does not carry the shared trigger function \
         verbatim:\n{DECLARATION_TRIGGER_FUNCTION}"
    );
    assert!(
        functions.contains("CREATE OR REPLACE FUNCTION"),
        "definitions/functions.sql carries its trigger functions"
    );

    let artifacts = frozen_core_sidecars()
        .declaration_trigger_artifacts("core")
        .expect("core's declaration triggers");
    assert_eq!(
        artifacts.len(),
        8,
        "the retired call sidecar no longer receives a declaration trigger"
    );
    for artifact in &artifacts {
        assert!(
            migration.contains(artifact.forward.as_str()),
            "definitions/triggers.sql does not carry the generator's output verbatim:\n{}",
            artifact.forward.as_str()
        );
    }
}

/// The pin-column SQL in the definitions IS the table's rendering.
///
/// Every text `pin_fields::definition_artifacts` renders from
/// `MemoryPinField` appears in `definitions/*.sql`, whitespace runs
/// collapsed: a pin column added to the table and left out of a list, a
/// trigger or a policy fails here rather than at the next boot.
#[test]
fn pin_column_definitions_are_the_tables_rendering() {
    fn collapsed(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }
    let definitions = collapsed(
        &[
            include_str!("../../definitions/functions.sql"),
            include_str!("../../definitions/triggers.sql"),
            include_str!("../../definitions/policies.sql"),
        ]
        .join("\n"),
    );
    for artifact in proxiima_storage_pg::pin_fields::definition_artifacts() {
        assert!(
            definitions.contains(&collapsed(artifact.as_str())),
            "the definitions do not carry the pin-column table's rendering:\n{}",
            artifact.as_str()
        );
    }
}

/// The presence-lane migration text IS the generator's output.
///
/// The sibling of `generated_declaration_triggers_are_the_migration_text`,
/// one lane later. Split from it rather than folded into it because
/// `definitions/triggers.sql` is applied in live databases: a
/// generator whose existing output grew would make that file's pin
/// unsatisfiable, so the new families get a new generator, a new file and a
/// new pin.
///
/// The count assertions are the ones that make this a pin rather than a
/// smoke test: `mcp_call_logged_v1` is owner-pinned and gets the UPDATE
/// guard but NOT a presence trigger, so a change that started guarding it —
/// or that stopped guarding one of the other five — fails here.
#[test]
fn generated_presence_triggers_are_the_migration_text() {
    use proxiima_storage_pg::integrity::{DELETE_GUARD_FUNCTION, PRESENCE_TRIGGER_FUNCTION};

    let migration = include_str!("../../definitions/triggers.sql");
    let functions = include_str!("../../definitions/functions.sql");
    for function in [PRESENCE_TRIGGER_FUNCTION, DELETE_GUARD_FUNCTION] {
        assert!(
            functions.contains(function),
            "definitions/functions.sql does not carry a shared function \
             verbatim:\n{function}"
        );
    }
    for name in [
        "assert_declared_sidecar_present",
        "assert_row_not_still_declared",
    ] {
        assert!(
            functions.contains(name),
            "definitions/functions.sql declares the shared function"
        );
    }

    let artifacts = frozen_core_sidecars()
        .presence_trigger_artifacts("core")
        .expect("core's presence triggers");
    let presence = artifacts
        .iter()
        .filter(|artifact| {
            artifact
                .forward
                .as_str()
                .contains("AFTER INSERT OR UPDATE OF sidecar_tables")
        })
        .count();
    let orphan = artifacts
        .iter()
        .filter(|artifact| artifact.forward.as_str().contains("AFTER DELETE ON"))
        .count();
    let repoint = artifacts
        .iter()
        .filter(|artifact| artifact.forward.as_str().contains("BEFORE UPDATE OF"))
        .count();
    assert_eq!(
        (presence, orphan),
        (8, 8),
        "spiice #0 registers nine memory sidecars, one of them owner-pinned; only the other \
         eight get a presence trigger and an orphan guard"
    );
    assert_eq!(
        repoint, 8,
        "every surviving registered memory sidecar gets the UPDATE-of-key guard"
    );
    assert_eq!(
        artifacts.len(),
        presence + orphan + repoint,
        "every generated artifact belongs to one of the three families"
    );
    for artifact in &artifacts {
        assert!(
            migration.contains(artifact.forward.as_str()),
            "definitions/triggers.sql does not carry the generator's output verbatim:\n{}",
            artifact.forward.as_str()
        );
    }
    assert!(
        !migration.contains("mcp_call_logged_v1', 't')"),
        "the owner-pinned sidecar must get neither a presence trigger nor an orphan guard: \
         its rows are erased on their own owner's schedule, so its stamp records a past \
         write rather than claiming a present row"
    );
}

/// `SQLx` records each migration as SHA-384 of its file minus the
/// `ignored-chars` of `crates/storage-pg/sqlx.toml` (`\r`), and every deployed
/// ledger holds exactly that. `scripts/check-migrations.py` pins the
/// released file bytes; this pins the computation over every embedded file,
/// so an `ignored-chars` edit or an `SQLx` upgrade that hashes differently —
/// which would change every recorded checksum at once — fails here.
#[test]
fn embedded_core_checksums_are_sha384_of_the_files_without_carriage_returns() {
    use sha2::{Digest, Sha384};

    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let migrator = proxiima_storage_pg::core_migrator();
    let mut checked = 0;
    for entry in std::fs::read_dir(&directory).expect("core migrations directory") {
        let path = entry.expect("migration entry").path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let Some(version) = name
            .strip_suffix(".sql")
            .and_then(|stem| stem.split('_').next())
            .and_then(|version| version.parse::<i64>().ok())
        else {
            continue;
        };
        let bytes: Vec<u8> = std::fs::read(&path)
            .expect("readable migration")
            .into_iter()
            .filter(|byte| *byte != b'\r')
            .collect();
        let embedded = migrator
            .iter()
            .find(|migration| migration.version == version)
            .unwrap_or_else(|| panic!("{name} is not embedded"));
        assert_eq!(
            embedded.checksum.as_ref(),
            &Sha384::digest(&bytes)[..],
            "{name}: SQLx checksum computation changed"
        );
        checked += 1;
    }
    assert_eq!(
        checked,
        migrator.iter().count(),
        "every embedded migration checked"
    );
}

/// The invariant, through a raw connection that has bypassed every line of
/// Rust in this workspace.
///
/// This is the whole point of putting it in the database: the memory row
/// exists and is legal, the sidecar row's FK to it is satisfied, and the
/// only thing wrong is that the memory never declared the table. A port
/// check cannot see this write at all.
#[tokio::test]
async fn a_sidecar_row_no_memory_declares_is_refused_by_the_database() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();

        let owner_id = Uuid::now_v7();
        create_user(pool, UserId::new(owner_id)).await?;

        // Two memories of the same schema. One declares the note sidecar,
        // one declares nothing — so the ONLY difference between the two
        // inserts below is the stamp. The declaring one gets its row in the
        // same transaction, because the other direction of the invariant
        // (`assert_declared_sidecar_present`) refuses a stamp that never
        // gets its row.
        let mut ids = Vec::new();
        for declared in [false, true] {
            let handle = Uuid::now_v7();
            let mut stamped = pool.begin().await?;
            // Raw INSERT on purpose: the two memories differ only in their stamp, and the write
            // path cannot leave a note unstamped.
            sqlx::query(
                "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
                 VALUES ($1, 'fact', 'core/agent-note-v1', $2, $1)",
            )
            .bind(handle)
            .bind(owner_id)
            .execute(&mut *stamped)
            .await?;
            let stamp: Vec<String> = if declared {
                vec!["proxiima_core.agent_note_v1".to_owned()]
            } else {
                Vec::new()
            };
            sqlx::query(
                "INSERT INTO proxiima_core.memory
                     (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
                 VALUES ($1, $1, 'fact', $2, 'core/agent-note-v1', $3, uuid_extract_timestamp($1), '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
            )
            .bind(handle)
            .bind(owner_id)
            .bind(&stamp)
            .execute(&mut *stamped)
            .await?;
            if declared {
                // The same statement the undeclared memory is refused below,
                // against the memory that declared it.
                sqlx::query(
                    "INSERT INTO proxiima_core.agent_note_v1 (t, note_id, title, body, tags)
                     VALUES ($1, $1, 'title', 'body', '{}')",
                )
                .bind(handle)
                .execute(&mut *stamped)
                .await
                .expect("a declared sidecar row is admitted");
            }
            stamped.commit().await?;
            ids.push(handle);
        }

        // Raw INSERT on purpose: the statement under test, a sidecar row for a memory that never
        // declared its table.
        let err = sqlx::query(
            "INSERT INTO proxiima_core.agent_note_v1 (t, note_id, title, body, tags)
             VALUES ($1, $1, 'title', 'body', '{}')",
        )
        .bind(ids[0])
        .execute(pool)
        .await
        .expect_err("an undeclared sidecar row must be refused by the database");
        let message = err.to_string();
        assert!(
            message.contains("proxiima_core.agent_note_v1"),
            "the refusal names the table: {message}"
        );
        assert!(
            message.contains(&ids[0].to_string()),
            "the refusal names the memory row: {message}"
        );

        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("declaration integrity trigger test failed");
}

/// Final Goal replay declarations retain their key, checks, and cascade.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one Goal fixture exercises each declaration refusal and its cascade"
)]
async fn goal_replay_declaration_enforces_identity_and_cascade() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name)
        .await
        .expect("PG is required for migrations tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        let owner = user.into_inner();
        create_user(pool, user).await?;
        let goal_t = TestGoal::new("replay-test")
            .title("replay")
            .create(&pg, OwnerId::from(user))
            .await?
            .t;
        // Raw INSERT on purpose: every declaration below feeds one constraint (CHECK, primary key,
        // foreign key) a request id and payload the replay writer would derive itself.
        let err = sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration (goal_t, owner_id, request_id, declaration, edge_count)
             VALUES ($1, $2, 'replay-array', '[]'::jsonb, 0)",
        )
        .bind(goal_t)
        .bind(owner)
        .execute(pool)
        .await
        .expect_err("object check must refuse arrays");
        assert_eq!(
            err.as_database_error()
                .and_then(sqlx::error::DatabaseError::code),
            Some("23514".into()),
            "{err}"
        );
        assert!(
            err.to_string()
                .contains("goal_replay_declaration_object_chk"),
            "{err}"
        );
        let err = sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration (goal_t, owner_id, request_id, declaration, edge_count)
             VALUES ($1, $2, 'replay-negative', '{}'::jsonb, -1)",
        )
        .bind(goal_t)
        .bind(owner)
        .execute(pool)
        .await
        .expect_err("edge count check must refuse negatives");
        assert_eq!(
            err.as_database_error()
                .and_then(sqlx::error::DatabaseError::code),
            Some("23514".into()),
            "{err}"
        );
        assert!(
            err.to_string().contains("goal_replay_edge_count_chk"),
            "{err}"
        );
        sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration (goal_t, owner_id, request_id, declaration, edge_count)
             VALUES ($1, $2, 'replay-one', '{}'::jsonb, 0)",
        )
        .bind(goal_t)
        .bind(owner)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration (goal_t, owner_id, request_id, declaration, edge_count)
             VALUES ($1, $2, 'replay-two', '{}'::jsonb, 0)",
        )
        .bind(goal_t)
        .bind(owner)
        .execute(pool)
        .await?;
        let err = sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration (goal_t, owner_id, request_id, declaration, edge_count)
             VALUES ($1, $2, 'replay-two', '{}'::jsonb, 0)",
        )
        .bind(goal_t)
        .bind(owner)
        .execute(pool)
        .await
        .expect_err("owner/request is unique among callers' keys");
        assert_eq!(
            err.as_database_error()
                .and_then(sqlx::error::DatabaseError::code),
            Some("23505".into()),
            "{err}"
        );
        assert!(
            err.to_string().contains("goal_replay_declaration_caller_key"),
            "{err}"
        );
        let missing_goal = Uuid::now_v7();
        let err = sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration (goal_t, owner_id, request_id, declaration, edge_count)
             VALUES ($1, $2, 'missing-goal', '{}'::jsonb, 0)",
        )
        .bind(missing_goal)
        .bind(owner)
        .execute(pool)
        .await
        .expect_err("a replay declaration must reference an existing Goal");
        assert_eq!(
            err.as_database_error()
                .and_then(sqlx::error::DatabaseError::code),
            Some("23503".into()),
            "{err}"
        );
        assert!(
            err.to_string()
                .contains("goal_replay_declaration_goal_t_fkey"),
            "{err}"
        );
        sqlx::query("DELETE FROM proxiima_core.goal WHERE t = $1")
            .bind(goal_t)
            .execute(pool)
            .await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.goal_replay_declaration WHERE goal_t = $1",
        )
        .bind(goal_t)
        .fetch_one(pool)
        .await?;
        assert_eq!(
            count, 0,
            "the Goal foreign key cascades declaration removal"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("Goal replay declaration constraint test failed");
}

/// An edit's declaration names its predecessor and series, and the database
/// holds both to the Goal rows: `Proxiima.Goals.requestReplay`.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one fixture exercises each constraint an edit declaration is held to"
)]
async fn an_edit_declaration_is_held_to_its_predecessor_and_series() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name)
        .await
        .expect("PG is required for migrations tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        let owner = user.into_inner();
        create_user(pool, user).await?;
        let predecessor = TestGoal::new("edit-predecessor")
            .create(&pg, OwnerId::from(user))
            .await?;
        let other = TestGoal::new("edit-other-series")
            .create(&pg, OwnerId::from(user))
            .await?;
        let result = TestGoal::new("edit-result")
            .create(&pg, OwnerId::from(user))
            .await?;
        // Raw INSERT on purpose: each declaration breaks one constraint the edit writer's
        // own columns would satisfy.
        let insert = |edit: bool, key: &'static str, prior: Option<(Uuid, Uuid)>, owner: Uuid| {
            sqlx::query(
                "INSERT INTO proxiima_core.goal_replay_declaration
                     (goal_t, owner_id, edit_request, request_id, prior_goal_t, prior_handle,
                      declaration, edge_count)
                 VALUES ($1, $2, $3, $4, $5, $6, '{}'::jsonb, 0)",
            )
            .bind(result.t)
            .bind(owner)
            .bind(edit)
            .bind(key)
            .bind(prior.map(|(t, _)| t))
            .bind(prior.map(|(_, handle)| handle))
            .execute(pool)
        };
        let constraint = |error: sqlx::Error| {
            error
                .as_database_error()
                .and_then(|database| database.constraint().map(str::to_owned))
        };
        let own = Some((predecessor.t, predecessor.handle));
        let refused = insert(true, "no-predecessor", None, owner).await.err();
        assert_eq!(
            refused.and_then(constraint).as_deref(),
            Some("goal_replay_declaration_edit_prior_chk"),
            "an edit names its predecessor"
        );
        let refused = insert(false, "caller-with-predecessor", own, owner)
            .await
            .err();
        assert_eq!(
            refused.and_then(constraint).as_deref(),
            Some("goal_replay_declaration_edit_prior_chk"),
            "a caller's key names none"
        );
        let refused = insert(
            true,
            "wrong-series",
            Some((predecessor.t, other.handle)),
            owner,
        )
        .await
        .err();
        assert_eq!(
            refused.and_then(constraint).as_deref(),
            Some("goal_replay_declaration_prior_fkey"),
            "the predecessor is of the series the key is scoped to"
        );
        let refused = insert(true, "wrong-owner", own, Uuid::now_v7()).await.err();
        assert!(refused.is_some(), "the predecessor is the owner's");
        insert(true, "once-per-series", own, owner).await?;
        let refused = insert(true, "once-per-series", own, owner).await.err();
        assert_eq!(
            refused.and_then(constraint).as_deref(),
            Some("goal_replay_declaration_edit_key"),
            "one edit per key and series"
        );
        // The same key in another series is another edit.
        let other_edit = sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration
                 (goal_t, owner_id, edit_request, request_id, prior_goal_t, prior_handle,
                  declaration, edge_count)
             VALUES ($1, $2, true, 'once-per-series', $3, $4, '{}'::jsonb, 0)",
        )
        .bind(other.t)
        .bind(owner)
        .bind(other.t)
        .bind(other.handle)
        .execute(pool)
        .await;
        assert!(other_edit.is_ok(), "{other_edit:?}");
        let refused = sqlx::query("DELETE FROM proxiima_core.goal WHERE t = $1")
            .bind(predecessor.t)
            .execute(pool)
            .await
            .err();
        assert_eq!(
            refused.and_then(constraint).as_deref(),
            Some("goal_replay_declaration_prior_fkey"),
            "a predecessor an edit names is not deleted from under it"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("Goal edit declaration constraint test failed");
}

/// Deleting a Goal checks the edit declarations that name it as their
/// predecessor with the query below, which names no `edit_request`: it must
/// plan an index scan, however many declarations are not edits.
#[tokio::test]
async fn the_edit_predecessor_foreign_key_check_reads_an_index() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name)
        .await
        .expect("PG is required for migrations tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        let owner = user.into_inner();
        create_user(pool, user).await?;
        let series = TestGoal::new("fk-plan-series")
            .create(&pg, OwnerId::from(user))
            .await?;
        let predecessor = TestGoal::new("fk-plan-predecessor")
            .create(&pg, OwnerId::from(user))
            .await?;
        // Raw INSERT on purpose: bulk volume for a query-plan test. Callers' keys are
        // most declarations; one edit names the predecessor.
        sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration
                 (goal_t, owner_id, edit_request, request_id, declaration, edge_count)
             SELECT $1, $2, false, 'caller-' || n, '{}'::jsonb, 0
               FROM generate_series(1, 20000) AS n",
        )
        .bind(series.t)
        .bind(owner)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration
                 (goal_t, owner_id, edit_request, request_id, prior_goal_t, prior_handle,
                  declaration, edge_count)
             VALUES ($1, $2, true, 'edit', $3, $4, '{}'::jsonb, 0)",
        )
        .bind(series.t)
        .bind(owner)
        .bind(predecessor.t)
        .bind(predecessor.handle)
        .execute(pool)
        .await?;
        sqlx::raw_sql("ANALYZE proxiima_core.goal_replay_declaration")
            .execute(pool)
            .await?;
        let mut tx = pool.begin().await?;
        // The text of the referential check, as PostgreSQL runs it with a generic plan.
        sqlx::raw_sql(
            "SET LOCAL plan_cache_mode = force_generic_plan;
             PREPARE fk_check (uuid, uuid, uuid) AS
                 SELECT 1 FROM ONLY proxiima_core.goal_replay_declaration x
                  WHERE $1 OPERATOR(pg_catalog.=) prior_goal_t
                    AND $2 OPERATOR(pg_catalog.=) prior_handle
                    AND $3 OPERATOR(pg_catalog.=) owner_id
                    FOR KEY SHARE OF x",
        )
        .execute(&mut *tx)
        .await?;
        // EXPLAIN takes no bind parameters: the values travel as settings.
        sqlx::query(
            "SELECT set_config('fk.t', $1, true), set_config('fk.handle', $2, true),
                    set_config('fk.owner', $3, true)",
        )
        .bind(predecessor.t.to_string())
        .bind(predecessor.handle.to_string())
        .bind(owner.to_string())
        .execute(&mut *tx)
        .await?;
        let plan: serde_json::Value = sqlx::query_scalar(
            "EXPLAIN (FORMAT JSON, COSTS OFF) EXECUTE fk_check(
                 current_setting('fk.t')::uuid, current_setting('fk.handle')::uuid,
                 current_setting('fk.owner')::uuid)",
        )
        .fetch_one(&mut *tx)
        .await?;
        let rendered = plan.to_string();
        assert!(
            rendered.contains("\"Index Name\":\"goal_replay_declaration_prior_idx\""),
            "the check must read the predecessor index; plan:\n{rendered}"
        );
        assert!(
            !rendered.contains("\"Node Type\":\"Seq Scan\""),
            "the check must not scan the declarations; plan:\n{rendered}"
        );
        tx.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("Goal edit predecessor foreign key plan test failed");
}

async fn insert_goal_change_check_row(
    pool: &sqlx::PgPool,
    kind: &str,
    has_parent: bool,
    pending: Option<&str>,
    reason: Option<&str>,
    revision: i32,
) -> Result<Option<String>, sqlx::Error> {
    // Only the checks are under test, not the declaration triggers.
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    // Raw INSERT on purpose: each row exercises one CHECK of goal_change_v1 with
    // the declaration triggers off.
    let inserted = sqlx::query(
        "INSERT INTO proxiima_core.goal_change_v1
             (t, series, goal_t, revision, state, change_kind, parent_t, pending, reason)
         VALUES (gen_random_uuid(), gen_random_uuid(), gen_random_uuid(), $1, 'Paused',
                 $2::proxiima_core.goal_change_kind,
                 CASE WHEN $3 THEN gen_random_uuid() END,
                 $4::proxiima_core.goal_pending_work,
                 $5)",
    )
    .bind(revision)
    .bind(kind)
    .bind(has_parent)
    .bind(pending)
    .bind(reason)
    .execute(&mut *tx)
    .await;
    let refused = inserted
        .err()
        .and_then(|error| error.as_database_error()?.constraint().map(str::to_owned));
    if refused.is_none() {
        tx.commit().await?;
    }
    Ok(refused)
}

/// The checks of `goal_change_v1` refuse the rows they name, and the `reason`
/// check agrees with Rust's `char::is_whitespace` (`str::trim`) on every
/// Unicode whitespace scalar.
#[tokio::test]
async fn goal_change_checks_refuse_the_rows_they_name() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let too_long = "é".repeat(proxiima_core::MAX_GOAL_PAUSE_REASON_CHARS + 1);
        // kind, has parent, pending, reason, revision, the `goal_change_v1_<>_chk` that refuses it
        let rows = [
            ("pause", false, Some("keep"), Some("blocked"), 1, None),
            ("set", false, Some("keep"), None, 1, Some("pending")),
            ("resume", false, Some("discard"), None, 1, Some("pending")),
            ("pause", false, None, Some("blocked"), 1, Some("pending")),
            ("pause", false, Some("keep"), None, 1, Some("reason")),
            ("pause", false, Some("keep"), Some(""), 1, Some("reason")),
            ("pause", false, Some("keep"), Some("   "), 1, Some("reason")),
            (
                "pause",
                false,
                Some("keep"),
                Some(" blocked "),
                1,
                Some("reason"),
            ),
            (
                "pause",
                false,
                Some("keep"),
                Some(too_long.as_str()),
                1,
                Some("reason"),
            ),
            ("set", false, None, Some("blocked"), 1, Some("reason")),
            ("resume", false, None, Some("blocked"), 1, Some("reason")),
            ("set", true, None, None, 1, Some("parent")),
            ("decompose_child", false, None, None, 1, Some("parent")),
            ("set", false, None, None, 0, Some("revision")),
        ];
        for (kind, has_parent, pending, reason, revision, refused_by) in rows {
            let refused =
                insert_goal_change_check_row(pool, kind, has_parent, pending, reason, revision)
                    .await?;
            let wanted = refused_by.map(|check| format!("goal_change_v1_{check}_chk"));
            assert_eq!(refused, wanted, "{kind} {pending:?} {reason:?} {revision}");
        }

        // Every Unicode whitespace scalar Rust's `str::trim` strips must also be
        // refused by `goal_change_v1_reason_chk` (alone or as padding).
        for ws in ('\0'..=char::MAX).filter(|ch| ch.is_whitespace()) {
            for candidate in [
                ws.to_string(),
                format!("{ws}blocked"),
                format!("blocked{ws}"),
            ] {
                let refused = insert_goal_change_check_row(
                    pool,
                    "pause",
                    false,
                    Some("keep"),
                    Some(&candidate),
                    1,
                )
                .await?;
                assert_eq!(
                    refused.as_deref(),
                    Some("goal_change_v1_reason_chk"),
                    "whitespace U+{:04X} ({candidate:?}) must be refused",
                    ws as u32
                );
            }
        }

        let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.goal_change_v1")
            .fetch_one(pool)
            .await?;
        assert_eq!(kept, 1);
        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("goal_change_v1 check test failed");
}

async fn seed_pre_0094_pause_row(
    runtime_url: &str,
    owner: OwnerId,
) -> Result<Uuid, Box<dyn std::error::Error>> {
    let pool = sqlx::PgPool::connect(runtime_url).await?;
    let (change_t, series_id, goal_t) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    let scope = proxiima_core::test_fixtures::owner_scope_for_tests(&[owner]);
    let mut tx = proxiima_storage_pg::begin_owner_transaction(&pool, &scope).await?;
    let owner_uuid = owner.into_inner();
    // Raw INSERT on purpose: the pre-0094 schema has no `reason` column on
    // `goal_change_v1`, so the current write path cannot author a 0093-shape row.
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         VALUES ($1, 'fact', 'core/goal-change-v1', $2, $1)",
    )
    .bind(change_t)
    .bind(owner_uuid)
    .execute(&mut *tx)
    .await?;
    // Raw INSERT on purpose: pairs with the pre-0094 `goal_change_v1` row below.
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
         VALUES ($1, $1, 'fact', $2, 'core/goal-change-v1',
                 ARRAY['proxiima_core.goal_change_v1'], uuid_extract_timestamp($1),
                 '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
    )
    .bind(change_t)
    .bind(owner_uuid)
    .execute(&mut *tx)
    .await?;
    // Raw INSERT on purpose: pre-0094 pause row without the `reason` column,
    // written under owner RLS with declaration triggers active.
    sqlx::query(
        "INSERT INTO proxiima_core.goal_change_v1
             (t, series, goal_t, revision, state, change_kind, pending)
         VALUES ($1, $2, $3, 2, 'Paused', 'pause', 'keep')",
    )
    .bind(change_t)
    .bind(series_id)
    .bind(goal_t)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    pool.close().await;
    Ok(change_t)
}

async fn hydrate_goal_change_fact(
    runtime_url: &str,
    platform_scope: proxiima_storage_pg::PgPlatformScope,
    owner: OwnerId,
    change_t: Uuid,
) -> Result<proxiima_core::GoalChangeV1, Box<dyn std::error::Error>> {
    use proxiima_core::read_models::MemorySchemaSpec;
    use proxiima_core::storage_ports::MemoryInspectPort;
    use proxiima_core::test_fixtures::owner_scope_for_tests;
    use proxiima_core::verbs::query::EntityKind;
    use proxiima_core::{FactPayload, GoalChangeV1, MemoryId, SchemaId, SchemaVersion};

    let runtime = PgStorage::connect_with_config(
        runtime_url,
        proxiima_storage_pg::PgPoolConfig::default(),
        proxiima_storage_pg::PgTuning::default(),
        platform_scope,
        1,
    )
    .await?
    .with_sidecars(proxiima_storage_pg::core_pg_sidecars())
    .await?;
    let scope = owner_scope_for_tests(&[owner]);
    let specs = [MemorySchemaSpec::new(
        EntityKind::Fact,
        SchemaId::new(GoalChangeV1::SCHEMA_ID.into()),
        SchemaVersion::new(GoalChangeV1::SCHEMA_VERSION),
        GoalChangeV1::sidecar_table().map(str::to_owned),
    )];
    let rows = runtime
        .load_memories_by_ids(Some(&scope), &[owner], &[MemoryId::new(change_t)], &specs)
        .await?;
    rows.first()
        .and_then(|row| row.payload.as_ref())
        .and_then(|payload| payload.downcast_ref::<GoalChangeV1>())
        .cloned()
        .ok_or_else(|| "pre-migration pause Fact must hydrate via GoalChangeV1::load_batch".into())
}

/// A pause row written before migration `0094_goal_pause_reason.sql` survives
/// applying `0094` under `FORCE ROW LEVEL SECURITY` and reads back through
/// `GoalChangeV1::load_batch` as the typed unknown (`reason: None`), while new
/// pauses without a reason are refused by `goal_change_v1_reason_chk`.
#[tokio::test]
async fn goal_pause_reason_migration_adopts_pre_migration_pause_under_forced_rls() {
    use proxiima_core::{GoalChange, PauseReason, PendingWork, UNRECORDED_PAUSE_REASON};

    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name).await.expect("PG required");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let admin = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        let (runtime_url, platform_url) = proxiima_pg_testkit::split_role_urls(&db_name).await?;
        let migration = proxiima_storage_pg::PgMigrationStorage::connect_with_config(
            &platform_url,
            proxiima_storage_pg::PgPoolConfig::default(),
            proxiima_storage_pg::PgTuning::default(),
        )
        .await?;
        migration.run_migrations().await?;

        let (rls_on, rls_forced): (bool, bool) = sqlx::query_as(
            "SELECT relrowsecurity, relforcerowsecurity FROM pg_class
              WHERE oid = 'proxiima_core.goal_change_v1'::regclass",
        )
        .fetch_one(admin.pool_for_tests())
        .await?;
        assert!(rls_on && rls_forced, "goal_change_v1 must have forced RLS");

        // Roll back only migration 0094 so the store holds the 0093 shape.
        let mig_pool = migration.clone_pool_for_backend();
        sqlx::query(
            "ALTER TABLE proxiima_core.goal_change_v1
                 DROP CONSTRAINT goal_change_v1_reason_chk, DROP COLUMN reason",
        )
        .execute(&mig_pool)
        .await?;
        sqlx::query("DELETE FROM public._sqlx_migrations WHERE version = 94")
            .execute(&mig_pool)
            .await?;

        let user = UserId::new(Uuid::now_v7());
        create_user(admin.pool_for_tests(), user).await?;
        let change_t = seed_pre_0094_pause_row(&runtime_url, OwnerId::from(user)).await?;

        // Apply migration 0094 as the non-superuser migration role under forced RLS.
        migration.run_migrations().await?;

        // Read back through MemoryReadPort -> GoalChangeV1::load_batch under forced RLS.
        let fact = hydrate_goal_change_fact(
            &runtime_url,
            admin.platform_scope_for_host(),
            OwnerId::from(user),
            change_t,
        )
        .await?;
        assert_eq!(
            fact.change,
            GoalChange::Pause {
                pending: PendingWork::Keep,
                reason: None
            }
        );
        assert_ne!(
            fact.change,
            GoalChange::Pause {
                pending: PendingWork::Keep,
                reason: Some(PauseReason::new(UNRECORDED_PAUSE_REASON)?),
            }
        );
        assert_eq!(fact.change.reason(), None);
        assert_eq!(
            fact.change.pause_reason_display(),
            Some(UNRECORDED_PAUSE_REASON)
        );

        let refused = insert_goal_change_check_row(
            admin.pool_for_tests(),
            "pause",
            false,
            Some("keep"),
            None,
            2,
        )
        .await?;
        assert_eq!(refused.as_deref(), Some("goal_change_v1_reason_chk"));
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("goal pause reason forced-RLS adoption test failed");
}

/// Migration 0112 marks the texts longer than a passage, and those of schemas
/// it does not know, to be embedded again. A shorter one keeps its vector, for
/// it is that of its only passage. It runs as the migration role, which forced
/// row security must not leave without rows.
#[tokio::test]
async fn only_a_text_longer_than_a_passage_is_embedded_again_after_the_upgrade() {
    use proxiima_core::embedding::PASSAGE_CHARS;

    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name).await.expect("PG required");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let admin = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        let pool = admin.pool_for_tests();
        let (_, platform_url) = proxiima_pg_testkit::split_role_urls(&db_name).await?;
        let migration = proxiima_storage_pg::PgMigrationStorage::connect_with_config(
            &platform_url,
            proxiima_storage_pg::PgPoolConfig::default(),
            proxiima_storage_pg::PgTuning::default(),
        )
        .await?;
        migration.run_migrations().await?;
        let roles = migration.clone_pool_for_backend();
        sqlx::query("ALTER TABLE proxiima_core.embedding_heads DROP COLUMN passages_version")
            .execute(&roles)
            .await?;
        sqlx::query("DELETE FROM public._sqlx_migrations WHERE version = 112")
            .execute(&roles)
            .await?;

        let user = UserId::new(Uuid::now_v7());
        create_user(pool, user).await?;
        let texts = [
            ("fits", Some("x".repeat(PASSAGE_CHARS - "note ".len()))),
            ("too long", Some("x".repeat(PASSAGE_CHARS))),
            ("unknown", None),
        ];
        // Only the text and its head matter here, so no trigger asks for more.
        let mut seed = pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *seed)
            .await?;
        for (model, body) in &texts {
            let version = Uuid::now_v7();
            if let Some(body) = body {
                sqlx::query(
                    "INSERT INTO proxiima_core.agent_note_v1 (t, note_id, title, body)
                     VALUES ($1, $1, 'note', $2)",
                )
                .bind(version)
                .bind(body)
                .execute(&mut *seed)
                .await?;
            }
            sqlx::query(
                "INSERT INTO proxiima_core.embedding_heads
                     (entity_id, model_id, dim, embedding_version, owner_id)
                 VALUES ($1, $2, 1024, 1, $3)",
            )
            .bind(version)
            .bind(model)
            .bind(user.into_inner())
            .execute(&mut *seed)
            .await?;
        }
        seed.commit().await?;

        migration.run_migrations().await?;
        let current: Vec<String> = sqlx::query_scalar(
            "SELECT model_id FROM proxiima_core.embedding_heads
              WHERE passages_version = embedding_version",
        )
        .fetch_all(pool)
        .await?;
        assert_eq!(current, ["fits"]);
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("passage cut migration test failed");
}

/// The boot guardrail is bidirectional, like its projection sibling.
#[tokio::test]
async fn a_dropped_declaration_trigger_fails_the_boot_guardrail() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let sidecars = frozen_core_sidecars();

        proxiima_storage_pg::integrity::ensure_declaration_triggers(pool, &sidecars)
            .await
            .expect("a freshly migrated database satisfies the guardrail");

        sqlx::query("DROP TRIGGER agent_note_v1_declared_by_memory ON proxiima_core.agent_note_v1")
            .execute(pool)
            .await?;
        let err = proxiima_storage_pg::integrity::ensure_declaration_triggers(pool, &sidecars)
            .await
            .expect_err("a registered sidecar with no trigger is unguarded");
        let message = err.to_string();
        assert!(
            message.contains("proxiima_core.agent_note_v1"),
            "the refusal names the table that lost its guard: {message}"
        );

        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("declaration trigger boot guardrail test failed");
}

/// The same guardrail, over the two trigger families in `definitions/triggers.sql`.
///
/// A dropped presence trigger is a table whose `stamp ⊆ rows` direction is
/// unenforced; a presence trigger with the right NAME and the wrong
/// ARGUMENTS is worse, because it looks installed and guards a different
/// table. The guardrail has to refuse both, so both are made here.
#[tokio::test]
async fn a_damaged_presence_trigger_fails_the_boot_guardrail() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let sidecars = frozen_core_sidecars();

        proxiima_storage_pg::integrity::ensure_declaration_triggers(pool, &sidecars)
            .await
            .expect("a freshly migrated database satisfies the guardrail");

        // 1. Gone — either end of the direction.
        for (why, drop) in [
            (
                "no presence trigger",
                "DROP TRIGGER memory_declares_proxiima_core_agent_note_v1
                     ON proxiima_core.memory",
            ),
            (
                "no orphan guard",
                "DROP TRIGGER agent_note_v1_declared_by_memory_on_delete
                     ON proxiima_core.agent_note_v1",
            ),
        ] {
            sqlx::query(drop).execute(pool).await?;
            let err = proxiima_storage_pg::integrity::ensure_declaration_triggers(pool, &sidecars)
                .await
                .expect_err(why)
                .to_string();
            assert!(
                err.contains("proxiima_core.agent_note_v1"),
                "the refusal names the table that lost its guard ({why}): {err}"
            );
            // Put it back, so the next case is the only damage in the
            // database and the assertion above cannot pass for the wrong
            // reason.
            let sidecars_for_repair = sidecars.presence_trigger_artifacts("core")?;
            for artifact in &sidecars_for_repair {
                sqlx::raw_sql(artifact.forward.clone())
                    .execute(pool)
                    .await?;
            }
            proxiima_storage_pg::integrity::ensure_declaration_triggers(pool, &sidecars)
                .await
                .expect("re-applying the generator's output repairs it");
        }

        // 2. Present, correctly named, and wrong in a way the argument list
        //    does not show. Each of these passes a check that looks only for
        //    the trigger's name and its `EXECUTE FUNCTION …(args)`:
        //
        //    - a `WHEN` that never matches disarms the guard completely,
        //      which is the exact hole this direction exists to close;
        //    - no `WHEN` at all fires it on every memory insert (safe only
        //      because the function body re-tests membership, and a guard
        //      whose safety depends on that is not the generated one);
        //    - not `DEFERRABLE` refuses every legitimate write;
        //    - the wrong surface guards a table nobody asked about.
        for (why, when, deferral, args) in [
            (
                "a WHEN that never matches",
                "WHEN (false)",
                "DEFERRABLE INITIALLY DEFERRED",
                "'proxiima_core.agent_note_v1', 't'",
            ),
            (
                "no WHEN at all",
                "",
                "DEFERRABLE INITIALLY DEFERRED",
                "'proxiima_core.agent_note_v1', 't'",
            ),
            (
                "an immediate trigger",
                "WHEN ('proxiima_core.agent_note_v1' = ANY (NEW.sidecar_tables))",
                "",
                "'proxiima_core.agent_note_v1', 't'",
            ),
            (
                "the wrong guarded surface",
                "WHEN ('proxiima_core.agent_note_v1' = ANY (NEW.sidecar_tables))",
                "DEFERRABLE INITIALLY DEFERRED",
                "'proxiima_core.utterance_v1', 't'",
            ),
        ] {
            let mut ddl = SqlText::new(
                "DROP TRIGGER IF EXISTS memory_declares_proxiima_core_agent_note_v1
                     ON proxiima_core.memory;
                 CREATE CONSTRAINT TRIGGER memory_declares_proxiima_core_agent_note_v1
                     AFTER INSERT OR UPDATE OF sidecar_tables ON proxiima_core.memory ",
            );
            ddl.push(deferral).push(" FOR EACH ROW ").push(when);
            ddl.push(" EXECUTE FUNCTION proxiima_core.assert_declared_sidecar_present(");
            ddl.push(args).push(")");
            sqlx::raw_sql(ddl).execute(pool).await?;
            let err = proxiima_storage_pg::integrity::ensure_declaration_triggers(pool, &sidecars)
                .await
                .expect_err(why)
                .to_string();
            assert!(
                err.contains("proxiima_core.agent_note_v1"),
                "the refusal names the table whose guard is wrong ({why}): {err}"
            );
        }

        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("presence trigger boot guardrail test failed");
}

/// The `row ⊆ stamp` direction is enforced by the current definitions bundle:
/// a legal row could
/// be repointed onto a memory that declares nothing, which is the same
/// undeclared row the INSERT guard exists to refuse.
///
/// Every sidecar core ships is append-only, so a core table would prove
/// nothing here — its own append-only trigger refuses the UPDATE first, and
/// a guard that was never installed would pass. The table is made by hand
/// and given the generated trigger, so the refusal under test is the only
/// one that can fire.
#[tokio::test]
async fn a_key_repoint_onto_an_undeclared_memory_is_refused() {
    const TABLE: &str = "public.repointable_sidecar_v1";
    const KEY: &str = "t";

    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();

        sqlx::query(
            "CREATE TABLE public.repointable_sidecar_v1 (
                 t uuid PRIMARY KEY REFERENCES proxiima_core.memory (t),
                 body text NOT NULL
             )",
        )
        .execute(pool)
        .await?;
        // Raw INSERT on purpose: the test installs this table's triggers from the generator output
        // under test; `install_sidecar` would install its own.
        sqlx::query(
            "INSERT INTO proxiima_core.spiice_surface (table_name, spiice_id)
             VALUES ($1, 'repoint-test')",
        )
        .bind(TABLE)
        .execute(pool)
        .await?;
        for artifact in [
            proxiima_storage_pg::integrity::declaration_trigger(TABLE, KEY)
                .expect("the generator emits the INSERT guard"),
            proxiima_storage_pg::integrity::key_repoint_trigger(TABLE, KEY)
                .expect("the generator emits the UPDATE guard"),
        ] {
            sqlx::query(artifact.forward)
                .execute(pool)
                .await?;
        }

        let owner_id = Uuid::now_v7();
        create_user(pool, UserId::new(owner_id)).await?;

        // One memory that declares the table, one that declares nothing —
        // the repoint target.
        let declared = Uuid::now_v7();
        let bare = Uuid::now_v7();
        // Raw INSERT on purpose: the pair differs only in its stamp, and the stamp
        // names a table of this test, which the write path never writes.
        for (t, stamp) in [(declared, vec![TABLE.to_owned()]), (bare, Vec::new())] {
            sqlx::query(
                "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
                 VALUES ($1, 'fact', 'core/agent-note-v1', $2, $1)",
            )
            .bind(t)
            .bind(owner_id)
            .execute(pool)
            .await?;
            sqlx::query(
                "INSERT INTO proxiima_core.memory
                     (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
                 VALUES ($1, $1, 'fact', $2, 'core/agent-note-v1', $3, uuid_extract_timestamp($1), '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
            )
            .bind(t)
            .bind(owner_id)
            .bind(&stamp)
            .execute(pool)
            .await?;
        }
        // Raw INSERT: a row of a table this test creates; no write path exists for it
        sqlx::query("INSERT INTO public.repointable_sidecar_v1 (t, body) VALUES ($1, 'body')")
            .bind(declared)
            .execute(pool)
            .await?;

        let err = sqlx::query("UPDATE public.repointable_sidecar_v1 SET t = $2 WHERE t = $1")
            .bind(declared)
            .bind(bare)
            .execute(pool)
            .await
            .expect_err("a repoint onto a memory that declares nothing must be refused");
        let message = err.to_string();
        assert!(
            message.contains(TABLE),
            "the refusal names the table: {message}"
        );
        assert!(
            message.contains(&bare.to_string()),
            "…and the memory it would have been repointed onto: {message}"
        );

        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("key repoint guard test failed");
}

/// The boot guardrail must not care what session settings the pool arrives
/// with.
///
/// Two of them change what `pg_get_triggerdef` renders. `search_path` omits
/// the schema of anything the path already resolves, so a connection with
/// `proxiima_core` on its path renders `EXECUTE FUNCTION
/// assert_row_not_still_declared(...)`; `quote_all_identifiers` double-quotes
/// every identifier in the definition, down to `("new"."sidecar_tables")`
/// inside a `WHEN`. Right trigger, different string — and compared naively, a
/// correctly migrated database refuses to boot. Both are settable
/// per-database, which is how this test sets them. The guardrail pins both
/// for its own read; this is what says so.
#[tokio::test]
async fn the_boot_guardrail_ignores_the_callers_session_settings() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let sidecars = frozen_core_sidecars();

        // The path that would break a naive comparison, made the default for
        // every connection this database hands out — so the guardrail cannot
        // dodge it by picking a fresh one from the pool.
        for setting in [
            "search_path TO proxiima_core, public",
            "quote_all_identifiers TO on",
        ] {
            let mut alter = SqlText::new("ALTER DATABASE ");
            alter
                .push_ident(&PgIdent::name(&db_name)?)
                .push(" SET ")
                .push(setting);
            sqlx::query(alter).execute(pool).await?;
        }

        let (runtime_url, _) = proxiima_pg_testkit::split_role_urls(&db_name).await?;
        let scoped = PgStorage::connect_with_config(
            &runtime_url,
            proxiima_storage_pg::PgPoolConfig::default(),
            proxiima_storage_pg::PgTuning::default(),
            pg.platform_scope_for_host(),
            1,
        )
        .await?;
        let settings = || async {
            let path: String = sqlx::query_scalar("SHOW search_path")
                .fetch_one(scoped.pool_for_tests())
                .await?;
            let quoting: String = sqlx::query_scalar("SHOW quote_all_identifiers")
                .fetch_one(scoped.pool_for_tests())
                .await?;
            Ok::<_, sqlx::Error>((path, quoting))
        };
        let before = settings().await?;
        assert_eq!(
            (before.0.as_str(), before.1.as_str()),
            ("proxiima_core, public", "on"),
            "the fixture must actually change the settings it claims to"
        );

        proxiima_storage_pg::integrity::ensure_declaration_triggers(
            scoped.pool_for_tests(),
            &sidecars,
        )
        .await
        .map_err(|err| format!("a correctly migrated database must boot on any path: {err}"))?;

        // And the pins are not left behind on the pooled connection.
        let after = settings().await?;
        assert_eq!(
            after, before,
            "the guardrail leaves the caller's settings as it found them"
        );

        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("session-setting-independent boot guardrail test failed");
}

/// The boot guardrail compares whole rendered trigger definitions, so it has
/// to agree with `pg_get_triggerdef` on every family AND on a key column that
/// is not `t`.
///
/// Nothing else can catch this. Every memory sidecar the tree ships happens to
/// key on `t`, so a rendering the guardrail gets wrong for any other column —
/// and the key appears in the `BEFORE UPDATE OF <key>` clause and in two
/// argument lists — would pass every other test here and then refuse to boot
/// the first out-of-tree spiice that used `KeyShape::MemoryT { column }`. The
/// table is made by hand, registered, given the generator's own four
/// artifacts, and put in front of the real guardrail.
#[tokio::test]
async fn the_boot_guardrail_accepts_a_sidecar_keyed_on_something_other_than_t() {
    const TABLE: &str = "public.oddly_keyed_sidecar_v1";
    const KEY: &str = "note_memory_id";

    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();

        sqlx::query(
            "CREATE TABLE public.oddly_keyed_sidecar_v1 (
                 note_memory_id uuid PRIMARY KEY REFERENCES proxiima_core.memory (t),
                 body text NOT NULL
             )",
        )
        .execute(pool)
        .await?;
        // Raw INSERT on purpose: the test installs this table's triggers from the generator output
        // under test; `install_sidecar` would install its own.
        sqlx::query(
            "INSERT INTO proxiima_core.spiice_surface (table_name, spiice_id)
             VALUES ($1, 'odd-key-test')",
        )
        .bind(TABLE)
        .execute(pool)
        .await?;

        let sidecars =
            frozen_core_sidecars().with_memory_sidecar_for_tests("core/odd-key-v1", TABLE, KEY);

        // Without its triggers the guardrail must refuse: otherwise the
        // acceptance below would prove only that the table was ignored.
        let err = proxiima_storage_pg::integrity::ensure_declaration_triggers(pool, &sidecars)
            .await
            .expect_err("a registered sidecar with no triggers is unguarded");
        assert!(
            err.to_string().contains(TABLE),
            "the refusal names the unguarded table: {err}"
        );

        for artifact in [
            proxiima_storage_pg::integrity::declaration_trigger(TABLE, KEY)?,
            proxiima_storage_pg::integrity::key_repoint_trigger(TABLE, KEY)?,
            proxiima_storage_pg::integrity::presence_trigger(TABLE, KEY)?,
            proxiima_storage_pg::integrity::delete_guard_trigger(TABLE, KEY)?,
        ] {
            sqlx::raw_sql(artifact.forward).execute(pool).await?;
        }

        proxiima_storage_pg::integrity::ensure_declaration_triggers(pool, &sidecars)
            .await
            .map_err(|err| {
                format!(
                    "the guardrail must accept what its own generators emit, on any declared \
                     key column: {err}"
                )
            })?;

        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("non-`t` key boot guardrail test failed");
}

/// The guard reads the column the REGISTRATION declares, proven against a
/// live table keyed on something other than `t`.
///
/// The unit test on the emitted text cannot show this: `to_jsonb(NEW) ->>
/// TG_ARGV[0]` is what makes one shared function serve every table, and a
/// hardcoded `NEW.t` would pass every other test in this file, because
/// every sidecar core ships happens to key on `t`. Here the column is
/// `note_memory_id`, so a guard that spelled `t` would read NULL and refuse
/// the admitted row as well as the undeclared one.
#[tokio::test]
async fn the_trigger_reads_the_declared_key_column_of_a_renamed_sidecar() {
    const TABLE: &str = "public.renamed_sidecar_v1";
    const KEY: &str = "note_memory_id";

    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();

        sqlx::query(
            "CREATE TABLE public.renamed_sidecar_v1 (
                 note_memory_id uuid PRIMARY KEY REFERENCES proxiima_core.memory (t),
                 body text NOT NULL
             )",
        )
        .execute(pool)
        .await?;
        // Raw INSERT on purpose: the test installs this table's trigger from the generator output
        // under test; `install_sidecar` would install its own.
        sqlx::query(
            "INSERT INTO proxiima_core.spiice_surface (table_name, spiice_id)
             VALUES ($1, 'renamed-test')",
        )
        .bind(TABLE)
        .execute(pool)
        .await?;
        let artifact = proxiima_storage_pg::integrity::declaration_trigger(TABLE, KEY)
            .expect("the generator emits a trigger for a renamed key");
        sqlx::query(artifact.forward)
            .execute(pool)
            .await?;

        let owner_id = Uuid::now_v7();
        create_user(pool, UserId::new(owner_id)).await?;
        let mut ids = Vec::new();
        // Raw INSERT on purpose: the pair differs only in its stamp, and the stamp
        // names a table of this test, which the write path never writes.
        for declared in [false, true] {
            let handle = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
                 VALUES ($1, 'fact', 'core/agent-note-v1', $2, $1)",
            )
            .bind(handle)
            .bind(owner_id)
            .execute(pool)
            .await?;
            let stamp: Vec<String> = if declared {
                vec![TABLE.to_owned()]
            } else {
                Vec::new()
            };
            sqlx::query(
                "INSERT INTO proxiima_core.memory
                     (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
                 VALUES ($1, $1, 'fact', $2, 'core/agent-note-v1', $3, uuid_extract_timestamp($1), '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
            )
            .bind(handle)
            .bind(owner_id)
            .bind(&stamp)
            .execute(pool)
            .await?;
            ids.push(handle);
        }

        // Raw INSERT: a row of a table this test creates; no write path exists for it
        let err = sqlx::query(
            "INSERT INTO public.renamed_sidecar_v1 (note_memory_id, body) VALUES ($1, 'body')",
        )
        .bind(ids[0])
        .execute(pool)
        .await
        .expect_err("an undeclared row is refused on the declared key column");
        assert!(
            err.to_string().contains(TABLE) && err.to_string().contains(&ids[0].to_string()),
            "the refusal names the table and the memory it read off {KEY}: {err}"
        );

        // Raw INSERT: a row of a table this test creates; no write path exists for it
        sqlx::query(
            "INSERT INTO public.renamed_sidecar_v1 (note_memory_id, body) VALUES ($1, 'body')",
        )
        .bind(ids[1])
        .execute(pool)
        .await
        .expect("a declared row is admitted, so the guard read the right column");

        Ok(())
    }
    .await;

    let _ = drop_db(&db_name).await;
    result.expect("renamed-key declaration trigger test failed");
}

/// A membership names a group: the database refuses a user id or an
/// unregistered id in the group position.
#[tokio::test]
async fn the_database_refuses_a_membership_under_a_users_id()
-> Result<(), Box<dyn std::error::Error>> {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name).await?;
    let result = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        apply_current_migrations(&pg).await?;
        let pool = pg.pool_for_tests();
        let (user, member) = (Uuid::now_v7(), Uuid::now_v7());
        create_user(pool, UserId::new(user)).await?;
        for group_id in [user, Uuid::now_v7()] {
            // Raw INSERT on purpose: the rows under test, a membership under a user id and under
            // an unregistered id.
            let err = sqlx::query(
                "INSERT INTO proxiima_core.group_memberships (group_id, member_user_id, relation)
                 VALUES ($1, $2, 'viewer')",
            )
            .bind(group_id)
            .bind(member)
            .execute(pool)
            .await
            .expect_err("a membership's group must be a registered group");
            assert!(
                err.to_string()
                    .contains("group_memberships_group_registered_fk"),
                "{err}"
            );
        }
        // Raw INSERT on purpose: the row under test spells `group_kind` itself to get around the
        // registered-group rule.
        let err = sqlx::query(
            "INSERT INTO proxiima_core.group_memberships
                 (group_id, member_user_id, relation, group_kind)
             VALUES ($1, $2, 'viewer', 'personal')",
        )
        .bind(user)
        .bind(member)
        .execute(pool)
        .await
        .expect_err("the kind column cannot be spelled around");
        assert!(
            err.to_string().contains("group_memberships_group_kind_chk"),
            "{err}"
        );
        Ok::<_, Box<dyn std::error::Error>>(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}

#[tokio::test]
async fn publication_record_state_rejects_claimed() -> Result<(), Box<dyn std::error::Error>> {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_db(&db_name).await?;
    let result = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        apply_current_migrations(&pg).await?;
        let error = sqlx::query("SELECT 'claimed'::proxiima_core.publication_record_state")
            .execute(pg.pool_for_tests())
            .await
            .expect_err("record state must have no claimed variant");
        assert_eq!(
            error
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code)
                .as_deref(),
            Some("22P02")
        );
        Ok::<_, Box<dyn std::error::Error>>(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result
}
