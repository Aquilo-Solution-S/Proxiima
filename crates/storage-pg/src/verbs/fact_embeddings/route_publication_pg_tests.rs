//! A purge or reconcile at a route revision against a host's publication of
//! a newer one (`Proxiima.Embeddings.exactRevision`), and the catch-ups
//! a write through a route naming no space records
//! (`Proxiima.Embeddings.catchUpOwed`).

use std::time::Duration;

use proxiima_core::embedding::EmbeddingDim;
use proxiima_core::{
    CatchUpCursor, EmbeddingCatchUps, EmbeddingReconcileScope, EmbeddingSpace, MemoryId,
    OpenWrites, OwnerId, OwnerReconcileOptions, StorageError, UserId, WriteSpaces,
};
use uuid::Uuid;

use crate::test_fixtures::{
    TestMemory, create_embedding, create_user, fresh_pg, wait_for_route_lock_waiter,
};

/// An Owner with one memory embedded in `space`.
async fn owner_with_a_vector_in(pg: &crate::PgStorage, space: &str) -> (OwnerId, MemoryId) {
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    create_user(pg.pool_for_tests(), owner.as_user())
        .await
        .unwrap();
    let memory = TestMemory::fact()
        .create(pg, owner)
        .await
        .unwrap()
        .memory_id;
    create_embedding(pg, owner, memory, space, 1).await.unwrap();
    (owner, memory)
}

/// Replays `Proxiima.Embeddings.exactRevision` at the router's answer of the
/// call's revision through a purge batch at revision 1 that keeps no space,
/// against the host's publication of revision 2, whose next space holds the
/// Owner's vector. With the minimum above, the publication took the route
/// revision lock first and holds it until it commits; the batch waits for
/// it, finds the minimum above its revision and deletes nothing
/// (`Proxiima.Embeddings.nothing_written_after_a_publication`). Otherwise the
/// batch comes first and deletes, and the publication raises the minimum
/// after it.
#[tokio::test]
async fn a_purge_deletes_only_before_a_newer_revision_is_published() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../../core/tests/ledger_vectors.json"))
            .expect("parse ledger vectors");
    for row in vectors["Proxiima.Embeddings.exactRevision"]
        .as_array()
        .expect("exactRevision vectors")
        .iter()
        .filter(|row| row["in"][0] == "at")
    {
        let (pg, _guard) = fresh_pg("purge_against_publication").await;
        let pool = pg.pool_for_tests().clone();
        let (owner, memory) = owner_with_a_vector_in(&pg, "next-model").await;
        let purge = || {
            let (pool, platform) = (pool.clone(), pg.platform_scope_for_host());
            async move {
                super::purge_embedding_spaces(&pool, &platform, &owner, &[], 100, Some(1)).await
            }
        };
        let minimum_above = row["in"][1].as_bool().expect("minimum above");
        let outcome = if minimum_above {
            let mut publication = pool.begin().await.unwrap();
            super::publish_embedding_route_revisions(&mut publication, &[(owner, 2)])
                .await
                .unwrap();
            let batch = tokio::spawn(purge());
            wait_for_route_lock_waiter(&pool, owner).await;
            publication.commit().await.unwrap();
            let purged = tokio::time::timeout(Duration::from_secs(10), batch)
                .await
                .expect("the batch finishes")
                .unwrap();
            assert!(
                matches!(purged, Err(StorageError::RouteRevisionStale(_))),
                "{purged:?}"
            );
            "routeMoved"
        } else {
            purge().await.expect("a batch at the current revision");
            let mut publication = pool.begin().await.unwrap();
            super::publish_embedding_route_revisions(&mut publication, &[(owner, 2)])
                .await
                .unwrap();
            publication.commit().await.unwrap();
            "acts"
        };
        assert_eq!(row["out"], outcome, "{row}");
        assert_eq!(
            vectors_of(&pool, memory).await,
            i64::from(minimum_above),
            "the batch deleted only before the publication: {row}"
        );
        assert_eq!(min_revision(&pool, owner).await, Some(2), "{row}");
    }
}

/// A reconcile across both spaces of a moving route is one transaction: one
/// at a revision a publication moved past writes nothing in either space,
/// one that skips an Owner whose open write holds its route revision lock
/// queues nothing, one that fails in the second space leaves nothing queued
/// in the first,
/// and one at the published revision queues the memory in both.
#[tokio::test]
async fn a_reconcile_across_two_spaces_writes_nothing_once_a_newer_revision_is_published() {
    let (pg, _guard) = fresh_pg("reconcile_against_publication").await;
    let pool = pg.pool_for_tests().clone();
    let platform = pg.platform_scope_for_host();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    create_user(&pool, owner.as_user()).await.unwrap();
    let memory = TestMemory::fact()
        .create(&pg, owner)
        .await
        .unwrap()
        .memory_id;
    let spaces = [
        EmbeddingSpace::new("current-model", EmbeddingDim::D768),
        EmbeddingSpace::new("next-model", EmbeddingDim::D768),
    ];
    let mut publication = pool.begin().await.unwrap();
    super::publish_embedding_route_revisions(&mut publication, &[(owner, 2)])
        .await
        .unwrap();
    publication.commit().await.unwrap();
    let reconcile = |revision, open_writes| {
        let (pool, platform, spaces) = (&pool, &platform, &spaces);
        async move {
            super::reconcile_owner_embeddings(
                pool,
                platform,
                OwnerReconcileOptions {
                    owner: &owner,
                    spaces,
                    scope: EmbeddingReconcileScope::MissingOnly,
                    limit: Some(10),
                    route_revision: Some(revision),
                    non_embeddable_schemas: &[],
                    open_writes,
                },
                60,
            )
            .await
        }
    };

    let moved = reconcile(1, OpenWrites::Wait).await;
    assert!(
        matches!(moved, Err(StorageError::RouteRevisionStale(_))),
        "{moved:?}"
    );
    assert_eq!(jobs_of(&pool, memory).await, 0, "nothing was queued");
    sqlx::raw_sql(
        "CREATE FUNCTION public.refuse_next_model_job() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'the second space fails'; END $$;
         CREATE TRIGGER refuse_next_model_job BEFORE INSERT ON proxiima_core.embedding_jobs
           FOR EACH ROW WHEN (NEW.model_id = 'next-model')
           EXECUTE FUNCTION public.refuse_next_model_job();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut writer = pool.begin().await.unwrap();
    super::hold_route_revision_tx(&mut writer, &owner)
        .await
        .unwrap();
    let skipped = reconcile(2, OpenWrites::Skip).await;
    assert!(
        matches!(skipped, Err(StorageError::Retryable(_))),
        "an open write keeps a skipping reconcile out: {skipped:?}"
    );
    writer.rollback().await.unwrap();
    assert_eq!(jobs_of(&pool, memory).await, 0, "nothing was queued");
    let failed = reconcile(2, OpenWrites::Wait).await;
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(
        jobs_of(&pool, memory).await,
        0,
        "the first space rolled back"
    );
    sqlx::raw_sql("DROP TRIGGER refuse_next_model_job ON proxiima_core.embedding_jobs")
        .execute(&pool)
        .await
        .unwrap();
    let queued = reconcile(2, OpenWrites::Wait)
        .await
        .expect("a reconcile at its revision");
    assert_eq!(queued.enqueued, 2, "{queued:?}");
    assert_eq!(jobs_of(&pool, memory).await, 2, "one job in each space");
}

/// Every write through a route naming no space records a catch-up, unrouted
/// or at a revision, unless the engine has no router; a settle clears the
/// ones it read, and one recorded after that read stays
/// (`Proxiima.Embeddings.a_write_recorded_since_keeps_the_catch_up`). A
/// traversal is bounded by the newest catch-up stored when it began, so one
/// recorded after it, past the bound, waits for the next.
#[tokio::test]
async fn a_settle_clears_only_the_catch_ups_it_read() {
    let (pg, _guard) = fresh_pg("catch_ups").await;
    let pool = pg.pool_for_tests().clone();
    let platform = pg.platform_scope_for_host();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    create_user(&pool, owner.as_user()).await.unwrap();
    let record = |spaces: WriteSpaces| {
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            super::admit_route_revision_tx(&mut tx, &owner, &spaces)
                .await
                .unwrap()
                .persist(&mut tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
    };
    let read = |cursor| {
        let (pool, platform) = (pool.clone(), platform.clone());
        async move {
            super::embedding_catch_ups(&pool, &platform, cursor, 10)
                .await
                .unwrap()
        }
    };

    record(WriteSpaces::unrouted(owner).without_router()).await;
    record(WriteSpaces::new(owner, Vec::new(), None).without_router()).await;
    assert_eq!(
        read(None).await,
        EmbeddingCatchUps::default(),
        "no router, no catch-up"
    );
    record(WriteSpaces::unrouted(owner)).await;
    record(WriteSpaces::new(owner, Vec::new(), Some(3))).await;
    let first = read(None).await;
    assert_eq!(first.owed.len(), 1, "{first:?}");
    assert_eq!(first.owed[0].owner, owner);
    assert_eq!(first.owed[0].writes.len(), 2, "both writes owe a catch-up");
    let until = first.until.expect("the traversal's bound");
    record(WriteSpaces::unrouted(owner)).await;
    let before = OwnerId::from(UserId::new(Uuid::nil()));
    let again = read(Some(CatchUpCursor {
        after: before,
        until,
    }))
    .await;
    assert_eq!(
        again.owed, first.owed,
        "a catch-up recorded since waits for the next traversal"
    );
    super::settle_embedding_catch_up(&pool, &platform, &first.owed[0])
        .await
        .unwrap();
    let left = read(None).await;
    assert_eq!(left.owed.len(), 1, "{left:?}");
    assert_eq!(
        left.owed[0].writes.len(),
        1,
        "the write recorded since stays"
    );
    let past = read(Some(CatchUpCursor {
        after: owner,
        until: left.until.expect("bound"),
    }))
    .await;
    assert!(
        past.owed.is_empty(),
        "a read after the last Owner finds none"
    );
}

async fn vectors_of(pool: &sqlx::PgPool, memory: MemoryId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embeddings WHERE entity_id = $1")
        .bind(memory.into_inner())
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn jobs_of(pool: &sqlx::PgPool, memory: MemoryId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embedding_jobs WHERE entity_id = $1")
        .bind(memory.into_inner())
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn min_revision(pool: &sqlx::PgPool, owner: OwnerId) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT min_revision FROM proxiima_core.embedding_route_revisions WHERE owner_id = $1",
    )
    .bind(owner.into_inner())
    .fetch_optional(pool)
    .await
    .unwrap()
    .flatten()
}
