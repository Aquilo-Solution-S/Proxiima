//! A purge batch against the other deleters of an Owner's embedding rows,
//! which wait for it at the Owner's route revision lock.

use std::time::Duration;

use proxiima_core::storage_ports::OwnerWritePermit;
use proxiima_core::{MemoryId, MemoryKind, OwnerId, UserId};
use uuid::Uuid;

use crate::test_fixtures::{
    TestMemory, create_embedding, create_user, fresh_pg, wait_for_lock_waiters,
    wait_for_route_lock_waiter,
};

/// A one-shot forget and a purge batch both delete a memory's head and
/// vectors, in orders no statement fixes, so they serialize at the route
/// revision lock. The memory's embedding job is complete: no job row orders
/// them. Below, a reader holds the head while the forget waits on it, then
/// the batch arrives. Without the route lock the batch deletes the vector,
/// waits on the head behind the forget, and the forget, once it has the head,
/// waits on the vector: a deadlock.
#[tokio::test]
async fn a_one_shot_forget_and_a_purge_batch_serialize_without_a_job_row() {
    let (pg, _guard) = fresh_pg("forget_purge_route").await;
    let pool = pg.pool_for_tests().clone();
    let platform = pg.platform_scope_for_host();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    create_user(&pool, owner.as_user()).await.unwrap();
    let memory = TestMemory::fact()
        .create(&pg, owner)
        .await
        .unwrap()
        .memory_id;
    let version = create_embedding(&pg, owner, memory, "retired", 1)
        .await
        .unwrap();
    assert!(version > 0, "the memory has a head and a vector");

    let mut reader = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM proxiima_core.embedding_heads WHERE entity_id = $1 FOR UPDATE")
        .bind(memory.into_inner())
        .execute(&mut *reader)
        .await
        .unwrap();

    let forget_pg = pg.clone();
    let forget = tokio::spawn(async move {
        let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
        let tx = forget_pg.owner_maintenance_transaction(&permit).await?;
        crate::verbs::forget::forget_memory_oneshot_in_transaction(
            tx,
            forget_pg.sidecars(),
            forget_pg.surfaces(),
            memory.into_inner(),
            &crate::verbs::forget::Reach::of(&permit),
        )
        .await
    });
    wait_for_lock_waiters(&pool, 1).await;
    let (purge_pool, purge_platform) = (pool.clone(), platform.clone());
    let purge = tokio::spawn(async move {
        super::purge_embedding_spaces(&purge_pool, &purge_platform, &owner, &[], 100, None).await
    });
    wait_for_lock_waiters(&pool, 2).await;
    reader.rollback().await.unwrap();

    tokio::time::timeout(Duration::from_secs(10), forget)
        .await
        .expect("the forget finishes")
        .unwrap()
        .expect("the forget serializes with the batch");
    tokio::time::timeout(Duration::from_secs(10), purge)
        .await
        .expect("the batch finishes")
        .unwrap()
        .expect("the batch serializes with the forget");
    assert_eq!(embedding_rows(&pool, memory).await, (0, 0));
}

/// The orphan sweep deletes jobs, heads and vectors in one statement whose
/// deletes PostgreSQL orders as it likes, so it waits at the route revision
/// lock of each Owner it sweeps while a purge batch holds it.
#[tokio::test]
async fn the_orphan_sweep_waits_for_a_purge_batch_at_the_route_lock() {
    let (pg, _guard) = fresh_pg("orphan_sweep_purge_route").await;
    let pool = pg.pool_for_tests().clone();
    let platform = pg.platform_scope_for_host();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    create_user(&pool, owner.as_user()).await.unwrap();
    let orphan = MemoryId::new(Uuid::now_v7());
    // Raw INSERT on purpose: a head whose memory is gone, which no write
    // path leaves behind on purpose.
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_heads
             (entity_id, model_id, dim, embedding_version, owner_id)
         VALUES ($1, 'retired', 1024, 1, $2)",
    )
    .bind(orphan.into_inner())
    .bind(owner.into_inner())
    .execute(&pool)
    .await
    .unwrap();

    // A purge batch's first lock, held as the batch holds it.
    let mut batch = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT pg_advisory_xact_lock(
                    hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0))",
    )
    .bind(owner.into_inner())
    .execute(&mut *batch)
    .await
    .unwrap();

    let (sweep_pool, sweep_platform) = (pool.clone(), platform.clone());
    let sweep = tokio::spawn(async move {
        super::sweep_orphan_embedding_rows(&sweep_pool, &sweep_platform).await
    });
    wait_for_route_lock_waiter(&pool, owner).await;
    batch.rollback().await.unwrap();

    let swept = tokio::time::timeout(Duration::from_secs(10), sweep)
        .await
        .expect("the sweep finishes")
        .unwrap()
        .expect("the sweep runs once the batch ends");
    assert_eq!(swept.heads_deleted, 1);
    assert_eq!(embedding_rows(&pool, orphan).await, (0, 0));
}

/// `memory`'s heads and vectors.
async fn embedding_rows(pool: &sqlx::PgPool, memory: MemoryId) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.embedding_heads WHERE entity_id = $1),
                (SELECT count(*) FROM proxiima_core.embeddings WHERE entity_id = $1)",
    )
    .bind(memory.into_inner())
    .fetch_one(pool)
    .await
    .unwrap()
}
