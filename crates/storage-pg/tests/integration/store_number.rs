use proxiima_core::storage_ports::{FactIngestPort, OwnerWritePermit};
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::{MemoryId, MemoryKind, OwnerId, SchemaId, SchemaVersion, SqlText, UserId};
use proxiima_pg_testkit::{DbGuard, db_url, split_role_urls};
use proxiima_storage_pg::test_fixtures::create_core_db;
use proxiima_storage_pg::{PgMigrationStorage, PgPlatformScope, PgPoolConfig, PgStorage, PgTuning};
use sqlx::Connection as _;
use uuid::Uuid;

const UUID_TIMESTAMP_BITS: usize = proxiima_core::ledger!(Proxiima.Identity.uuidTimestampBits);

fn draft() -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new("core/collision-test-v1".into()),
        schema_version: SchemaVersion::new(1),
        handle: None,
        source_id: None,
        ingest_key: None,
        payload: Vec::new(),
        rendered_text: None,
        lexical_language: None,
        receipt: None,
        occurred_at: None,
        citation: None,
        additional_references: Vec::new(),
        refs: Vec::new(),
        blob_id: None,
        kind: proxiima_core::MemoryKind::Fact,
        request: None,
    }
}

async fn assert_store_number_bounds(
    scope: &PgPlatformScope,
) -> Result<(), Box<dyn std::error::Error>> {
    let min = i32::from(u16::MIN);
    let max = i32::from(u16::MAX);
    for (number, allowed) in [(min - 1, false), (min, true), (max, true), (max + 1, false)] {
        let mut tx = scope.begin().await?;
        let result =
            sqlx::query("INSERT INTO proxiima_core.store_identity (store_number) VALUES ($1)")
                .bind(number)
                .execute(tx.as_mut())
                .await;
        if allowed {
            result?;
        } else {
            let error = result.expect_err("number outside the u16 range must be refused");
            assert_eq!(
                error
                    .as_database_error()
                    .and_then(sqlx::error::DatabaseError::constraint),
                Some("store_identity_store_number_check"),
            );
        }
        tx.rollback().await?;
    }
    Ok(())
}

/// A statement asks the time of every row it reads, so the planner inlines the
/// function, and inlined it answers the id's time whatever the session's zone.
#[tokio::test]
async fn a_read_of_many_rows_asks_the_time_of_each_without_a_function_call()
-> Result<(), Box<dyn std::error::Error>> {
    let name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&name).await?;
    let _guard = DbGuard::adopt(name.clone());
    let mut connection = sqlx::PgConnection::connect(&db_url(&name)).await?;
    sqlx::query("SET TIME ZONE 'Europe/Berlin'")
        .execute(&mut connection)
        .await?;
    let plan: Vec<String> = sqlx::query_scalar(
        "EXPLAIN (VERBOSE, COSTS OFF)
         SELECT proxiima_core.memory_created_at(one) FROM unnest(ARRAY[gen_random_uuid()]) AS one",
    )
    .fetch_all(&mut connection)
    .await?;
    let plan = plan.join("\n");
    assert!(!plan.contains("memory_created_at"), "{plan}");
    for millis in [0_u64, 999] {
        let mut bytes = proxiima_core::new_memory_uuid(3).into_bytes();
        bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
        let id = Uuid::from_bytes(bytes);
        let sql_time: time::OffsetDateTime =
            sqlx::query_scalar("SELECT proxiima_core.memory_created_at($1)")
                .bind(id)
                .fetch_one(&mut connection)
                .await?;
        assert_eq!(sql_time, MemoryId::new(id).created_at(), "{millis}");
    }
    Ok(())
}

#[tokio::test]
async fn store_identity_is_required_persisted_and_immutable()
-> Result<(), Box<dyn std::error::Error>> {
    let name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&name).await?;
    let _guard = DbGuard::adopt(name.clone());
    let (runtime_url, platform_url) = split_role_urls(&name).await?;
    let migration = PgMigrationStorage::connect_with_config(
        &platform_url,
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await?;
    migration.run_migrations().await?;
    let platform_pool = sqlx::PgPool::connect(&platform_url).await?;
    let scope = PgPlatformScope::new(platform_pool, &["proxiima_core"]).await?;
    // Check each bound in a rolled-back transaction before populating the singleton.
    assert_store_number_bounds(&scope).await?;
    assert!(matches!(
        PgStorage::connect_with_config(
            &runtime_url,
            PgPoolConfig::default(),
            PgTuning::default(),
            scope.clone(),
            3,
        )
        .await,
        Err(proxiima_core::StorageError::MigrationRequired { details })
            if details.contains("no persisted number")
    ));
    migration.initialize_store_number(3).await?;
    migration.initialize_store_number(3).await?;
    assert!(
        migration
            .initialize_store_number(4)
            .await
            .unwrap_err()
            .to_string()
            .contains("differs")
    );
    assert!(
        PgStorage::connect_with_config(
            &runtime_url,
            PgPoolConfig::default(),
            PgTuning::default(),
            scope.clone(),
            4,
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("differs")
    );
    let pg = PgStorage::connect_with_config(
        &runtime_url,
        PgPoolConfig::default(),
        PgTuning::default(),
        scope.clone(),
        3,
    )
    .await?;
    assert_eq!(pg.store_number(), 3);
    let mut tx = scope.begin().await?;
    assert!(
        sqlx::query("UPDATE proxiima_core.store_identity SET store_number = 4")
            .execute(tx.as_mut())
            .await
            .is_err()
    );
    tx.rollback().await?;
    let mut tx = scope.begin().await?;
    assert!(
        sqlx::query("DELETE FROM proxiima_core.store_identity")
            .execute(tx.as_mut())
            .await
            .is_err()
    );
    tx.rollback().await?;
    let current = proxiima_core::new_memory_uuid(3);
    let mut tx = scope.begin().await?;
    sqlx::query("SET LOCAL TIME ZONE 'Europe/Berlin'")
        .execute(tx.as_mut())
        .await?;
    for millis in [0, 1, 999, 1000, (1_u64 << UUID_TIMESTAMP_BITS) - 1] {
        let mut bytes = current.into_bytes();
        bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
        let id = Uuid::from_bytes(bytes);
        let sql_time: time::OffsetDateTime =
            sqlx::query_scalar("SELECT proxiima_core.memory_created_at($1)")
                .bind(id)
                .fetch_one(tx.as_mut())
                .await?;
        assert_eq!(sql_time, MemoryId::new(id).created_at());
    }
    let sql_time: time::OffsetDateTime =
        sqlx::query_scalar("SELECT proxiima_core.memory_created_at($1)")
            .bind(current)
            .fetch_one(tx.as_mut())
            .await?;
    assert_eq!(sql_time, MemoryId::new(current).created_at());
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn a_colliding_insert_retries_without_leaving_an_old_head()
-> Result<(), Box<dyn std::error::Error>> {
    let (pg, guard) = proxiima_storage_pg::test_fixtures::fresh_pg("store_collision").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    let existing = pg.ingest_fact_atomic(&permit, &draft(), None).await?;
    let admin = sqlx::PgPool::connect(&db_url(guard.name())).await?;
    let existing_t = existing.memory_id.into_inner();
    assert_eq!(existing_t.get_version_num(), 8);
    assert_eq!(proxiima_core::memory_store_number(existing_t), 1);
    let occurred_at: time::OffsetDateTime =
        sqlx::query_scalar("SELECT occurred_at FROM proxiima_core.memory WHERE t = $1")
            .bind(existing_t)
            .fetch_one(&admin)
            .await?;
    assert_eq!(occurred_at, existing.memory_id.created_at());
    let mut collision_sql = SqlText::new(
        "CREATE SEQUENCE proxiima_core.collision_attempt;
         GRANT USAGE ON SEQUENCE proxiima_core.collision_attempt TO PUBLIC;
         CREATE FUNCTION proxiima_core.force_one_collision() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF nextval('proxiima_core.collision_attempt') = 1 THEN NEW.t := ",
    );
    collision_sql
        .push("'")
        .push_uuid(existing.memory_id.into_inner())
        .push("'");
    collision_sql.push(
        "; END IF;
             RETURN NEW;
         END; $$;
         CREATE TRIGGER force_collision BEFORE INSERT ON proxiima_core.memory
             FOR EACH ROW EXECUTE FUNCTION proxiima_core.force_one_collision();",
    );
    sqlx::raw_sql(collision_sql).execute(&admin).await?;
    let mut colliding = draft();
    colliding.source_id = Some("collision-source".into());
    colliding.ingest_key = Some("succeeds-after-collision".into());
    let outcome = pg.ingest_fact_atomic(&permit, &colliding, None).await?;
    assert_ne!(outcome.memory_id, existing.memory_id);
    assert_eq!(
        proxiima_core::memory_store_number(outcome.memory_id.into_inner()),
        1
    );
    let heads: i64 =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory_head WHERE owner_id = $1")
            .bind(owner.into_inner())
            .fetch_one(&admin)
            .await?;
    assert_eq!(heads, 2);
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory WHERE owner_id = $1")
            .bind(owner.into_inner())
            .fetch_one(&admin)
            .await?;
    assert_eq!(rows, 2);
    let keyed_t: Uuid = sqlx::query_scalar("SELECT t FROM proxiima_core.ingest_keys WHERE owner_id = $1 AND source_id = 'collision-source'")
        .bind(owner.into_inner()).fetch_one(&admin).await?;
    assert_eq!(keyed_t, outcome.memory_id.into_inner());
    // A second collision refuses rather than entering the outer transient retry.
    let mut collision_sql = SqlText::new(
        "CREATE OR REPLACE FUNCTION proxiima_core.force_one_collision() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM nextval('proxiima_core.collision_attempt');
             NEW.t := ",
    );
    collision_sql
        .push("'")
        .push_uuid(existing.memory_id.into_inner())
        .push("'");
    collision_sql.push(
        ";
             RETURN NEW;
         END; $$;",
    );
    sqlx::raw_sql(collision_sql).execute(&admin).await?;
    colliding.ingest_key = Some("refused-after-two-collisions".into());
    let refused = pg
        .ingest_fact_atomic(&permit, &colliding, None)
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        proxiima_core::StorageError::ConstraintViolation(_)
    ));
    let attempts: i64 =
        sqlx::query_scalar("SELECT last_value FROM proxiima_core.collision_attempt")
            .fetch_one(&admin)
            .await?;
    assert_eq!(attempts, 4);
    let keys: i64 =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.ingest_keys WHERE owner_id = $1")
            .bind(owner.into_inner())
            .fetch_one(&admin)
            .await?;
    assert_eq!(keys, 1, "the refused write leaves no replay key");
    let heads: i64 =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory_head WHERE owner_id = $1")
            .bind(owner.into_inner())
            .fetch_one(&admin)
            .await?;
    assert_eq!(heads, 2);
    Ok(())
}
