//! A host's cap on what one space holds, whoever wrote it, enforced where the
//! write commits (`Proxiima.HolderCaps.holderCapRefuses`). These tests write
//! into a group's space by several writers, as a team does.

use std::sync::Arc;

use proxiima_core::{GroupId, OwnerId, Relation, StorageError, StorageRule, UserId};
use proxiima_pg_testkit::DbGuard;
use proxiima_storage_pg::access::owner_registry::ensure_owner_row;
use proxiima_storage_pg::test_fixtures::fresh_pg;
use proxiima_storage_pg::verbs::forget::MemoryColdStore;
use proxiima_storage_pg::{
    PgStorage, add_group_member, bootstrap_group_admin, commit_with_holder_caps, map_err,
    set_space_cap,
};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::holder_cap::{TestResult, platform_tx, wait_for_lock_waiters};

async fn fixture() -> (PgStorage, DbGuard) {
    let (pg, guard) = fresh_pg("space_cap").await;
    (pg.with_cold(Arc::new(MemoryColdStore)), guard)
}

async fn person(pg: &PgStorage) -> TestResult<OwnerId> {
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &owner).await?;
    Ok(owner)
}

/// A team: a group whose admin is the first of `members`, the rest editors.
async fn team(pg: &PgStorage, members: &[OwnerId]) -> TestResult<OwnerId> {
    let group = GroupId::new(Uuid::now_v7());
    let mut tx = platform_tx(pg).await?;
    bootstrap_group_admin(&mut tx, group, UserId::new(members[0].into_inner())).await?;
    for member in &members[1..] {
        add_group_member(&mut tx, group, *member, Relation::Editor).await?;
    }
    tx.commit().await?;
    Ok(OwnerId::from(group))
}

async fn cap(pg: &PgStorage, space: OwnerId, memories: Option<u64>) -> Result<(), StorageError> {
    set_space_cap(&pg.platform_scope_for_host(), space, memories).await
}

/// Raw INSERT on purpose: these tests name the writer of each series. One new
/// Fact series in `space` written by `writer`.
async fn insert_series(conn: &mut PgConnection, space: OwnerId, writer: Uuid) -> sqlx::Result<()> {
    let t = proxiima_core::new_memory_uuid(1);
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         VALUES ($1, 'fact', 'core/test-fact-v1', $2, $1)",
    )
    .bind(t)
    .bind(space.into_inner())
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, occurred_at, \"by\", via)
         VALUES ($1, $1, 'fact', $2, 'core/test-fact-v1', now(), $3, NULL)",
    )
    .bind(t)
    .bind(space.into_inner())
    .bind(writer)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `count` new series by `writer` in one transaction, committed as the engine
/// commits.
async fn write_batch(
    pg: &PgStorage,
    space: OwnerId,
    writer: OwnerId,
    count: usize,
) -> Result<(), StorageError> {
    let mut tx = pg.pool_for_tests().begin().await.map_err(map_err)?;
    for _ in 0..count {
        insert_series(&mut tx, space, writer.into_inner())
            .await
            .map_err(map_err)?;
    }
    commit_with_holder_caps(tx).await
}

/// The live memories `space` holds, counted from the rows.
async fn live(pg: &PgStorage, space: OwnerId) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.memory_head h
           JOIN proxiima_core.memory_including_forgotten m ON m.t = h.t
          WHERE h.owner_id = $1 AND m.forgotten_at IS NULL",
    )
    .bind(space.into_inner())
    .fetch_one(pg.pool_for_tests())
    .await?)
}

/// The rule a write was refused by. A space cap's refusal names neither the
/// space's count nor its cap, since its writer may not read the whole space.
fn refused(result: Result<(), StorageError>) -> StorageRule {
    match result {
        Err(StorageError::Refused { rule, detail }) => {
            if rule == StorageRule::SpaceCapMemories {
                assert!(
                    !detail.chars().any(|c| c.is_ascii_digit()),
                    "the refusal names a number: {detail}"
                );
            }
            rule
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn a_writer_waits_on_the_space_total_and_is_refused_once_the_first_commits() -> TestResult {
    let (pg, _guard) = fixture().await;
    let (a, b) = (person(&pg).await?, person(&pg).await?);
    let space = team(&pg, &[a, b]).await?;
    cap(&pg, space, Some(2)).await?;
    write_batch(&pg, space, a, 1).await?;

    // A counts its series and stays open, holding the space's total. B, a
    // different writer, must wait for it instead of counting beside it.
    let mut first = pg.pool_for_tests().begin().await?;
    insert_series(&mut first, space, a.into_inner()).await?;
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *first)
        .await?;
    let mut second = pg.pool_for_tests().begin().await?;
    insert_series(&mut second, space, b.into_inner()).await?;
    let second = tokio::spawn(commit_with_holder_caps(second));
    wait_for_lock_waiters(&pg, 1).await?;

    commit_with_holder_caps(first).await?;
    assert_eq!(refused(second.await?), StorageRule::SpaceCapMemories);
    assert_eq!(live(&pg, space).await?, 2);
    Ok(())
}

#[tokio::test]
async fn concurrent_writers_of_one_space_never_pass_its_cap() -> TestResult {
    let (pg, _guard) = fixture().await;
    let members = [person(&pg).await?, person(&pg).await?, person(&pg).await?];
    let space = team(&pg, &members).await?;
    // A writer with no role in the group counts against no holder, and still
    // against the space.
    let stranger = person(&pg).await?;
    cap(&pg, space, Some(10)).await?;

    let writes = (0..24).map(|i| {
        let pg = pg.clone();
        let writer = if i % 4 == 3 { stranger } else { members[i % 3] };
        tokio::spawn(async move { write_batch(&pg, space, writer, 1).await })
    });
    let mut committed = 0;
    for write in writes.collect::<Vec<_>>() {
        match write.await? {
            Ok(()) => committed += 1,
            refusal => assert_eq!(refused(refusal), StorageRule::SpaceCapMemories),
        }
    }
    assert_eq!(committed, 10);
    assert_eq!(live(&pg, space).await?, 10);
    Ok(())
}

#[tokio::test]
async fn concurrent_batches_are_counted_whole_and_never_overshoot() -> TestResult {
    let (pg, _guard) = fixture().await;
    let (a, b) = (person(&pg).await?, person(&pg).await?);
    let space = team(&pg, &[a, b]).await?;
    cap(&pg, space, Some(10)).await?;

    // Batches of three into a cap of ten: three fit, the fourth would end at
    // twelve and is refused whole, so the space stops at nine.
    let batches = (0..8).map(|i| {
        let pg = pg.clone();
        let writer = if i % 2 == 0 { a } else { b };
        tokio::spawn(async move { write_batch(&pg, space, writer, 3).await })
    });
    let mut committed = 0;
    for batch in batches.collect::<Vec<_>>() {
        match batch.await? {
            Ok(()) => committed += 1,
            refusal => assert_eq!(refused(refusal), StorageRule::SpaceCapMemories),
        }
    }
    assert_eq!(committed, 3);
    assert_eq!(live(&pg, space).await?, 9);
    Ok(())
}

#[tokio::test]
async fn a_batch_past_the_cap_is_refused_whole_and_one_up_to_it_commits() -> TestResult {
    let (pg, _guard) = fixture().await;
    let a = person(&pg).await?;
    let space = team(&pg, &[a]).await?;
    cap(&pg, space, Some(3)).await?;

    assert_eq!(
        refused(write_batch(&pg, space, a, 4).await),
        StorageRule::SpaceCapMemories
    );
    assert_eq!(live(&pg, space).await?, 0);
    write_batch(&pg, space, a, 3).await?;
    assert_eq!(live(&pg, space).await?, 3);
    assert_eq!(
        refused(write_batch(&pg, space, a, 1).await),
        StorageRule::SpaceCapMemories
    );
    Ok(())
}

#[tokio::test]
async fn none_leaves_a_space_uncapped_and_a_cap_binds_only_its_space() -> TestResult {
    let (pg, _guard) = fixture().await;
    let a = person(&pg).await?;
    let (capped, other) = (team(&pg, &[a]).await?, team(&pg, &[a]).await?);
    write_batch(&pg, capped, a, 3).await?;

    // A cap below what the space holds refuses only what raises it.
    cap(&pg, capped, Some(2)).await?;
    assert_eq!(
        refused(write_batch(&pg, capped, a, 1).await),
        StorageRule::SpaceCapMemories
    );
    write_batch(&pg, other, a, 5).await?;

    cap(&pg, capped, None).await?;
    write_batch(&pg, capped, a, 1).await?;
    assert_eq!(live(&pg, capped).await?, 4);
    // Lifting the store's last cap drops the counters.
    let totals: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.holder_space_count")
        .fetch_one(pg.pool_for_tests())
        .await?;
    assert_eq!(totals, 0);
    Ok(())
}

#[tokio::test]
async fn a_cap_needs_a_registered_space_and_a_value_the_store_holds() -> TestResult {
    let (pg, _guard) = fixture().await;
    let unregistered = OwnerId::from(GroupId::new(Uuid::now_v7()));
    assert!(matches!(
        cap(&pg, unregistered, Some(1)).await,
        Err(StorageError::Conflict(_))
    ));
    let a = person(&pg).await?;
    assert!(matches!(
        cap(&pg, a, Some(u64::MAX)).await,
        Err(StorageError::ConstraintViolation(_))
    ));
    Ok(())
}
