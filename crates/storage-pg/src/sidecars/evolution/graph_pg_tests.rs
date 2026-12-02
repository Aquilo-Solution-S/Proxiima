use crate::sidecars::evolution::graph;
use crate::test_fixtures::create_core_db;
use proxiima_core::{StorageError, StorageRule};
use proxiima_pg_testkit::{drop_db, split_role_urls};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

const SOURCE_SCHEMA: &str = "test/fact-v1";
const TARGET_SCHEMA: &str = "test/fact-v2";
const GOAL_SCHEMA: &str = "test/goal-v1";
const ABSTRACTION_SOURCE_SCHEMA: &str = "test/abstraction-v1";
const ABSTRACTION_TARGET_SCHEMA: &str = "test/abstraction-v2";

async fn owner_id(pool: &PgPool) -> Result<Uuid, sqlx::Error> {
    let owner = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *tx)
        .await?;
    // Raw INSERT on purpose: written as the platform role under its own scope setting; the owner builder takes a pool with no such setting.
    sqlx::query("INSERT INTO proxiima_core.owners (owner_id, kind) VALUES ($1, 'personal')")
        .bind(owner)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(owner)
}

async fn seed_goal_and_fact(pool: &PgPool, owner: Uuid) -> Result<(Uuid, Uuid, Uuid), sqlx::Error> {
    let goal_handle = Uuid::now_v7();
    let goal_t = Uuid::now_v7();
    let fact_handle = Uuid::now_v7();
    let fact_t = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *tx)
        .await?;
    // Raw INSERT on purpose: rows under the old source schema, the shape the evolution under test migrates.
    sqlx::query(
        "INSERT INTO proxiima_core.goal_head (handle, schema_id, owner_id, t)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(goal_handle)
    .bind(GOAL_SCHEMA)
    .bind(owner)
    .bind(goal_t)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.goal
         (handle, t, owner_id, title, state, request_id, \"by\", via)
         VALUES ($1, $2, $3, 'graph test goal', 'Active', 'graph-test', $3, NULL)",
    )
    .bind(goal_handle)
    .bind(goal_t)
    .bind(owner)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         VALUES ($1, 'fact', $2, $3, $4)",
    )
    .bind(fact_handle)
    .bind(SOURCE_SCHEMA)
    .bind(owner)
    .bind(fact_t)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory
         (handle, t, kind, owner_id, schema_id, occurred_at, goal_refs, \"by\")
         VALUES ($1, $2, 'fact', $3, $4, now(), $5, $3)",
    )
    .bind(fact_handle)
    .bind(fact_t)
    .bind(owner)
    .bind(SOURCE_SCHEMA)
    .bind(vec![goal_t])
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((goal_t, fact_handle, fact_t))
}

async fn migrate_fact(
    pool: &PgPool,
    owner: Uuid,
    fact_handle: Uuid,
    fact_t: Uuid,
    goal_refs: Vec<Uuid>,
    refs: Vec<Uuid>,
) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *tx)
        .await?;
    // Raw INSERT on purpose: the authority permit the evolution holds for the transaction that migrates the row.
    sqlx::query(
        "INSERT INTO proxiima_core.schema_evolution_authority
         (record_kind, source_id, target_id, source_schema, target_schema,
          source_handle, target_handle, record_owner, primary_target)
         VALUES ('memory', $1, $1, $2, $3, $4, $4, $5, true)",
    )
    .bind(fact_t)
    .bind(SOURCE_SCHEMA)
    .bind(TARGET_SCHEMA)
    .bind(fact_handle)
    .bind(owner)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE proxiima_core.memory_head SET schema_id = $1 WHERE handle = $2")
        .bind(TARGET_SCHEMA)
        .bind(fact_handle)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE proxiima_core.memory SET schema_id = $1, goal_refs = $2, refs = $3 WHERE t = $4",
    )
    .bind(TARGET_SCHEMA)
    .bind(goal_refs)
    .bind(refs)
    .bind(fact_t)
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}

#[tokio::test]
async fn graph_accepts_only_authorized_erased_origin_witness() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let platform = PgPool::connect(&platform_url).await?;
        let owner = owner_id(&platform).await?;
        let fact_handle = Uuid::now_v7();
        let fact_t = Uuid::now_v7();
        let support_fact_handle = Uuid::now_v7();
        let support_fact_t = Uuid::now_v7();
        let old_abstraction_handle = Uuid::now_v7();
        let old_abstraction_t = Uuid::now_v7();
        let new_abstraction_handle = Uuid::now_v7();
        let new_abstraction_t = Uuid::now_v7();
        let ids = GraphSeedIds {
            fact_handle,
            fact_t,
            support_fact_handle,
            support_fact_t,
            old_abstraction_handle,
            old_abstraction_t,
        };
        let content_id = seed_graph_memory(&platform, owner, &ids).await?;

        let mut tx = platform.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        // Raw INSERT on purpose: the authority permit the evolution holds for the transaction that migrates the row.
        sqlx::query(
            "INSERT INTO proxiima_core.schema_evolution_authority
             (record_kind, source_id, target_id, source_schema, target_schema,
              source_handle, target_handle, record_owner, primary_target)
             VALUES ('memory', $1, $2, $3, $4, $5, $6, $7, true)",
        )
        .bind(old_abstraction_t)
        .bind(new_abstraction_t)
        .bind(ABSTRACTION_SOURCE_SCHEMA)
        .bind(ABSTRACTION_TARGET_SCHEMA)
        .bind(old_abstraction_handle)
        .bind(new_abstraction_handle)
        .bind(owner)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM proxiima_core.memory WHERE t = $1")
            .bind(fact_t)
            .execute(&mut *tx)
            .await?;
        // Raw INSERT on purpose: the migrated target row, written inside the evolution transaction beside its permit.
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             VALUES ($1, 'abstraction', $2, $3, $4)",
        )
        .bind(new_abstraction_handle)
        .bind(ABSTRACTION_TARGET_SCHEMA)
        .bind(owner)
        .bind(new_abstraction_t)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, origins, content_id, \"by\")
             VALUES ($1, $2, 'abstraction', $3, $4, $5, $6, $3)",
        )
        .bind(new_abstraction_handle)
        .bind(new_abstraction_t)
        .bind(owner)
        .bind(ABSTRACTION_TARGET_SCHEMA)
        .bind(vec![fact_t])
        .bind(content_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM proxiima_core.memory WHERE t = $1")
            .bind(old_abstraction_t)
            .execute(&mut *tx)
            .await?;
        let witness_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM proxiima_core.erased_pin_target WHERE t = $1")
                .bind(old_abstraction_t)
                .fetch_one(&mut *tx)
                .await?;
        assert_eq!(
            witness_count, 0,
            "mapped source deletion must not mint a witness"
        );
        graph::validate(&mut tx)
            .await
            .expect("the captured Fact origin witness is valid for its migrated target");

        assert_ordinary_origin_refused(&mut tx, owner, fact_t, support_fact_t, content_id).await?;
        tx.rollback().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("erased origin witness graph validation");
}

async fn assert_ordinary_origin_refused(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: Uuid,
    fact_t: Uuid,
    support_fact_t: Uuid,
    content_id: Uuid,
) -> Result<(), sqlx::Error> {
    let ordinary_handle = Uuid::now_v7();
    let ordinary_t = Uuid::now_v7();
    // Raw INSERT on purpose: an ordinary Abstraction whose origin is erased, which the graph check must refuse.
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         VALUES ($1, 'abstraction', $2, $3, $4)",
    )
    .bind(ordinary_handle)
    .bind("test/ordinary-abstraction")
    .bind(owner)
    .bind(ordinary_t)
    .execute(&mut **tx)
    .await?;
    let error = sqlx::query(
        "INSERT INTO proxiima_core.memory
         (handle, t, kind, owner_id, schema_id, origins, refs, content_id, \"by\")
         VALUES ($1, $2, 'abstraction', $3, $4, $5, $6, $7, $3)",
    )
    .bind(ordinary_handle)
    .bind(ordinary_t)
    .bind(owner)
    .bind("test/ordinary-abstraction")
    .bind(vec![fact_t])
    .bind(vec![support_fact_t])
    .bind(content_id)
    .execute(&mut **tx)
    .await
    .expect_err("an ordinary abstraction cannot invent an erased origin");
    let error = crate::map_err(error);
    assert!(
        matches!(
            error,
            StorageError::Refused {
                rule: StorageRule::OriginPinMissing,
                ..
            }
        ),
        "{error:?}"
    );
    Ok(())
}

struct GraphSeedIds {
    fact_handle: Uuid,
    fact_t: Uuid,
    support_fact_handle: Uuid,
    support_fact_t: Uuid,
    old_abstraction_handle: Uuid,
    old_abstraction_t: Uuid,
}

async fn seed_graph_memory(
    platform: &PgPool,
    owner: Uuid,
    ids: &GraphSeedIds,
) -> Result<Uuid, sqlx::Error> {
    let content_id = Uuid::now_v7();
    let mut seed = platform.begin().await?;
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *seed)
        .await?;
    for (handle, t) in [
        (ids.fact_handle, ids.fact_t),
        (ids.support_fact_handle, ids.support_fact_t),
    ] {
        // Raw INSERT on purpose: rows under the old source schema, the shape the evolution under test migrates.
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             VALUES ($1, 'fact', $2, $3, $4)",
        )
        .bind(handle)
        .bind(SOURCE_SCHEMA)
        .bind(owner)
        .bind(t)
        .execute(&mut *seed)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, occurred_at, \"by\")
             VALUES ($1, $2, 'fact', $3, $4, now(), $3)",
        )
        .bind(handle)
        .bind(t)
        .bind(owner)
        .bind(SOURCE_SCHEMA)
        .execute(&mut *seed)
        .await?;
    }
    sqlx::query(
        "INSERT INTO proxiima_core.content (content_id, owner_id, schema_id, content_hash)
         VALUES ($1, $2, $3, decode(repeat('03', 32), 'hex'))",
    )
    .bind(content_id)
    .bind(owner)
    .bind(ABSTRACTION_SOURCE_SCHEMA)
    .execute(&mut *seed)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         VALUES ($1, 'abstraction', $2, $3, $4)",
    )
    .bind(ids.old_abstraction_handle)
    .bind(ABSTRACTION_SOURCE_SCHEMA)
    .bind(owner)
    .bind(ids.old_abstraction_t)
    .execute(&mut *seed)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory
         (handle, t, kind, owner_id, schema_id, origins, content_id, \"by\")
         VALUES ($1, $2, 'abstraction', $3, $4, $5, $6, $3)",
    )
    .bind(ids.old_abstraction_handle)
    .bind(ids.old_abstraction_t)
    .bind(owner)
    .bind(ABSTRACTION_SOURCE_SCHEMA)
    .bind(vec![ids.fact_t])
    .bind(content_id)
    .execute(&mut *seed)
    .await?;
    seed.commit().await?;
    Ok(content_id)
}

#[tokio::test]
async fn content_cleanup_is_scoped_and_keeps_referenced_history() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let platform = PgPool::connect(&platform_url).await?;
        let owner = owner_id(&platform).await?;
        let ids = GraphSeedIds {
            fact_handle: Uuid::now_v7(),
            fact_t: Uuid::now_v7(),
            support_fact_handle: Uuid::now_v7(),
            support_fact_t: Uuid::now_v7(),
            old_abstraction_handle: Uuid::now_v7(),
            old_abstraction_t: Uuid::now_v7(),
        };
        let referenced = seed_graph_memory(&platform, owner, &ids).await?;
        let scoped_orphan = Uuid::now_v7();
        let unrelated_orphan = Uuid::now_v7();
        let other_owner = owner_id(&platform).await?;
        let mut tx = platform.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        let forgotten =
            sqlx::query("UPDATE proxiima_core.memory SET forgotten_at=now() WHERE t=$1")
                .bind(ids.old_abstraction_t)
                .execute(&mut *tx)
                .await?;
        assert_eq!(forgotten.rows_affected(), 1);
        for (content_id, content_owner, byte) in [
            (scoped_orphan, owner, 0x11_u8),
            (unrelated_orphan, other_owner, 0x22_u8),
        ] {
            // Raw INSERT on purpose: orphan Content rows of two owners, which no write path leaves behind.
            sqlx::query(
                "INSERT INTO proxiima_core.content (content_id, owner_id, schema_id, content_hash)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(content_id)
            .bind(content_owner)
            .bind(ABSTRACTION_SOURCE_SCHEMA)
            .bind(vec![byte; 32])
            .execute(&mut *tx)
            .await?;
        }

        super::finish::remove_unused_content(&mut tx, &[scoped_orphan, referenced])
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;

        let remaining: Vec<Uuid> = sqlx::query_scalar(
            "SELECT content_id FROM proxiima_core.content
             WHERE content_id=ANY($1::uuid[]) ORDER BY content_id",
        )
        .bind(vec![scoped_orphan, referenced, unrelated_orphan])
        .fetch_all(&mut *tx)
        .await?;
        assert!(!remaining.contains(&scoped_orphan));
        assert!(remaining.contains(&referenced));
        assert!(remaining.contains(&unrelated_orphan));
        tx.commit().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("scoped content cleanup");
}

#[tokio::test]
async fn graph_accepts_migrated_fact_goal_reference() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let platform = PgPool::connect(&platform_url).await?;
        let owner = owner_id(&platform).await?;
        let (goal_t, fact_handle, fact_t) = seed_goal_and_fact(&platform, owner).await?;
        let mut tx =
            migrate_fact(&platform, owner, fact_handle, fact_t, vec![goal_t], vec![]).await?;
        graph::validate(&mut tx)
            .await
            .expect("a live Goal is valid for memory.goal_refs");
        tx.rollback().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("live Goal graph validation");
}

#[tokio::test]
async fn graph_rejects_migrated_fact_goal_reference_to_fact() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let platform = PgPool::connect(&platform_url).await?;
        let owner = owner_id(&platform).await?;
        let (_goal_t, fact_handle, fact_t) = seed_goal_and_fact(&platform, owner).await?;
        let mut tx =
            migrate_fact(&platform, owner, fact_handle, fact_t, vec![fact_t], vec![]).await?;
        let error = graph::validate(&mut tx)
            .await
            .expect_err("goal_refs must not accept a Fact target");
        assert!(error.to_string().contains("provenance"), "{error}");
        tx.rollback().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("wrong-role graph validation");
}

#[tokio::test]
async fn goal_erase_follows_a_two_step_migration_chain() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let pool = PgPool::connect(&platform_url).await?;
        let owner = owner_id(&pool).await?;
        let a_handle = Uuid::now_v7();
        let a_t = Uuid::now_v7();
        let b_handle = Uuid::now_v7();
        let b_t = Uuid::now_v7();
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope','platform',true)")
            .execute(&mut *tx)
            .await?;
        for (handle, t, schema, request) in [
            (a_handle, a_t, "test/goal-v1", "chain-a"),
            (b_handle, b_t, "test/goal-v2", "chain-b"),
        ] {
            // Raw INSERT on purpose: Goals under hand-picked schema strings, the source and the two migrated targets of the chain.
            sqlx::query("INSERT INTO proxiima_core.goal_head(handle,schema_id,owner_id,t) VALUES($1,$2,$3,$4)")
                .bind(handle).bind(schema).bind(owner).bind(t)
                .execute(&mut *tx).await?;
            sqlx::query("INSERT INTO proxiima_core.goal(handle,t,owner_id,schema_id,title,state,request_id,\"by\") VALUES($1,$2,$3,$4,'chain','Active',$5,$3)")
                .bind(handle).bind(t).bind(owner).bind(schema).bind(request)
                .execute(&mut *tx).await?;
        }
        // Raw INSERT on purpose: the authority permits for a two-step migration chain, held for the transaction that migrates the Goal.
        sqlx::query("INSERT INTO proxiima_core.schema_evolution_authority(record_kind,source_id,target_id,source_schema,target_schema,source_handle,target_handle,record_owner,primary_target) VALUES ('goal',$1,$2,'test/goal-v1','test/goal-v2',$3,$4,$5,true),('goal',$2,$2,'test/goal-v2','test/goal-v3',$4,$4,$5,true)")
            .bind(a_t).bind(b_t).bind(a_handle).bind(b_handle).bind(owner)
            .execute(&mut *tx).await?;
        sqlx::query("UPDATE proxiima_core.goal_head SET schema_id='test/goal-v3' WHERE handle=$1")
            .bind(b_handle).execute(&mut *tx).await?;
        sqlx::query("UPDATE proxiima_core.goal SET schema_id='test/goal-v3' WHERE t=$1")
            .bind(b_t).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM proxiima_core.goal WHERE t=$1")
            .bind(a_t).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM proxiima_core.goal_head WHERE handle=$1")
            .bind(a_handle).execute(&mut *tx).await?;
        let witness: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.erased_pin_target WHERE t=$1")
            .bind(a_t).fetch_one(&mut *tx).await?;
        assert_eq!(witness, 0, "a source erased through a chained mapping has no witness");
        let current: String = sqlx::query_scalar("SELECT schema_id FROM proxiima_core.goal WHERE t=$1")
            .bind(b_t).fetch_one(&mut *tx).await?;
        assert_eq!(current, "test/goal-v3");
        sqlx::query("DELETE FROM proxiima_core.schema_evolution_authority WHERE xact=pg_current_xact_id()")
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok::<(), sqlx::Error>(())
    }.await;
    drop_db(&database).await.expect("drop test database");
    result.expect("Goal migration chain erase");
}

#[tokio::test]
async fn graph_accepts_migrated_fact_reference_to_older_abstraction() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let platform = PgPool::connect(&platform_url).await?;
        let owner = owner_id(&platform).await?;
        let ids = GraphSeedIds {
            fact_handle: Uuid::now_v7(),
            fact_t: Uuid::now_v7(),
            support_fact_handle: Uuid::now_v7(),
            support_fact_t: Uuid::now_v7(),
            old_abstraction_handle: Uuid::now_v7(),
            old_abstraction_t: Uuid::now_v7(),
        };
        seed_graph_memory(&platform, owner, &ids).await?;
        let (goal_t, fact_handle, fact_t) = seed_goal_and_fact(&platform, owner).await?;
        let mut tx = migrate_fact(
            &platform,
            owner,
            fact_handle,
            fact_t,
            vec![goal_t],
            vec![ids.old_abstraction_t],
        )
        .await?;
        graph::validate(&mut tx)
            .await
            .expect("a migrated Fact may reference an older Abstraction");
        tx.rollback().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("cross-layer reference graph validation");
}

#[tokio::test]
async fn graph_rejects_migrated_fact_reference_to_newer_memory() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let platform = PgPool::connect(&platform_url).await?;
        let owner = owner_id(&platform).await?;
        let ids = GraphSeedIds {
            fact_handle: Uuid::now_v7(),
            fact_t: Uuid::now_v7(),
            support_fact_handle: Uuid::now_v7(),
            support_fact_t: Uuid::now_v7(),
            old_abstraction_handle: Uuid::now_v7(),
            old_abstraction_t: Uuid::now_v7(),
        };
        seed_graph_memory(&platform, owner, &ids).await?;
        let mut tx = migrate_fact(
            &platform,
            owner,
            ids.fact_handle,
            ids.fact_t,
            vec![],
            vec![ids.support_fact_t],
        )
        .await?;
        let error = graph::validate(&mut tx)
            .await
            .expect_err("a Fact cannot reference a newer Memory");
        assert!(error.to_string().contains("provenance"), "{error}");
        tx.rollback().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("newer-memory reference graph validation");
}

#[tokio::test]
async fn graph_rejects_migrated_perspective_origin_to_fact() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let platform = PgPool::connect(&platform_url).await?;
        let owner = owner_id(&platform).await?;
        let (_, _, fact_t) = seed_goal_and_fact(&platform, owner).await?;
        let perspective_handle = Uuid::now_v7();
        let perspective_t = Uuid::now_v7();
        let content_id = Uuid::now_v7();
        let mut tx = platform.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             VALUES ($1, 'perspective', 'test/perspective-v1', $2, $3)",
        )
        .bind(perspective_handle)
        .bind(owner)
        .bind(perspective_t)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.content (content_id, owner_id, schema_id, content_hash)
             VALUES ($1, $2, 'test/perspective-v1', decode(repeat('04', 32), 'hex'))",
        )
        .bind(content_id)
        .bind(owner)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, refs, \"by\", content_id)
             VALUES ($1, $2, 'perspective', $3, 'test/perspective-v1', ARRAY[$4], $3, $5)",
        )
        .bind(perspective_handle)
        .bind(perspective_t)
        .bind(owner)
        .bind(fact_t)
        .bind(content_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.schema_evolution_authority
             (record_kind, source_id, target_id, source_schema, target_schema,
              source_handle, target_handle, record_owner, primary_target)
             VALUES ('memory', $1, $1, 'test/perspective-v1', 'test/perspective-v2', $2, $2, $3, true)",
        )
        .bind(perspective_t)
        .bind(perspective_handle)
        .bind(owner)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE proxiima_core.memory_head SET schema_id = 'test/perspective-v2' WHERE handle = $1")
            .bind(perspective_handle)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE proxiima_core.memory SET schema_id = 'test/perspective-v2', origins = refs, refs = '{}'
             WHERE t = $1",
        )
        .bind(perspective_t)
        .execute(&mut *tx)
        .await?;
        let error = graph::validate(&mut tx)
            .await
            .expect_err("a Perspective origin must target an Abstraction");
        assert!(error.to_string().contains("provenance"), "{error}");
        tx.rollback().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("Perspective origin graph validation");
}

/// One Fact row and its head under `schema`, pinning `reads`. The admin
/// connection stores it with triggers off: a row written before
/// `Proxiima.Goals.changeFactRead`, whose reads may name a goal-change Fact.
async fn seed_legacy_fact(
    database: &str,
    owner: Uuid,
    schema: &str,
    reads: Vec<Uuid>,
) -> Result<(Uuid, Uuid), sqlx::Error> {
    let (handle, t) = (Uuid::now_v7(), Uuid::now_v7());
    let admin = PgPool::connect(&proxiima_pg_testkit::db_url(database)).await?;
    let mut tx = admin.begin().await?;
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         VALUES ($1, 'fact', $2, $3, $4)",
    )
    .bind(handle)
    .bind(schema)
    .bind(owner)
    .bind(t)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory
         (handle, t, kind, owner_id, schema_id, occurred_at, reads, \"by\")
         VALUES ($1, $2, 'fact', $3, $4, now(), $5, $3)",
    )
    .bind(handle)
    .bind(t)
    .bind(owner)
    .bind(schema)
    .bind(reads)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    admin.close().await;
    Ok((handle, t))
}

/// Migrate `fact_t` in place to [`TARGET_SCHEMA`] with `update`, an `UPDATE`
/// of the row that binds the schema as `$1`, the row as `$2` and `anchor` as
/// `$3`, and run the deferred pin checks (alone) now.
async fn migrate_fact_pins(
    pool: &PgPool,
    owner: Uuid,
    fact_handle: Uuid,
    fact_t: Uuid,
    update: &'static str,
    anchor: Uuid,
) -> Result<(Transaction<'static, Postgres>, Result<(), sqlx::Error>), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.schema_evolution_authority
         (record_kind, source_id, target_id, source_schema, target_schema,
          source_handle, target_handle, record_owner, primary_target)
         VALUES ('memory', $1, $1, $2, $3, $4, $4, $5, true)",
    )
    .bind(fact_t)
    .bind(SOURCE_SCHEMA)
    .bind(TARGET_SCHEMA)
    .bind(fact_handle)
    .bind(owner)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE proxiima_core.memory_head SET schema_id = $1 WHERE handle = $2")
        .bind(TARGET_SCHEMA)
        .bind(fact_handle)
        .execute(&mut *tx)
        .await?;
    sqlx::query(update)
        .bind(TARGET_SCHEMA)
        .bind(fact_t)
        .bind(anchor)
        .execute(&mut *tx)
        .await?;
    let checked =
        sqlx::query("SET CONSTRAINTS proxiima_core.memory_pin_checks_on_update IMMEDIATE")
            .execute(&mut *tx)
            .await
            .map(drop);
    Ok((tx, checked))
}

/// `Proxiima.Goals.changeFactRead`: a migration stores no goal-change pin a
/// row did not hold. The original row keeps the read it held; a goal-change
/// read come back as a reference is refused by the pin checks, and so is a
/// goal-change Fact as the fork anchor of a Fact with no other pin, which the
/// graph check also refuses.
#[tokio::test]
async fn a_migration_stores_no_new_goal_change_pin() {
    let database = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&database)
        .await
        .expect("PG required for test");
    let result = async {
        let (_, platform_url) = split_role_urls(&database).await?;
        let platform = PgPool::connect(&platform_url).await?;
        let owner = owner_id(&platform).await?;
        let (_, change) =
            seed_legacy_fact(&database, owner, "core/goal-change-v1", Vec::new()).await?;
        let (handle, legacy) =
            seed_legacy_fact(&database, owner, SOURCE_SCHEMA, vec![change]).await?;
        // A Fact with no pin at all: its fork anchor is its only pin.
        let (plain_handle, plain) =
            seed_legacy_fact(&database, owner, SOURCE_SCHEMA, Vec::new()).await?;

        let (mut tx, kept) = migrate_fact_pins(
            &platform,
            owner,
            handle,
            legacy,
            "UPDATE proxiima_core.memory SET schema_id = $1, reads = reads
              WHERE t = $2 AND $3::uuid IS NOT NULL",
            change,
        )
        .await?;
        kept.expect("the original row keeps the read it held");
        graph::validate(&mut tx)
            .await
            .expect("the graph check admits the read the row held");
        tx.rollback().await?;

        let (tx, moved) = migrate_fact_pins(
            &platform,
            owner,
            handle,
            legacy,
            "UPDATE proxiima_core.memory SET schema_id = $1, refs = reads
              WHERE t = $2 AND $3::uuid IS NOT NULL",
            change,
        )
        .await?;
        let moved = moved.expect_err("a read does not come back as a reference");
        assert!(moved.to_string().contains("goal-change"), "{moved}");
        tx.rollback().await?;

        let (mut tx, anchored) = migrate_fact_pins(
            &platform,
            owner,
            plain_handle,
            plain,
            "UPDATE proxiima_core.memory SET schema_id = $1, forked_from = $3 WHERE t = $2",
            change,
        )
        .await?;
        let anchored = anchored.expect_err("a goal-change Fact is no fork anchor");
        assert!(anchored.to_string().contains("goal-change"), "{anchored}");
        tx.rollback().await?;

        // The graph check refuses the anchor on its own, before the deferred
        // pin checks run at commit.
        tx = platform.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.schema_evolution_authority
             (record_kind, source_id, target_id, source_schema, target_schema,
              source_handle, target_handle, record_owner, primary_target)
             VALUES ('memory', $1, $1, $2, $3, $4, $4, $5, true)",
        )
        .bind(plain)
        .bind(SOURCE_SCHEMA)
        .bind(TARGET_SCHEMA)
        .bind(plain_handle)
        .bind(owner)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE proxiima_core.memory_head SET schema_id = $1 WHERE handle = $2")
            .bind(TARGET_SCHEMA)
            .bind(plain_handle)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE proxiima_core.memory SET schema_id = $1, forked_from = $2 WHERE t = $3",
        )
        .bind(TARGET_SCHEMA)
        .bind(change)
        .bind(plain)
        .execute(&mut *tx)
        .await?;
        let error = graph::validate(&mut tx)
            .await
            .expect_err("a goal-change Fact is no fork anchor");
        assert!(error.to_string().contains("provenance"), "{error}");
        tx.rollback().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await;
    drop_db(&database).await.expect("drop test database");
    result.expect("migration goal-change pins");
}
