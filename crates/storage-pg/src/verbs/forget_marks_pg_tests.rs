//! `Proxiima.ForgetRestore.retainedOnForget` and `Proxiima.ForgetRestore.derivedDeleteOrder`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use proxiima_core::storage_ports::{FactIngestPort, MemoryAuthoringPort, OwnerWritePermit};
use proxiima_core::{ColdObjectStore, MemoryKind, OwnerId, StorageError, UserId};
use uuid::Uuid;

use crate::test_fixtures::{TestNote, create_embedding, fresh_pg};
use crate::verbs::forget::forget_pg_tests::draft;

/// Counts every call and refuses it: forget must not reach an object store.
#[derive(Default)]
struct CountingCold {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl ColdObjectStore for CountingCold {
    async fn delete(&self, _key: &str) -> Result<proxiima_core::PurgeDeleted, StorageError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(StorageError::Internal("forget called delete".into()))
    }

    fn store_id(&self) -> &proxiima_core::ObjectStoreId {
        static ID: std::sync::LazyLock<proxiima_core::ObjectStoreId> =
            std::sync::LazyLock::new(|| {
                proxiima_core::ObjectStoreId::parse("s3:aws/bucket").expect("test store id")
            });
        &ID
    }
}

/// `(memory rows, forgotten memory rows, agent notes)` for `t`, read as the
/// table owner, past every policy.
async fn stored(pool: &sqlx::PgPool, t: Uuid) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.memory WHERE t = $1),
                (SELECT count(*) FROM proxiima_core.memory WHERE t = $1 AND forgotten_at IS NOT NULL),
                (SELECT count(*) FROM proxiima_core.agent_note_v1 WHERE t = $1)",
    )
    .bind(t)
    .fetch_one(pool)
    .await
    .expect("stored")
}

async fn note_fact(pg: &crate::PgStorage, owner: OwnerId, body_bytes: usize) -> Uuid {
    TestNote::new("n", &"x".repeat(body_bytes))
        .tags(&["tag"])
        .create(pg, owner)
        .await
        .expect("note fact")
        .memory_id
        .into_inner()
}

#[tokio::test]
async fn a_fact_with_a_sidecar_row_over_64_kib_forgets() {
    let (pg, _db) = fresh_pg("forget_64k").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    let t = note_fact(&pg, owner, 70 * 1024).await;

    MemoryAuthoringPort::forget_memory(&pg, &permit, proxiima_core::MemoryId::new(t))
        .await
        .expect("a 70 KiB sidecar row forgets");

    assert_eq!(
        stored(pg.pool_for_tests(), t).await,
        (1, 1, 1),
        "the row and its sidecar stay, marked forgotten"
    );
}

#[tokio::test]
async fn forget_makes_no_object_store_call() {
    let (pg, _db) = fresh_pg("forget_no_cold").await;
    let cold = Arc::new(CountingCold::default());
    let pg = pg.with_cold(cold.clone());
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    let t = note_fact(&pg, owner, 16).await;

    MemoryAuthoringPort::forget_memory(&pg, &permit, proxiima_core::MemoryId::new(t))
        .await
        .expect("forget succeeds without an object store");

    assert_eq!(cold.calls.load(Ordering::SeqCst), 0, "no object-store call");
    assert_eq!(stored(pg.pool_for_tests(), t).await, (1, 1, 1));
}

#[tokio::test]
async fn forget_deletes_the_embeddings_and_keeps_the_row() {
    let (pg, _db) = fresh_pg("forget_embeddings").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    let pool = pg.pool_for_tests().clone();
    let t = pg
        .ingest_fact_atomic(&permit, &draft(None), None)
        .await
        .expect("fact")
        .memory_id
        .into_inner();
    sqlx::query("DELETE FROM proxiima_core.embedding_jobs WHERE entity_id = $1")
        .bind(t)
        .execute(&pool)
        .await
        .expect("clear jobs");
    create_embedding(&pg, owner, proxiima_core::MemoryId::new(t), "test-embed", 1)
        .await
        .expect("embedding and head");

    MemoryAuthoringPort::forget_memory(&pg, &permit, proxiima_core::MemoryId::new(t))
        .await
        .expect("forget");

    let (vectors, heads): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.embeddings WHERE entity_id = $1),
                (SELECT count(*) FROM proxiima_core.embedding_heads WHERE entity_id = $1)",
    )
    .bind(t)
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(
        (vectors, heads),
        (0, 0),
        "semantic search has nothing to find"
    );
    let (rows, forgotten, _) = stored(&pool, t).await;
    assert_eq!((rows, forgotten), (1, 1), "the row stays, marked forgotten");
}

#[tokio::test]
async fn forgetting_the_series_head_makes_the_previous_version_head() {
    let (pg, _db) = fresh_pg("forget_head").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    let first = pg
        .ingest_fact_atomic(&permit, &draft(None), None)
        .await
        .expect("first");
    let mut later = draft(None);
    later.handle = Some(first.handle);
    let second = pg
        .ingest_fact_atomic(&permit, &later, None)
        .await
        .expect("second");

    MemoryAuthoringPort::forget_memory(&pg, &permit, second.memory_id)
        .await
        .expect("forget head");

    let head: Uuid =
        sqlx::query_scalar("SELECT t FROM proxiima_core.memory_head WHERE handle = $1")
            .bind(first.handle)
            .fetch_one(pg.pool_for_tests())
            .await
            .expect("head");
    assert_eq!(head, first.memory_id.into_inner());
    let (rows, forgotten, _) = stored(pg.pool_for_tests(), second.memory_id.into_inner()).await;
    assert_eq!(
        (rows, forgotten),
        (1, 1),
        "the forgotten head stays as a row"
    );
}

/// `forgotten_at` of `t`, read past every policy.
async fn forgotten_at(pool: &sqlx::PgPool, t: Uuid) -> Option<time::OffsetDateTime> {
    sqlx::query_scalar("SELECT forgotten_at FROM proxiima_core.memory WHERE t = $1")
        .bind(t)
        .fetch_one(pool)
        .await
        .expect("forgotten_at")
}

/// A host's forget on its own transaction takes every step the forget verb
/// takes, skips what it cannot forget, and leaves the commit to the host.
#[tokio::test]
async fn a_host_forget_on_its_transaction_forgets_as_the_verb_does() {
    let (pg, _db) = fresh_pg("forget_host_connection").await;
    let pool = pg.pool_for_tests().clone();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    let first = pg
        .ingest_fact_atomic(&permit, &draft(None), None)
        .await
        .expect("first");
    let mut later = draft(None);
    later.handle = Some(first.handle);
    let head = pg
        .ingest_fact_atomic(&permit, &later, None)
        .await
        .expect("head")
        .memory_id
        .into_inner();
    sqlx::query("DELETE FROM proxiima_core.embedding_jobs WHERE entity_id = $1")
        .bind(head)
        .execute(&pool)
        .await
        .expect("clear jobs");
    create_embedding(
        &pg,
        owner,
        proxiima_core::MemoryId::new(head),
        "test-embed",
        1,
    )
    .await
    .expect("embedding and head");
    let earlier = pg
        .ingest_fact_atomic(&permit, &draft(None), None)
        .await
        .expect("earlier")
        .memory_id;
    MemoryAuthoringPort::forget_memory(&pg, &permit, earlier)
        .await
        .expect("forget earlier");
    let earlier = earlier.into_inner();
    let earlier_at = forgotten_at(&pool, earlier).await;
    let stranger = OwnerId::from(UserId::new(Uuid::now_v7()));
    let foreign = pg
        .ingest_fact_atomic(
            &OwnerWritePermit::new_for_tests(stranger, MemoryKind::Fact),
            &draft(None),
            None,
        )
        .await
        .expect("foreign")
        .memory_id
        .into_inner();
    let absent = Uuid::now_v7();

    let forget = pg.memory_forget_for_host();
    let mut tx = pool.begin().await.expect("begin");
    let forgotten = forget
        .forget_memories_on_connection(&mut tx, owner, &[absent, foreign, earlier, head, head])
        .await
        .expect("host forget");
    assert_eq!(
        forgotten,
        vec![head],
        "only the live memory the owner holds is forgotten, once"
    );
    assert_eq!(
        forgotten_at(&pool, head).await,
        None,
        "the forget has not committed the caller's transaction"
    );
    tx.commit().await.expect("commit");

    assert!(forgotten_at(&pool, head).await.is_some());
    assert_eq!(
        forgotten_at(&pool, earlier).await,
        earlier_at,
        "a forgotten memory keeps when it was forgotten"
    );
    assert_eq!(forgotten_at(&pool, foreign).await, None);
    let (vectors, heads): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.embeddings WHERE entity_id = $1),
                (SELECT count(*) FROM proxiima_core.embedding_heads WHERE entity_id = $1)",
    )
    .bind(head)
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!((vectors, heads), (0, 0), "its derived rows are deleted");
    let series_head: Uuid =
        sqlx::query_scalar("SELECT t FROM proxiima_core.memory_head WHERE handle = $1")
            .bind(first.handle)
            .fetch_one(&pool)
            .await
            .expect("series head");
    assert_eq!(series_head, first.memory_id.into_inner());
}
