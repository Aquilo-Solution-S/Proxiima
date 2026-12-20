//! Real-Postgres acceptance for cited-object identity replacement.

use crate::sidecars::{PgMigrationSchemas, PgSchemaEvolution};
use crate::test_fixtures::create_core_db;
use proxiima_core::spiice::{
    EmbeddingRecipe, Provenance, SchemaContract, SchemaEvolution, SchemaRef, SearchProjectionDecl,
    TransferRule,
};
use proxiima_core::verbs::schema::PayloadKind;
use proxiima_core::{StorageError, StorageRule};
use proxiima_pg_testkit::{drop_db, split_role_urls};
use sqlx::{Connection, PgConnection, PgPool};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

const SOURCE_SCHEMA: &str = "example/cited-object-v1";
const TARGET_SCHEMA: &str = "example/cited-object-v2";
const TARGET_CHAIN_SCHEMA: &str = "example/cited-object-v3";

static SOURCE: SchemaContract = SchemaContract {
    id: SchemaRef::new("example", "cited-object", 1),
    kind: PayloadKind::CitedObject,
    sidecar_table: None,
    search: SearchProjectionDecl::None {
        why: "blob",
        tag_column: None,
    },
    embedding: EmbeddingRecipe::Never { why: "blob" },
    transfer: TransferRule::StaysOnKey,
    provenance: Provenance::None,
    surfaces: &[],
    natural_key_columns: proxiima_core::NaturalKeyDeclaration::EMPTY,
};
static TARGET: SchemaContract = SchemaContract {
    id: SchemaRef::new("example", "cited-object", 2),
    ..SOURCE
};
static SECONDARY: SchemaContract = SchemaContract {
    id: SchemaRef::new("example", "cited-object-copy", 2),
    ..SOURCE
};
static TARGET_CHAIN: SchemaContract = SchemaContract {
    id: SchemaRef::new("example", "cited-object", 3),
    ..SOURCE
};
static EVOLUTION: SchemaEvolution = SchemaEvolution::new(
    "example/cited-object-v1-v2",
    &[SOURCE],
    &[TARGET, SECONDARY],
    2_026_110_600_010,
    &[],
    "replace cited-object identity while preserving bytes",
    "run the dedicated migration before serving",
);
static EVOLUTION_CHAIN: SchemaEvolution = SchemaEvolution::new(
    "example/cited-object-v2-v3",
    &[TARGET],
    &[TARGET_CHAIN],
    2_026_110_600_011,
    &[],
    "replace cited-object identity a second time",
    "run the dedicated migration before serving",
);

fn frozen_registry() -> super::PgSidecarRegistryFrozen {
    let schemas = PgMigrationSchemas::new();
    let program = PgSchemaEvolution::new(&EVOLUTION, schemas, |input, plan| {
        assert!(
            !input.blobs().is_empty(),
            "an evolution callback must not run for an owner with only an unrelated kind"
        );
        for source in input.blobs() {
            let target = plan.blob(source, TARGET.id, super::MigrationAdmission::New);
            let secondary = plan.blob(source, SECONDARY.id, super::MigrationAdmission::New);
            plan.map_blob(source, target, &[secondary])?;
        }
        Ok(())
    });
    super::PgSidecarRegistryFrozen {
        active_schema_ids: Arc::from([
            (PayloadKind::CitedObject, TARGET_SCHEMA.to_owned()),
            (PayloadKind::CitedObject, SECONDARY.id.render()),
        ]),
        evolutions: Arc::from([EVOLUTION]),
        evolution_programs: Arc::new(HashMap::from([(EVOLUTION.id, program)])),
        ..Default::default()
    }
}

fn frozen_chain_registry() -> super::PgSidecarRegistryFrozen {
    let first = PgSchemaEvolution::new(&EVOLUTION, PgMigrationSchemas::new(), |input, plan| {
        for source in input.blobs() {
            let target = plan.blob(source, TARGET.id, super::MigrationAdmission::New);
            let secondary = plan.blob(source, SECONDARY.id, super::MigrationAdmission::New);
            plan.map_blob(source, target, &[secondary])?;
        }
        Ok(())
    });
    let second = PgSchemaEvolution::new(
        &EVOLUTION_CHAIN,
        PgMigrationSchemas::new(),
        |input, plan| {
            for source in input.blobs() {
                let target = plan.blob(source, TARGET_CHAIN.id, super::MigrationAdmission::New);
                plan.map_blob(source, target, &[])?;
            }
            Ok(())
        },
    );
    super::PgSidecarRegistryFrozen {
        active_schema_ids: Arc::from([
            (PayloadKind::CitedObject, TARGET_CHAIN_SCHEMA.to_owned()),
            (PayloadKind::CitedObject, SECONDARY.id.render()),
        ]),
        evolutions: Arc::from([EVOLUTION, EVOLUTION_CHAIN]),
        evolution_programs: Arc::new(HashMap::from([
            (EVOLUTION.id, first),
            (EVOLUTION_CHAIN.id, second),
        ])),
        ..Default::default()
    }
}

async fn owner(pool: &PgPool) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *tx)
        .await?;
    // Raw INSERT on purpose: written as the platform role under its own scope setting; the owner builder takes a pool with no such setting.
    sqlx::query("INSERT INTO proxiima_core.owners (owner_id, kind) VALUES ($1, 'personal')")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(id)
}

#[tokio::test]
async fn cited_object_replacement_preserves_bytes_and_moves_only_primary_upload() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let platform = PgPool::connect(&platform_url).await?;
        let owner = owner(&platform).await?;
        let unrelated_owner = self::owner(&platform).await?;
        let source = Uuid::now_v7();
        let upload = Uuid::now_v7();
        let unrelated_content = Uuid::now_v7();
        let hash = vec![0x5a_u8; 32];

        let mut tx = platform.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        // Raw INSERT on purpose: the store identity a bare core database lacks, written inside the evolution transaction.
        sqlx::query("INSERT INTO proxiima_core.store_identity(singleton,store_number) VALUES(true,0) ON CONFLICT (singleton) DO NOTHING")
            .execute(&mut *tx).await?;
        // Raw INSERT on purpose: a blob under the old source schema, the shape the evolution under test migrates.
        sqlx::query("INSERT INTO proxiima_core.blob (blob_id,owner_id,schema_id,content_hash) VALUES ($1,$2,$3,$4)")
            .bind(source).bind(owner).bind(SOURCE_SCHEMA).bind(&hash)
            .execute(&mut *tx)
            .await?;
        // Raw INSERT: no write path for blob_uploads reachable from test fixtures (the object store writes it).
        sqlx::query("INSERT INTO proxiima_core.blob_uploads (upload_id,owner_id,bucket,object_key,filename,mime,expected_byte_len,blob_id,content_hash,object_store,expires_at) VALUES ($1,$2,'test','objects/blob','blob.bin','application/octet-stream',32,$3,$4,'s3:aws/bucket',now()+interval '1 day')")
            .bind(upload)
            .bind(owner)
            .bind(source)
            .bind(&hash)
            .execute(&mut *tx)
            .await?;
        // Raw INSERT on purpose: an unrelated owner's rows under the old source schema, which the evolution must leave alone.
        sqlx::query("INSERT INTO proxiima_core.content(content_id,owner_id,schema_id,content_hash) VALUES ($1,$2,$3,decode(repeat('04',32),'hex'))")
            .bind(unrelated_content)
            .bind(unrelated_owner)
            .bind(SOURCE_SCHEMA)
            .execute(&mut *tx)
            .await?;
        let unrelated_handle = Uuid::now_v7();
        let unrelated_t = Uuid::now_v7();
        sqlx::query("INSERT INTO proxiima_core.memory_head (handle,kind,schema_id,owner_id,t) VALUES ($1,'fact',$2,$3,$4)")
            .bind(unrelated_handle)
            .bind(SOURCE_SCHEMA)
            .bind(unrelated_owner)
            .bind(unrelated_t)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO proxiima_core.memory (handle,t,kind,owner_id,schema_id,occurred_at,origins,refs,goal_refs,sidecar_tables,\"by\") VALUES ($1,$2,'fact',$3,$4,now(),'{}','{}','{}','{}',$3)")
            .bind(unrelated_handle)
            .bind(unrelated_t)
            .bind(unrelated_owner)
            .bind(SOURCE_SCHEMA)
            .execute(&mut *tx)
            .await?;
        let metadata: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(upload)-'blob_id' FROM proxiima_core.blob_uploads upload WHERE upload_id=$1")
            .bind(upload).fetch_one(&mut *tx).await?;
        let registry = frozen_registry();
        registry
            .run_schema_evolution_in_tx(&mut tx, &EVOLUTION)
            .await
            .map_err(|error| sqlx::Error::Protocol(format!("schema evolution run failed: {error}")))?;
        registry
            .finish_schema_evolutions_in_tx(&mut tx)
            .await
            .map_err(|error| sqlx::Error::Protocol(format!("schema evolution finish failed: {error}")))?;

        let moved: Option<Uuid> = sqlx::query_scalar("SELECT blob_id FROM proxiima_core.blob_uploads WHERE upload_id=$1")
            .bind(upload)
            .fetch_optional(&mut *tx)
            .await?;
        let surviving: Vec<(Uuid, String, Vec<u8>)> = sqlx::query_as("SELECT blob_id,schema_id,content_hash FROM proxiima_core.blob WHERE owner_id=$1 ORDER BY blob_id")
            .bind(owner)
            .fetch_all(&mut *tx)
            .await?;
        assert_eq!(surviving.len(), 2);
        assert!(surviving.iter().all(|(_, schema, bytes)| bytes == &hash && schema != SOURCE_SCHEMA));
        let target = surviving.iter().find(|(_, schema, _)| schema == TARGET_SCHEMA).unwrap().0;
        assert_ne!(source, target);
        assert_eq!(moved, Some(target), "upload follows only the primary target");
        let after: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(upload)-'blob_id' FROM proxiima_core.blob_uploads upload WHERE upload_id=$1")
            .bind(upload).fetch_one(&mut *tx).await?;
        assert_eq!(metadata, after, "byte identity and all upload metadata stay exact");
        let content_survives: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM proxiima_core.content WHERE content_id=$1)",
        )
        .bind(unrelated_content)
        .fetch_one(&mut *tx)
        .await?;
        assert!(content_survives, "unrelated content sharing the source schema survives");
        let remaining_permits: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.schema_evolution_authority WHERE xact=pg_current_xact_id()")
            .fetch_one(&mut *tx)
            .await?;
        assert_eq!(remaining_permits, 0);
        tx.commit().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("cited-object replacement acceptance");
}

#[tokio::test]
async fn an_evolution_outside_the_migration_lane_is_refused() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let platform = PgPool::connect(&platform_url).await?;
        let owner = owner(&platform).await?;
        let mut tx = platform.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope','platform',true)")
            .execute(&mut *tx)
            .await?;
        // Raw INSERT on purpose: a blob under the old source schema, so the evolution has a pending step to lock.
        sqlx::query("INSERT INTO proxiima_core.blob(owner_id,schema_id,content_hash) VALUES($1,$2,decode(repeat('01',32),'hex'))")
            .bind(owner).bind(SOURCE_SCHEMA).execute(&mut *tx).await?;
        tx.commit().await?;

        // The same runner on a transaction that never entered the platform scope.
        let mut outside = platform.begin().await?;
        let refused = frozen_registry()
            .run_schema_evolution_in_tx(&mut outside, &EVOLUTION)
            .await
            .expect_err("only the migration lane runs an evolution");
        assert!(
            matches!(
                refused,
                StorageError::Refused {
                    rule: StorageRule::MigrationLaneRequired,
                    ..
                }
            ),
            "{refused:?}"
        );
        Ok::<(), sqlx::Error>(())
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("migration lane refusal");
}

/// A caller's transaction under a snapshot isolation would read the source
/// Owners' retired embedding spaces as of its first statement, before the
/// route locks the evolution waits for: refused before it reads anything.
#[tokio::test]
async fn an_evolution_on_a_repeatable_read_transaction_is_refused() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let platform = PgPool::connect(&platform_url).await?;
        let owner = owner(&platform).await?;
        let mut tx = platform
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ")
            .await?;
        sqlx::query("SELECT set_config('app.proxiima_scope','platform',true)")
            .execute(&mut *tx)
            .await?;
        // Raw INSERT on purpose: the store identity a bare core database lacks, written inside the evolution transaction.
        sqlx::query("INSERT INTO proxiima_core.store_identity(singleton,store_number) VALUES(true,0) ON CONFLICT (singleton) DO NOTHING")
            .execute(&mut *tx).await?;
        // Raw INSERT on purpose: a blob under the old source schema, so the evolution has a pending step to run.
        sqlx::query("INSERT INTO proxiima_core.blob(owner_id,schema_id,content_hash) VALUES($1,$2,decode(repeat('01',32),'hex'))")
            .bind(owner).bind(SOURCE_SCHEMA).execute(&mut *tx).await?;
        let refused = frozen_registry()
            .run_schema_evolution_in_tx(&mut tx, &EVOLUTION)
            .await
            .expect_err("an evolution runs only under READ COMMITTED");
        assert!(
            matches!(
                refused,
                StorageError::Refused {
                    rule: StorageRule::ReadCommittedRequired,
                    ..
                }
            ),
            "{refused:?}"
        );
        Ok::<(), sqlx::Error>(())
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("repeatable read refusal");
}

#[tokio::test]
async fn cited_object_chain_moves_upload_to_terminal_primary() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let platform = PgPool::connect(&platform_url).await?;
        let owner = owner(&platform).await?;
        let source = Uuid::now_v7();
        let upload = Uuid::now_v7();
        let hash = vec![0x6b_u8; 32];
        let mut tx = platform.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope','platform',true)")
            .execute(&mut *tx).await?;
        // Raw INSERT on purpose: the store identity a bare core database lacks, written inside the evolution transaction.
        sqlx::query("INSERT INTO proxiima_core.store_identity(singleton,store_number) VALUES(true,0) ON CONFLICT (singleton) DO NOTHING")
            .execute(&mut *tx).await?;
        // Raw INSERT on purpose: a blob under the old source schema, the shape the evolution under test migrates.
        sqlx::query("INSERT INTO proxiima_core.blob(blob_id,owner_id,schema_id,content_hash) VALUES($1,$2,$3,$4)")
            .bind(source).bind(owner).bind(SOURCE_SCHEMA).bind(&hash)
            .execute(&mut *tx).await?;
        // Raw INSERT: no write path for blob_uploads reachable from test fixtures (the object store writes it).
        sqlx::query("INSERT INTO proxiima_core.blob_uploads(upload_id,owner_id,bucket,object_key,filename,mime,expected_byte_len,blob_id,content_hash,object_store,expires_at) VALUES($1,$2,'test','objects/chain','chain.bin','application/octet-stream',32,$3,$4,'s3:aws/bucket',now()+interval '1 day')")
            .bind(upload).bind(owner).bind(source).bind(&hash)
            .execute(&mut *tx).await?;
        let metadata: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(upload)-'blob_id' FROM proxiima_core.blob_uploads upload WHERE upload_id=$1")
            .bind(upload).fetch_one(&mut *tx).await?;
        let registry = frozen_chain_registry();
        registry
            .run_schema_evolution_in_tx(&mut tx, &EVOLUTION)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        let intermediate: Uuid = sqlx::query_scalar("SELECT blob_id FROM proxiima_core.blob WHERE owner_id=$1 AND schema_id=$2")
            .bind(owner).bind(TARGET_SCHEMA).fetch_one(&mut *tx).await?;
        registry
            .run_schema_evolution_in_tx(&mut tx, &EVOLUTION_CHAIN)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        registry
            .finish_schema_evolutions_in_tx(&mut tx)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        let terminal: Uuid = sqlx::query_scalar("SELECT blob_id FROM proxiima_core.blob WHERE owner_id=$1 AND schema_id=$2")
            .bind(owner).bind(TARGET_CHAIN_SCHEMA).fetch_one(&mut *tx).await?;
        let moved: Uuid = sqlx::query_scalar("SELECT blob_id FROM proxiima_core.blob_uploads WHERE upload_id=$1")
            .bind(upload).fetch_one(&mut *tx).await?;
        assert_eq!(moved, terminal);
        let source_count: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.blob WHERE blob_id=ANY($1::uuid[])")
            .bind(vec![source, intermediate]).fetch_one(&mut *tx).await?;
        assert_eq!(source_count, 0);
        let secondary_count: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.blob WHERE owner_id=$1 AND schema_id=$2")
            .bind(owner).bind(SECONDARY.id.render()).fetch_one(&mut *tx).await?;
        assert_eq!(secondary_count, 1);
        let bytes: Vec<u8> = sqlx::query_scalar("SELECT content_hash FROM proxiima_core.blob WHERE blob_id=$1")
            .bind(terminal).fetch_one(&mut *tx).await?;
        assert_eq!(bytes, hash);
        assert_ne!(terminal, intermediate);
        let after: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(upload)-'blob_id' FROM proxiima_core.blob_uploads upload WHERE upload_id=$1")
            .bind(upload).fetch_one(&mut *tx).await?;
        assert_eq!(after, metadata, "the entire upload receipt stays exact");
        tx.commit().await?;
        Ok::<(), sqlx::Error>(())
    }.await;
    drop_db(&database).await.expect("drop test database");
    result.expect("cited-object chained replacement acceptance");
}

/// Step 1 of the migration-session observer: probe whether another transaction
/// currently holds a conflicting lock on `proxiima_core.schema_evolution`.
/// Only SQLSTATE `55P03` (`lock_not_available`) means held; success means
/// released; any other error fails the test. Always rolls back the observer
/// transaction before either connection continues.
async fn observer_lock_held(observer: &mut PgConnection) -> Result<bool, sqlx::Error> {
    let mut tx = observer.begin().await?;
    let probe =
        sqlx::query("LOCK TABLE proxiima_core.schema_evolution IN ACCESS EXCLUSIVE MODE NOWAIT")
            .execute(tx.as_mut())
            .await;
    tx.rollback().await?;
    match probe {
        Ok(_) => Ok(false),
        Err(error)
            if error
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code)
                .as_deref()
                == Some("55P03") =>
        {
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

/// Step 3 of the observer: count completion rows for `evolution_id` in a fresh
/// platform-scoped transaction on the second connection.
async fn observer_completion_rows(
    observer: &mut PgConnection,
    evolution_id: &str,
) -> Result<i64, sqlx::Error> {
    let mut tx = crate::platform_scope::begin_migration_transaction_raw(observer)
        .await
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM proxiima_core.schema_evolution WHERE evolution_id = $1",
    )
    .bind(evolution_id)
    .fetch_one(tx.as_mut())
    .await?;
    tx.rollback().await?;
    Ok(count)
}

/// Exercise a refused `finish_schema_evolutions` through the public
/// [`crate::PgMigrationSession`] and assert the observer sees the lock
/// released before the connection is reused and zero committed rows after raw
/// `COMMIT`. Returns the observed `Proxiima.Migrations.TransactionState` name.
async fn run_refused_finish_scenario(prefix: &str) -> &'static str {
    let database = format!("{prefix}_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let mut conn_c = PgConnection::connect(&platform_url).await?;
        let mut conn_b = PgConnection::connect(&platform_url).await?;
        let registry = frozen_chain_registry();

        let session = crate::PgMigrationSession::begin(&mut conn_c)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        let session = session
            .run_schema_evolution(&registry, &EVOLUTION)
            .await
            .map_err(|refused| sqlx::Error::Protocol(refused.into_error().to_string()))?;
        assert!(
            observer_lock_held(&mut conn_b).await?,
            "running the first evolution step must hold a lock on schema_evolution"
        );

        let refused = session
            .finish_schema_evolutions(&registry)
            .await
            .expect_err("finishing with a pending chain step must refuse");
        let (error, rollback) = refused.into_parts();
        assert!(
            matches!(
                &error,
                StorageError::MigrationRequired { details } if details.contains(EVOLUTION_CHAIN.id)
            ),
            "expected MigrationRequired naming {}, got {error:?}",
            EVOLUTION_CHAIN.id
        );
        rollback.expect("refused step must roll back cleanly");

        // Before conn_c is reused: the lock must already be released.
        assert!(
            !observer_lock_held(&mut conn_b).await?,
            "refused finish must release table locks before returning"
        );
        // Raw COMMIT on conn_c: wire form of ignoring the refusal and committing.
        sqlx::raw_sql("COMMIT").execute(&mut conn_c).await?;
        assert_eq!(
            observer_completion_rows(&mut conn_b, EVOLUTION.id).await?,
            0,
            "raw COMMIT after a refused finish must leave zero completion rows"
        );
        conn_c.close().await?;
        conn_b.close().await?;
        Ok::<&'static str, sqlx::Error>("closed")
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("refused finish leaves nothing to commit")
}

/// Exercise both chain steps, `finish_schema_evolutions`, and `commit` through
/// the public [`crate::PgMigrationSession`], asserting the observer sees both
/// completion rows. Returns the observed `Proxiima.Migrations.TransactionState`
/// name.
async fn run_completed_chain_scenario(prefix: &str) -> &'static str {
    let database = format!("{prefix}_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let mut conn_c = PgConnection::connect(&platform_url).await?;
        let mut conn_b = PgConnection::connect(&platform_url).await?;
        let registry = frozen_chain_registry();

        let session = crate::PgMigrationSession::begin(&mut conn_c)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        let session = session
            .run_schema_evolution(&registry, &EVOLUTION)
            .await
            .map_err(|refused| sqlx::Error::Protocol(refused.into_error().to_string()))?;
        let session = session
            .run_schema_evolution(&registry, &EVOLUTION_CHAIN)
            .await
            .map_err(|refused| sqlx::Error::Protocol(refused.into_error().to_string()))?;
        let session = session
            .finish_schema_evolutions(&registry)
            .await
            .map_err(|refused| sqlx::Error::Protocol(refused.into_error().to_string()))?;
        session.commit().await?;

        assert!(
            !observer_lock_held(&mut conn_b).await?,
            "commit must release table locks"
        );
        assert_eq!(
            observer_completion_rows(&mut conn_b, EVOLUTION.id).await?,
            1,
            "committed chain must record the first evolution row"
        );
        assert_eq!(
            observer_completion_rows(&mut conn_b, EVOLUTION_CHAIN.id).await?,
            1,
            "committed chain must record the second evolution row"
        );
        conn_c.close().await?;
        conn_b.close().await?;
        Ok::<&'static str, sqlx::Error>("open")
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("completed chain commits both rows")
}

#[tokio::test]
async fn a_refused_finish_leaves_nothing_to_commit() {
    assert_eq!(
        run_refused_finish_scenario("proxiima_test_ref").await,
        "closed"
    );
}

#[tokio::test]
async fn a_completed_evolution_chain_commits_both_rows() {
    assert_eq!(
        run_completed_chain_scenario("proxiima_test_done").await,
        "open"
    );
}

/// Planted control: the internal executor on a raw platform transaction without
/// rollback leaves the lock held and lets the raw transaction commit the first
/// completion row, which the observer detects.
#[tokio::test]
async fn the_observer_rejects_a_refusal_that_did_not_roll_back() {
    let database = format!("proxiima_test_ctrl_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let mut conn_c = PgConnection::connect(&platform_url).await?;
        let mut conn_b = PgConnection::connect(&platform_url).await?;
        let registry = frozen_chain_registry();

        let mut tx = crate::platform_scope::begin_migration_transaction_raw(&mut conn_c)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        super::execute::run(&registry, &mut tx, &EVOLUTION)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        let error = super::execute::finish(&registry, &mut tx)
            .await
            .expect_err("finishing with a pending chain step must refuse");
        assert!(
            matches!(
                &error,
                StorageError::MigrationRequired { details } if details.contains(EVOLUTION_CHAIN.id)
            ),
            "expected MigrationRequired naming {}, got {error:?}",
            EVOLUTION_CHAIN.id
        );
        // No rollback: the observer must see the lock still held, and commit
        // must persist the first step's completion row.
        assert!(
            observer_lock_held(&mut conn_b).await?,
            "without rollback the observer must detect the held lock"
        );
        tx.commit().await?;
        assert_eq!(
            observer_completion_rows(&mut conn_b, EVOLUTION.id).await?,
            1,
            "without rollback a commit must persist the first completion row"
        );
        conn_c.close().await?;
        conn_b.close().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("planted no-rollback control");
}

/// Replay `Proxiima.Migrations.transactionAfter` against real PostgreSQL
/// through [`crate::PgMigrationSession`].
///
/// The two `open` rows run on Postgres (`done` and `refused`). The two `closed`
/// rows have no Rust receiver once the session is consumed; they are held by
/// `Causa.migration_closed_is_terminal`,
/// `Causa.migration_stays_open_iff_no_step_refused` and the moved-value doctest
/// on [`crate::PgMigrationSession::finish_schema_evolutions`].
#[tokio::test]
async fn transaction_after_matches_ledger_vectors() {
    #[derive(serde::Deserialize)]
    struct Vector {
        #[serde(rename = "in")]
        inputs: [String; 2],
        out: String,
    }

    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))
            .expect("ledger vectors are valid JSON");
    let rows: Vec<Vector> =
        serde_json::from_value(vectors["Proxiima.Migrations.transactionAfter"].clone())
            .expect("the ledger emits transactionAfter decisions");
    let mut replayed = 0;
    for Vector { inputs, out } in rows {
        let [state, answer] = inputs.each_ref().map(String::as_str);
        match (state, answer) {
            ("open", "done") => {
                // `Proxiima.Migrations.StepAnswer`, `Proxiima.Migrations.TransactionState`,
                // `Proxiima.Migrations.transactionAfter`,
                // `Proxiima.Migrations.transaction_open_only_past_a_step_that_ran`.
                let observed = run_completed_chain_scenario("proxiima_test_v_done").await;
                assert_eq!(observed, out, "{inputs:?}");
                replayed += 1;
            }
            ("open", "refused") => {
                let observed = run_refused_finish_scenario("proxiima_test_v_ref").await;
                assert_eq!(observed, out, "{inputs:?}");
                replayed += 1;
            }
            ("closed", "done" | "refused") => {
                // Consumed by value: no runtime receiver exists in Rust.
            }
            _ => panic!("unknown transactionAfter vector inputs: {inputs:?}"),
        }
    }
    assert_eq!(replayed, 2);
}
