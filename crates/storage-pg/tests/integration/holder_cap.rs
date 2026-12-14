//! A host's caps on what one holder holds, enforced where the write commits.
//! These tests write in people's own spaces, where every memory counts against
//! that person; `holder_attribution` covers groups.

use std::sync::Arc;
use std::time::Duration;

use proxiima_core::owner_inverse::{EraseAuthorization, OwnerEraseTarget, OwnerSurfaces};
use proxiima_core::storage_ports::{
    MemoryAuthoringPort, OwnerInversePort, OwnerTransferPort, OwnerWritePermit,
};
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::{
    AuthPath, AuthzContext, Engine, EntityId, GroupId, MemoryKind, OwnerId, Relation, Role,
    SpiiceRegistry, StorageError, StorageRule, UserId, WriteSpaces,
};
use proxiima_pg_testkit::DbGuard;
use proxiima_storage_pg::access::owner_registry::ensure_owner_row;
use proxiima_storage_pg::test_fixtures::{TestMemory, add_member, create_group, fresh_pg};
use proxiima_storage_pg::verbs::forget::{MemoryColdStore, erase_memory, erase_memory_series};
use proxiima_storage_pg::{
    HolderCap, HolderHoldings, PgHostStateEraseContext, PgStorage, commit_with_holder_caps,
    core_pg_sidecars, holder_holdings, map_err, set_holder_cap,
};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

type StorageResult = Result<(), StorageError>;
/// A transaction under the platform scope, as the platform's own code begins
/// one.
pub(crate) async fn platform_tx(
    pg: &PgStorage,
) -> Result<Transaction<'static, Postgres>, StorageError> {
    pg.platform_scope_for_host().begin().await
}

/// `set_holder_cap`, as the platform's own code calls it: a transaction of its
/// own.
async fn set_cap(pg: &PgStorage, owner: OwnerId, cap: HolderCap) -> Result<(), StorageError> {
    set_holder_cap(&pg.platform_scope_for_host(), owner, cap).await
}

/// The SQL function inside the caller's platform transaction, as a host that
/// sets a cap among its own writes calls it.
async fn set_cap_in(
    tx: &mut Transaction<'_, Postgres>,
    owner: OwnerId,
    cap: HolderCap,
) -> Result<(), StorageError> {
    sqlx::query("SELECT proxiima_core.set_holder_cap($1, $2, $3)")
        .bind(owner.into_inner())
        .bind(cap.memories.map(u64::cast_signed))
        .bind(cap.cited_bytes.map(u64::cast_signed))
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    Ok(())
}

pub(crate) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn fixture() -> (PgStorage, DbGuard) {
    let (pg, guard) = fresh_pg("holder_cap").await;
    (pg.with_cold(Arc::new(MemoryColdStore)), guard)
}

async fn owner_with_cap(pg: &PgStorage, cap: HolderCap) -> TestResult<OwnerId> {
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &owner).await?;
    set_cap(pg, owner, cap).await?;
    Ok(owner)
}

pub(crate) async fn held(pg: &PgStorage, owner: OwnerId) -> TestResult<HolderHoldings> {
    let rows = holder_holdings(&pg.platform_scope_for_host(), &[owner]).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, owner);
    Ok(rows[0].1)
}

fn surfaces() -> OwnerSurfaces {
    OwnerSurfaces::for_registry(&SpiiceRegistry::new().freeze_or_panic_for_tests())
}

fn refused_rule(error: &StorageError) -> &StorageRule {
    match error {
        StorageError::Refused { rule, .. } => rule,
        other => panic!("expected a core storage rule, got {other:?}"),
    }
}

/// Raw INSERT on purpose: the transaction stays open across the commit-time
/// check, which the write path cannot do. One new Fact series for `owner`.
async fn insert_open_fact(conn: &mut PgConnection, owner: OwnerId) -> sqlx::Result<Uuid> {
    let t = proxiima_core::new_memory_uuid(1);
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         VALUES ($1, 'fact', 'core/test-fact-v1', $2, $1)",
    )
    .bind(t)
    .bind(owner.into_inner())
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, occurred_at, \"by\", via)
         VALUES ($1, $1, 'fact', $2, 'core/test-fact-v1', now(),
                 '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
    )
    .bind(t)
    .bind(owner.into_inner())
    .execute(&mut *conn)
    .await?;
    Ok(t)
}

/// A completed upload of `bytes` for `owner`, and the blob it completed.
pub(crate) async fn completed_upload(
    pg: &PgStorage,
    owner: OwnerId,
    bytes: i64,
) -> sqlx::Result<Uuid> {
    // Raw INSERT: no write path for blob_uploads reachable here (no object store).
    let pool = pg.pool_for_tests();
    ensure_owner_row(&mut *pool.acquire().await?, &owner)
        .await
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
    let blob_id: Uuid = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
         VALUES ($1, 'core/uploaded-blob-v1', sha256($2::text::bytea)) RETURNING blob_id",
    )
    .bind(owner.into_inner())
    .bind(Uuid::now_v7().to_string())
    .fetch_one(pool)
    .await?;
    let upload_id: Uuid = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob_uploads
             (owner_id, bucket, object_store, object_key, filename, mime,
              expected_byte_len, status, blob_id, sha256, content_hash,
              expires_at, completed_at)
         SELECT $1, 'bucket', 's3:aws/bucket', 'placeholder', 'f.bin',
                'application/octet-stream', $3, 'completed', $2, content_hash, content_hash,
                now() + interval '1 day', now()
           FROM proxiima_core.blob WHERE blob_id = $2
         RETURNING upload_id",
    )
    .bind(owner.into_inner())
    .bind(blob_id)
    .bind(bytes)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "UPDATE proxiima_core.blob_uploads
            SET object_key = 'objects/' || upload_id::text WHERE upload_id = $1",
    )
    .bind(upload_id)
    .execute(pool)
    .await?;
    Ok(blob_id)
}

#[tokio::test]
async fn two_writers_at_one_below_the_cap_leave_the_owner_at_it() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: Some(3),
            cited_bytes: None,
        },
    )
    .await?;
    TestMemory::fact().create(&pg, owner).await?;
    TestMemory::fact().create(&pg, owner).await?;

    // Writer A passes its commit-time check and stays open, holding the cap
    // row's lock. Writer B's check must wait for it instead of counting
    // beside it.
    let mut a = pg.pool_for_tests().begin().await?;
    insert_open_fact(&mut a, owner).await?;
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *a)
        .await?;
    let mut b = pg.pool_for_tests().begin().await?;
    insert_open_fact(&mut b, owner).await?;
    let b_commit = tokio::spawn(commit_with_holder_caps(b));

    // Wait for the event: B's backend parked on A's row lock.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pg.pool_for_tests())
        .await?;
        if waiting == 1 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "B never waited on A");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    commit_with_holder_caps(a).await?;
    let error = b_commit
        .await?
        .expect_err("the second writer is over the cap once the first committed");
    assert_eq!(refused_rule(&error), &StorageRule::HolderCapMemories);
    assert_eq!(held(&pg, owner).await?.memories, 3);
    Ok(())
}

#[tokio::test]
async fn a_forget_makes_room_and_a_new_version_adds_nothing() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: Some(2),
            cited_bytes: None,
        },
    )
    .await?;
    let first = TestMemory::fact().create(&pg, owner).await?;
    let second = TestMemory::fact().create(&pg, owner).await?;

    let refused = TestMemory::fact()
        .create(&pg, owner)
        .await
        .expect_err("a third series is over the cap");
    assert_eq!(refused_rule(&refused), &StorageRule::HolderCapMemories);

    TestMemory::fact()
        .handle(first.handle)
        .create(&pg, owner)
        .await?;
    assert_eq!(
        held(&pg, owner).await?.memories,
        2,
        "a version adds nothing"
    );

    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    MemoryAuthoringPort::forget_memory(&pg, &permit, second.memory_id).await?;
    assert_eq!(held(&pg, owner).await?.memories, 1);
    TestMemory::fact().create(&pg, owner).await?;
    assert_eq!(held(&pg, owner).await?.memories, 2);
    Ok(())
}

#[tokio::test]
async fn a_memory_citing_bytes_past_the_cap_is_refused() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: None,
            cited_bytes: Some(100),
        },
    )
    .await?;
    let small = completed_upload(&pg, owner, 60).await?;
    let large = completed_upload(&pg, owner, 60).await?;
    // The same blob cited again by the same writer is one blob's bytes.
    for _ in 0..2 {
        let mut tx = pg.pool_for_tests().begin().await?;
        let handle = insert_open_fact(&mut tx, owner).await?;
        append_version(&mut tx, owner, handle, Some(small)).await?;
        commit_with_holder_caps(tx).await?;
    }
    assert_eq!(held(&pg, owner).await?.cited_bytes, 60);

    let refused = TestMemory::fact()
        .blob(large)
        .create(&pg, owner)
        .await
        .expect_err("120 cited bytes are over a cap of 100");
    assert_eq!(refused_rule(&refused), &StorageRule::HolderCapCitedBytes);
    assert_eq!(held(&pg, owner).await?.cited_bytes, 60);

    // A new version of a series cannot swap in a larger citation past the cap.
    let series = TestMemory::fact().create(&pg, owner).await?;
    let version = TestMemory::fact()
        .handle(series.handle)
        .blob(large)
        .create(&pg, owner)
        .await
        .expect_err("the version's blob is over the cap");
    assert_eq!(refused_rule(&version), &StorageRule::HolderCapCitedBytes);
    Ok(())
}

#[tokio::test]
async fn no_cap_refuses_nothing_and_a_lifted_cap_stops_refusing() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    for _ in 0..3 {
        TestMemory::fact().create(&pg, owner).await?;
    }
    assert_eq!(held(&pg, owner).await?.memories, 3);

    set_cap(
        &pg,
        owner,
        HolderCap {
            memories: Some(3),
            cited_bytes: None,
        },
    )
    .await?;
    TestMemory::fact()
        .create(&pg, owner)
        .await
        .expect_err("the cap is reached");
    set_cap(&pg, owner, HolderCap::default()).await?;
    TestMemory::fact().create(&pg, owner).await?;
    assert_eq!(held(&pg, owner).await?.memories, 4);
    Ok(())
}

#[tokio::test]
async fn holdings_answer_both_counts_charging_a_blob_to_each_writer() -> TestResult {
    let (pg, _guard) = fixture().await;
    let busy = OwnerId::from(UserId::new(Uuid::now_v7()));
    let idle = OwnerId::from(UserId::new(Uuid::now_v7()));
    let upload = completed_upload(&pg, busy, 40).await?;
    TestMemory::fact().blob(upload).create(&pg, busy).await?;
    TestMemory::fact().blob(upload).create(&pg, busy).await?;
    TestMemory::fact().create(&pg, busy).await?;

    let mut rows = holder_holdings(&pg.platform_scope_for_host(), &[busy, idle]).await?;
    rows.sort_by_key(|(owner, _)| owner.into_inner());
    let mut expected = vec![
        (
            busy,
            HolderHoldings {
                memories: 3,
                cited_bytes: 80,
            },
        ),
        (
            idle,
            HolderHoldings {
                memories: 0,
                cited_bytes: 0,
            },
        ),
    ];
    expected.sort_by_key(|(owner, _)| owner.into_inner());
    assert_eq!(rows, expected);
    Ok(())
}

/// The counters `holder_held` reads for `owner`.
pub(crate) async fn counters(pg: &PgStorage, owner: OwnerId) -> TestResult<HolderHoldings> {
    let (memories, cited_bytes): (i64, String) =
        sqlx::query_as("SELECT memories, cited_bytes::text FROM proxiima_core.holder_held($1)")
            .bind(owner.into_inner())
            .fetch_one(pg.pool_for_tests())
            .await?;
    Ok(HolderHoldings {
        memories: u64::try_from(memories)?,
        cited_bytes: cited_bytes.parse()?,
    })
}

/// The maintained counters are what a full recount says.
pub(crate) async fn assert_counters_equal_recount(
    pg: &PgStorage,
    owners: &[OwnerId],
    after: &str,
) -> TestResult {
    for owner in owners {
        assert_eq!(
            counters(pg, *owner).await?,
            held(pg, *owner).await?,
            "counters differ from a recount after {after}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn the_counters_follow_every_path_that_changes_what_an_owner_holds() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let other = OwnerId::from(UserId::new(Uuid::now_v7()));
    let big = HolderCap {
        memories: Some(1000),
        cited_bytes: Some(1 << 30),
    };
    let blob_a = completed_upload(&pg, owner, 60).await?;
    let blob_b = completed_upload(&pg, owner, 70).await?;
    let a1 = TestMemory::fact().blob(blob_a).create(&pg, owner).await?;
    TestMemory::fact().blob(blob_a).create(&pg, owner).await?;
    TestMemory::fact().blob(blob_b).create(&pg, owner).await?;
    TestMemory::fact().create(&pg, owner).await?;

    // The first setting counts what the owner holds already.
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &other).await?;
    set_cap(&pg, owner, big).await?;
    set_cap(&pg, other, big).await?;
    assert_eq!(
        counters(&pg, owner).await?,
        HolderHoldings {
            memories: 4,
            cited_bytes: 190
        }
    );
    assert_counters_equal_recount(&pg, &[owner, other], "the first setting").await?;

    // A new series, and a new version that cites another blob.
    let b2 = TestMemory::fact().blob(blob_b).create(&pg, owner).await?;
    assert_counters_equal_recount(&pg, &[owner, other], "a new series").await?;
    let blob_c = completed_upload(&pg, owner, 5).await?;
    TestMemory::fact()
        .handle(a1.handle)
        .blob(blob_c)
        .create(&pg, owner)
        .await?;
    assert_counters_equal_recount(&pg, &[owner, other], "a version citing another blob").await?;

    // Forget, restore.
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    MemoryAuthoringPort::forget_memory(&pg, &permit, b2.memory_id).await?;
    assert_counters_equal_recount(&pg, &[owner, other], "a forget").await?;
    MemoryAuthoringPort::restore_memory(&pg, &permit, b2.memory_id, &WriteSpaces::declined())
        .await?;
    assert_counters_equal_recount(&pg, &[owner, other], "a restore").await?;

    // A series moves to another owner through the transfer verb, with the
    // blob and the upload it cites.
    let blob_t = completed_upload(&pg, owner, 25).await?;
    let moving = TestMemory::fact().blob(blob_t).create(&pg, owner).await?;
    assert_counters_equal_recount(&pg, &[owner, other], "a series citing a new blob").await?;
    let moved = pg
        .transfer_to_owner(
            &OwnerWritePermit::transfer_for_tests(owner, MemoryKind::Fact, other),
            EntityId::Memory(moving.memory_id),
            other,
            &surfaces(),
            &WriteSpaces::declined(),
        )
        .await?;
    assert!(moved);
    assert_counters_equal_recount(&pg, &[owner, other], "a transfer").await?;
    assert_eq!(
        counters(&pg, other).await?,
        HolderHoldings {
            memories: 1,
            cited_bytes: 25
        }
    );
    Ok(())
}

#[tokio::test]
async fn an_owner_over_a_lowered_cap_can_forget_but_not_add() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let first = TestMemory::fact().create(&pg, owner).await?;
    TestMemory::fact().create(&pg, owner).await?;
    TestMemory::fact().create(&pg, owner).await?;
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &owner).await?;
    set_cap(
        &pg,
        owner,
        HolderCap {
            memories: Some(1),
            cited_bytes: None,
        },
    )
    .await?;

    let refused = TestMemory::fact()
        .create(&pg, owner)
        .await
        .expect_err("a write that raises the holdings past the cap");
    assert_eq!(refused_rule(&refused), &StorageRule::HolderCapMemories);
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    MemoryAuthoringPort::forget_memory(&pg, &permit, first.memory_id).await?;
    assert_eq!(held(&pg, owner).await?.memories, 2);
    Ok(())
}

#[tokio::test]
async fn erases_that_delete_uploads_refund_what_was_charged() -> TestResult {
    let (pg, _guard) = fixture().await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &owner).await?;
    set_cap(
        &pg,
        owner,
        HolderCap {
            memories: Some(100),
            cited_bytes: Some(1 << 30),
        },
    )
    .await?;
    let shared = completed_upload(&pg, owner, 60).await?;
    let single = completed_upload(&pg, owner, 40).await?;
    let first = TestMemory::fact().blob(shared).create(&pg, owner).await?;
    let second = TestMemory::fact().blob(shared).create(&pg, owner).await?;
    TestMemory::fact().blob(single).create(&pg, owner).await?;
    assert_eq!(
        counters(&pg, owner).await?,
        HolderHoldings {
            memories: 3,
            cited_bytes: 160
        }
    );

    // The series erase takes the blob and its upload with the last citation.
    let mut tx = pg.pool_for_tests().begin().await?;
    erase_memory_series(
        &mut tx,
        &core_pg_sidecars(),
        &PgHostStateEraseContext::for_surfaces_for_tests(surfaces())?,
        &owner,
        &[first.memory_id.into_inner(), second.memory_id.into_inner()],
    )
    .await?;
    commit_with_holder_caps(tx).await?;
    let uploads: i64 =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.blob_uploads WHERE blob_id = $1")
            .bind(shared)
            .fetch_one(pg.pool_for_tests())
            .await?;
    assert_eq!(uploads, 0, "the erase deleted the upload");
    assert_eq!(
        counters(&pg, owner).await?,
        HolderHoldings {
            memories: 1,
            cited_bytes: 40
        },
        "the recorded charge is refunded though the upload is gone"
    );

    // The owner erase takes the rest; the cap row stays, counting nothing.
    pg.erase_personal_owner(
        &EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
            user_id: user,
            drop_event_id: "owner-cap-erase".into(),
        }),
        user,
        &surfaces(),
    )
    .await?;
    assert_eq!(
        counters(&pg, owner).await?,
        HolderHoldings {
            memories: 0,
            cited_bytes: 0
        }
    );
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM proxiima_core.holder_series)
              + (SELECT count(*) FROM proxiima_core.holder_blob)",
    )
    .fetch_one(pg.pool_for_tests())
    .await?;
    assert_eq!(left, 0);
    Ok(())
}

/// A staged upload of `bytes` for a blob a memory can cite before the upload
/// completes, as the engine's upload path leaves it. Returns the blob and the
/// upload.
async fn staged_upload(pg: &PgStorage, owner: OwnerId, bytes: i64) -> TestResult<(Uuid, Uuid)> {
    // Raw INSERT: no write path for blob_uploads reachable here (no object store).
    let pool = pg.pool_for_tests();
    ensure_owner_row(&mut *pool.acquire().await?, &owner).await?;
    let hash: Vec<u8> = sqlx::query_scalar("SELECT sha256($1::text::bytea)")
        .bind(Uuid::now_v7().to_string())
        .fetch_one(pool)
        .await?;
    let blob_id: Uuid = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
         VALUES ($1, 'core/uploaded-blob-v1', $2) RETURNING blob_id",
    )
    .bind(owner.into_inner())
    .bind(&hash)
    .fetch_one(pool)
    .await?;
    let upload_id: Uuid = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob_uploads
             (owner_id, bucket, object_store, object_key, filename, mime,
              expected_byte_len, status, content_hash, expires_at)
         VALUES ($1, 'bucket', 's3:aws/bucket', 'staged', 'f.bin',
                 'application/octet-stream', $2, 'pending', $3, now() + interval '1 day')
         RETURNING upload_id",
    )
    .bind(owner.into_inner())
    .bind(bytes)
    .bind(&hash)
    .fetch_one(pool)
    .await?;
    Ok((blob_id, upload_id))
}

#[tokio::test]
async fn a_blob_is_sized_when_cited_and_a_later_completion_changes_nothing() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: None,
            cited_bytes: Some(100),
        },
    )
    .await?;
    let (cited, upload) = staged_upload(&pg, owner, 80).await?;
    TestMemory::fact().blob(cited).create(&pg, owner).await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 80);

    sqlx::query(
        "UPDATE proxiima_core.blob_uploads
            SET status = 'completed', blob_id = $2, completed_at = now() WHERE upload_id = $1",
    )
    .bind(upload)
    .bind(cited)
    .execute(pg.pool_for_tests())
    .await?;
    assert_eq!(
        counters(&pg, owner).await?.cited_bytes,
        80,
        "completion adds nothing"
    );
    assert_counters_equal_recount(&pg, &[owner], "an upload completing").await?;

    // A staged upload counts at its citation.
    let (second, _) = staged_upload(&pg, owner, 30).await?;
    let refused = TestMemory::fact()
        .blob(second)
        .create(&pg, owner)
        .await
        .expect_err("80 and 30 bytes are over a cap of 100");
    assert_eq!(refused_rule(&refused), &StorageRule::HolderCapCitedBytes);
    Ok(())
}

#[tokio::test]
async fn writers_citing_one_blob_are_each_charged_and_leave_both_counters_at_a_recount()
-> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: Some(100),
            cited_bytes: Some(1 << 30),
        },
    )
    .await?;
    let blob = completed_upload(&pg, owner, 70).await?;
    let (a, b) = tokio::join!(
        TestMemory::fact().blob(blob).create(&pg, owner),
        TestMemory::fact().blob(blob).create(&pg, owner),
    );
    a?;
    b?;
    assert_eq!(
        counters(&pg, owner).await?,
        HolderHoldings {
            memories: 2,
            cited_bytes: 140
        },
        "each writer is charged the blob"
    );
    assert_counters_equal_recount(&pg, &[owner], "two writers citing one blob").await?;
    Ok(())
}

#[tokio::test]
async fn a_first_cap_waits_for_a_write_in_flight_and_counts_it() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    TestMemory::fact().create(&pg, owner).await?;
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &owner).await?;

    // The writer's commit-time check has run and found no cap; its lock holds.
    let mut writer = pg.pool_for_tests().begin().await?;
    insert_open_fact(&mut writer, owner).await?;
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *writer)
        .await?;
    let setter_pg = pg.clone();
    let setter = tokio::spawn(async move {
        let mut tx = platform_tx(&setter_pg)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        set_cap_in(
            &mut tx,
            owner,
            HolderCap {
                memories: Some(10),
                cited_bytes: None,
            },
        )
        .await
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        tx.commit().await
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pg.pool_for_tests())
        .await?;
        if waiting == 1 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the cap never waited");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    commit_with_holder_caps(writer).await?;
    setter.await??;
    assert_eq!(counters(&pg, owner).await?.memories, 2);
    assert_counters_equal_recount(&pg, &[owner], "a first cap beside a write").await?;
    Ok(())
}

#[tokio::test]
async fn a_unit_that_shrinks_the_holdings_passes_above_a_lowered_cap() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let mut handles = Vec::new();
    for _ in 0..4 {
        handles.push(TestMemory::fact().create(&pg, owner).await?.handle);
    }
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &owner).await?;
    set_cap(
        &pg,
        owner,
        HolderCap {
            memories: Some(1),
            cited_bytes: None,
        },
    )
    .await?;

    // One series added, two forgotten: 3 held, under the 4 it started with.
    // Raw UPDATE on purpose: the unit's writes must share one transaction.
    let mut unit = pg.pool_for_tests().begin().await?;
    insert_open_fact(&mut unit, owner).await?;
    for handle in &handles[..2] {
        sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE handle = $1")
            .bind(handle)
            .execute(&mut *unit)
            .await?;
    }
    commit_with_holder_caps(unit).await?;
    assert_eq!(counters(&pg, owner).await?.memories, 3);

    // The same unit with nothing forgotten raises the holdings and is refused.
    let mut growing = pg.pool_for_tests().begin().await?;
    insert_open_fact(&mut growing, owner).await?;
    let refused = commit_with_holder_caps(growing)
        .await
        .expect_err("over the lowered cap");
    assert_eq!(refused_rule(&refused), &StorageRule::HolderCapMemories);
    Ok(())
}

/// A series whose first version cites a `bytes` blob and whose head version
/// cites nothing, written before any cap, so that dropping the head promotes
/// the larger citation.
async fn series_with_older_citation(
    pg: &PgStorage,
    owner: OwnerId,
    bytes: i64,
) -> TestResult<(Uuid, proxiima_core::MemoryId)> {
    let blob = completed_upload(pg, owner, bytes).await?;
    let first = TestMemory::fact().blob(blob).create(pg, owner).await?;
    let head = TestMemory::fact()
        .handle(first.handle)
        .create(pg, owner)
        .await?;
    Ok((first.handle, head.memory_id))
}

#[tokio::test]
async fn a_forget_or_an_erase_is_never_refused_by_a_cap() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let (_, forgotten_head) = series_with_older_citation(&pg, owner, 10).await?;
    let (_, erased_head) = series_with_older_citation(&pg, owner, 10).await?;
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &owner).await?;
    set_cap(
        &pg,
        owner,
        HolderCap {
            memories: None,
            cited_bytes: Some(5),
        },
    )
    .await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 0);

    // The forget promotes the older version and its 10 bytes, past the cap.
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    MemoryAuthoringPort::forget_memory(&pg, &permit, forgotten_head).await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 10);
    assert_counters_equal_recount(&pg, &[owner], "a forget promoting a citation").await?;

    // So does the erase of one admission.
    let mut tx = pg.pool_for_tests().begin().await?;
    erase_memory(
        &mut tx,
        &core_pg_sidecars(),
        &PgHostStateEraseContext::for_surfaces_for_tests(surfaces())?,
        &owner,
        erased_head.into_inner(),
    )
    .await?;
    commit_with_holder_caps(tx).await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 20);
    assert_counters_equal_recount(&pg, &[owner], "an erase promoting a citation").await?;
    Ok(())
}

/// A second blob row naming the same schema and content as `like`, with its
/// own completed upload of `bytes`, as the append-only guard allows a memory
/// to be repointed at.
async fn blob_like(pg: &PgStorage, like: Uuid, bytes: i64) -> TestResult<Uuid> {
    // Raw INSERT: no write path for blob_uploads reachable here (no object store).
    let pool = pg.pool_for_tests();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    ensure_owner_row(&mut *pool.acquire().await?, &owner).await?;
    let blob_id: Uuid = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
         SELECT $1, schema_id, content_hash FROM proxiima_core.blob WHERE blob_id = $2
         RETURNING blob_id",
    )
    .bind(owner.into_inner())
    .bind(like)
    .fetch_one(pool)
    .await?;
    let upload_id: Uuid = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob_uploads
             (owner_id, bucket, object_store, object_key, filename, mime,
              expected_byte_len, status, blob_id, sha256, content_hash,
              expires_at, completed_at)
         SELECT $1, 'bucket', 's3:aws/bucket', 'placeholder', 'f.bin',
                'application/octet-stream', $3, 'completed', $2, content_hash, content_hash,
                now() + interval '1 day', now()
           FROM proxiima_core.blob WHERE blob_id = $2
         RETURNING upload_id",
    )
    .bind(owner.into_inner())
    .bind(blob_id)
    .bind(bytes)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "UPDATE proxiima_core.blob_uploads
            SET object_key = 'objects/' || upload_id::text WHERE upload_id = $1",
    )
    .bind(upload_id)
    .execute(pool)
    .await?;
    Ok(blob_id)
}

#[tokio::test]
async fn a_repointed_citation_reconciles_and_is_checked() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: None,
            cited_bytes: Some(50),
        },
    )
    .await?;
    let original = completed_upload(&pg, owner, 10).await?;
    let large = blob_like(&pg, original, 90).await?;
    let small = blob_like(&pg, original, 20).await?;
    let cited = TestMemory::fact().blob(original).create(&pg, owner).await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 10);

    let repoint = async |blob: Uuid| -> StorageResult {
        let mut tx = pg.pool_for_tests().begin().await.map_err(map_err)?;
        sqlx::query("UPDATE proxiima_core.memory SET blob_id = $2 WHERE t = $1")
            .bind(cited.memory_id.into_inner())
            .bind(blob)
            .execute(&mut *tx)
            .await
            .map_err(map_err)?;
        commit_with_holder_caps(tx).await
    };
    let refused = repoint(large)
        .await
        .expect_err("90 bytes are over a cap of 50");
    assert_eq!(refused_rule(&refused), &StorageRule::HolderCapCitedBytes);
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 10);

    repoint(small).await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 20);
    assert_counters_equal_recount(&pg, &[owner], "a repointed citation").await?;
    Ok(())
}

#[tokio::test]
async fn a_blob_of_another_schema_is_not_sized_by_an_uploads_hash() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: None,
            cited_bytes: Some(1000),
        },
    )
    .await?;
    let (uploaded, _) = staged_upload(&pg, owner, 80).await?;
    // Raw INSERT: a blob of another schema naming the staged upload's content.
    let custom: Uuid = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
         SELECT owner_id, 'core/test-blob-v1', content_hash
           FROM proxiima_core.blob WHERE blob_id = $1
         RETURNING blob_id",
    )
    .bind(uploaded)
    .fetch_one(pg.pool_for_tests())
    .await?;
    TestMemory::fact().blob(custom).create(&pg, owner).await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 0);
    TestMemory::fact().blob(uploaded).create(&pg, owner).await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 80);
    Ok(())
}

/// Append a version of `handle` that cites `blob`, in `tx`. Raw statements on
/// purpose: a unit's writes must share one open transaction.
async fn append_version(
    tx: &mut PgConnection,
    owner: OwnerId,
    handle: Uuid,
    blob: Option<Uuid>,
) -> sqlx::Result<()> {
    let t: Uuid = sqlx::query_scalar("SELECT uuidv7()")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("UPDATE proxiima_core.memory_head SET t = $2 WHERE handle = $1")
        .bind(handle)
        .bind(t)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, occurred_at, \"by\", via, blob_id)
         VALUES ($1, $2, 'fact', $3, 'core/test-fact-v1', now(),
                 '00000000-0000-0000-0000-000000000509'::uuid, NULL, $4)",
    )
    .bind(handle)
    .bind(t)
    .bind(owner.into_inner())
    .bind(blob)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// One transaction: `from` stops citing `blob` and `to` starts, writing the
/// two new versions in the given order. The blob's upload is gone before the
/// commit, so a charge made again would find no size.
async fn move_citation(
    pg: &PgStorage,
    owner: OwnerId,
    blob: Uuid,
    from: Uuid,
    to: Uuid,
    from_first: bool,
) -> TestResult {
    let mut tx = pg.pool_for_tests().begin().await?;
    sqlx::query("DELETE FROM proxiima_core.blob_uploads WHERE blob_id = $1")
        .bind(blob)
        .execute(&mut *tx)
        .await?;
    let moves = if from_first {
        [(from, None), (to, Some(blob))]
    } else {
        [(to, Some(blob)), (from, None)]
    };
    for (handle, cites) in moves {
        append_version(&mut tx, owner, handle, cites).await?;
    }
    commit_with_holder_caps(tx).await?;
    Ok(())
}

#[tokio::test]
async fn moving_a_blobs_last_citation_keeps_its_charge_in_either_order() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: None,
            cited_bytes: Some(1 << 30),
        },
    )
    .await?;
    for from_first in [true, false] {
        let blob = completed_upload(&pg, owner, 60).await?;
        let before = counters(&pg, owner).await?;
        let (from, to) = {
            let mut tx = pg.pool_for_tests().begin().await?;
            let from = insert_open_fact(&mut tx, owner).await?;
            append_version(&mut tx, owner, from, Some(blob)).await?;
            let to = insert_open_fact(&mut tx, owner).await?;
            commit_with_holder_caps(tx).await?;
            (from, to)
        };
        move_citation(&pg, owner, blob, from, to, from_first).await?;
        assert_eq!(
            counters(&pg, owner).await?,
            HolderHoldings {
                memories: before.memories + 2,
                cited_bytes: before.cited_bytes + 60
            },
            "from first: {from_first}"
        );
        let charged: i64 = sqlx::query_scalar(
            "SELECT bytes_charged::bigint FROM proxiima_core.holder_blob WHERE blob_id = $1",
        )
        .bind(blob)
        .fetch_one(pg.pool_for_tests())
        .await?;
        assert_eq!(charged, 60, "from first: {from_first}");
    }
    Ok(())
}

#[tokio::test]
async fn a_memory_write_needs_read_committed_with_or_without_a_cap() -> TestResult {
    let (pg, _guard) = fixture().await;
    let uncapped = OwnerId::from(UserId::new(Uuid::now_v7()));
    let capped = owner_with_cap(
        &pg,
        HolderCap {
            memories: Some(10),
            cited_bytes: None,
        },
    )
    .await?;
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &uncapped).await?;
    drop(conn);
    for owner in [uncapped, capped] {
        let mut tx = pg
            .pool_for_tests()
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ")
            .await?;
        insert_open_fact(&mut tx, owner).await?;
        let refused = commit_with_holder_caps(tx)
            .await
            .expect_err("a repeatable-read writer");
        assert_eq!(refused_rule(&refused), &StorageRule::ReadCommittedRequired);
    }
    Ok(())
}

#[tokio::test]
async fn a_forget_in_a_unit_that_also_adds_is_checked_against_the_final_holdings() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let (handle, _) = series_with_older_citation(&pg, owner, 10).await?;
    let extra = completed_upload(&pg, owner, 10).await?;
    let conn = pg.pool_for_tests().acquire().await?;
    set_cap(
        &pg,
        owner,
        HolderCap {
            memories: None,
            cited_bytes: Some(15),
        },
    )
    .await?;
    drop(conn);
    // The series' head cites nothing: its older version's 10 bytes are not held.
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 0);
    let older: Uuid = sqlx::query_scalar(
        "SELECT t FROM proxiima_core.memory WHERE handle = $1 ORDER BY t LIMIT 1",
    )
    .bind(handle)
    .fetch_one(pg.pool_for_tests())
    .await?;

    // The forget promotes the older version (+10) and a new series cites 10
    // more: 20 bytes, over the cap and above the 0 the unit started from,
    // whichever of the two writes comes first.
    for forget_first in [true, false] {
        let mut tx = pg.pool_for_tests().begin().await?;
        let forget = async |tx: &mut PgConnection| -> sqlx::Result<()> {
            sqlx::query(
                "UPDATE proxiima_core.memory SET forgotten_at = now()
                  WHERE handle = $1 AND t <> $2 AND forgotten_at IS NULL",
            )
            .bind(handle)
            .bind(older)
            .execute(&mut *tx)
            .await?;
            sqlx::query("UPDATE proxiima_core.memory_head SET t = $2 WHERE handle = $1")
                .bind(handle)
                .bind(older)
                .execute(&mut *tx)
                .await?;
            Ok(())
        };
        let add = async |tx: &mut PgConnection| -> sqlx::Result<()> {
            let fresh = proxiima_core::new_memory_uuid(1);
            sqlx::query(
                "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
                 VALUES ($1, 'fact', 'core/test-fact-v1', $2, $1)",
            )
            .bind(fresh)
            .bind(owner.into_inner())
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO proxiima_core.memory
                     (handle, t, kind, owner_id, schema_id, occurred_at, \"by\", via, blob_id)
                 VALUES ($1, $1, 'fact', $2, 'core/test-fact-v1', now(),
                         '00000000-0000-0000-0000-000000000509'::uuid, NULL, $3)",
            )
            .bind(fresh)
            .bind(owner.into_inner())
            .bind(extra)
            .execute(&mut *tx)
            .await?;
            Ok(())
        };
        if forget_first {
            forget(&mut tx).await?;
            add(&mut tx).await?;
        } else {
            add(&mut tx).await?;
            forget(&mut tx).await?;
        }
        let refused = commit_with_holder_caps(tx)
            .await
            .expect_err("20 bytes are over a cap of 15");
        assert_eq!(
            refused_rule(&refused),
            &StorageRule::HolderCapCitedBytes,
            "forget first: {forget_first}"
        );
        assert_eq!(counters(&pg, owner).await?.cited_bytes, 0);
    }
    Ok(())
}

#[tokio::test]
async fn a_reconcile_that_waited_reads_what_committed_meanwhile() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let original = completed_upload(&pg, owner, 10).await?;
    let large = blob_like(&pg, original, 90).await?;
    let series = TestMemory::fact().blob(original).create(&pg, owner).await?;
    let conn = pg.pool_for_tests().acquire().await?;
    set_cap(
        &pg,
        owner,
        HolderCap {
            memories: None,
            cited_bytes: Some(100),
        },
    )
    .await?;
    drop(conn);

    // A repoints the head's citation at the 90-byte blob and holds the series.
    let mut a = pg.pool_for_tests().begin().await?;
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *a)
        .await?;
    sqlx::query("UPDATE proxiima_core.memory SET blob_id = $2 WHERE t = $1")
        .bind(series.memory_id.into_inner())
        .bind(large)
        .execute(&mut *a)
        .await?;
    // B appends a version that cites nothing, and waits for A on the series.
    let pool = pg.pool_for_tests().clone();
    let handle = series.handle;
    let b_commit = tokio::spawn(async move {
        let mut b = pool.begin().await.map_err(map_err)?;
        append_version(&mut b, owner, handle, None)
            .await
            .map_err(map_err)?;
        commit_with_holder_caps(b).await
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pg.pool_for_tests())
        .await?;
        if waiting == 1 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "B never waited on A");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    commit_with_holder_caps(a).await?;
    b_commit.await??;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 0);
    assert_counters_equal_recount(&pg, &[owner], "a reconcile that waited").await?;
    Ok(())
}

#[tokio::test]
async fn an_erase_fails_on_a_cap_being_set_before_it_does_anything() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: Some(10),
            cited_bytes: None,
        },
    )
    .await?;
    let member = TestMemory::fact().create(&pg, owner).await?;

    let mut setter = platform_tx(&pg).await?;
    set_cap_in(
        &mut setter,
        owner,
        HolderCap {
            memories: Some(5),
            cited_bytes: None,
        },
    )
    .await?;

    let mut tx = pg.pool_for_tests().begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '300ms'")
        .execute(&mut *tx)
        .await?;
    let refused = erase_memory_series(
        &mut tx,
        &core_pg_sidecars(),
        &PgHostStateEraseContext::for_surfaces_for_tests(surfaces())?,
        &owner,
        &[member.memory_id.into_inner()],
    )
    .await
    .expect_err("the erase waits for the cap being set");
    assert!(
        matches!(refused, StorageError::Retryable(_)),
        "a lock timeout is retryable: {refused:?}"
    );
    drop(tx);
    setter.commit().await?;
    assert_eq!(counters(&pg, owner).await?.memories, 1);
    Ok(())
}

#[tokio::test]
async fn a_first_cap_beside_the_transactions_own_writes_starts_from_what_it_counted() -> TestResult
{
    let (pg, _guard) = fixture().await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let first = TestMemory::fact().create(&pg, owner).await?;
    TestMemory::fact().create(&pg, owner).await?;
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &owner).await?;
    drop(conn);

    // A new version changes no count; the cap of one is below the two held,
    // and the unit leaves them as they were.
    let mut tx = platform_tx(&pg).await?;
    append_version(&mut tx, owner, first.handle, None).await?;
    set_cap_in(
        &mut tx,
        owner,
        HolderCap {
            memories: Some(1),
            cited_bytes: None,
        },
    )
    .await?;
    commit_with_holder_caps(tx).await?;
    assert_eq!(counters(&pg, owner).await?.memories, 2);
    Ok(())
}

#[tokio::test]
async fn a_repointed_head_reconciles_its_series() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let (handle, _) = series_with_older_citation(&pg, owner, 10).await?;
    let conn = pg.pool_for_tests().acquire().await?;
    set_cap(
        &pg,
        owner,
        HolderCap {
            memories: None,
            cited_bytes: Some(100),
        },
    )
    .await?;
    drop(conn);
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 0);
    // Raw UPDATE on purpose: a trusted connection repointing the head alone.
    sqlx::query(
        "UPDATE proxiima_core.memory_head SET t =
             (SELECT t FROM proxiima_core.memory WHERE handle = $1 ORDER BY t LIMIT 1) WHERE handle = $1",
    )
    .bind(handle)
    .execute(pg.pool_for_tests())
    .await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 10);
    assert_counters_equal_recount(&pg, &[owner], "a repointed head").await?;
    Ok(())
}

#[tokio::test]
async fn lifting_both_caps_drops_the_owners_accounting() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: Some(5),
            cited_bytes: Some(100),
        },
    )
    .await?;
    let blob = completed_upload(&pg, owner, 10).await?;
    TestMemory::fact().blob(blob).create(&pg, owner).await?;
    let conn = pg.pool_for_tests().acquire().await?;
    set_cap(&pg, owner, HolderCap::default()).await?;
    drop(conn);
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM proxiima_core.holder_cap WHERE holder_id = $1)
              + (SELECT count(*) FROM proxiima_core.holder_series WHERE space_id = $1)
              + (SELECT count(*) FROM proxiima_core.holder_blob WHERE space_id = $1)",
    )
    .bind(owner.into_inner())
    .fetch_one(pg.pool_for_tests())
    .await?;
    assert_eq!(rows, 0);
    // Uncapped: nothing refuses it, and what it holds is still counted.
    for _ in 0..6 {
        TestMemory::fact().create(&pg, owner).await?;
    }
    assert_eq!(held(&pg, owner).await?.memories, 7);
    Ok(())
}

#[tokio::test]
async fn a_first_cap_is_checked_after_every_change_of_the_transaction() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &owner).await?;
    drop(conn);

    // One series, the cap of one, that series forgotten, and two new series:
    // the seed counts one, the forget lowers it to zero, the new series raise
    // it to two.
    let mut tx = platform_tx(&pg).await?;
    let first = insert_open_fact(&mut tx, owner).await?;
    set_cap_in(
        &mut tx,
        owner,
        HolderCap {
            memories: Some(1),
            cited_bytes: None,
        },
    )
    .await?;
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE handle = $1")
        .bind(first)
        .execute(&mut *tx)
        .await?;
    insert_open_fact(&mut tx, owner).await?;
    insert_open_fact(&mut tx, owner).await?;
    let refused = commit_with_holder_caps(tx)
        .await
        .expect_err("two live series are over a cap of one");
    assert_eq!(refused_rule(&refused), &StorageRule::HolderCapMemories);
    Ok(())
}

#[tokio::test]
async fn a_first_cap_after_a_series_moved_to_its_owner_settles_the_old_owners_accounting()
-> TestResult {
    let (pg, _guard) = fixture().await;
    let from = owner_with_cap(
        &pg,
        HolderCap {
            memories: Some(10),
            cited_bytes: None,
        },
    )
    .await?;
    let to = OwnerId::from(UserId::new(Uuid::now_v7()));
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &to).await?;
    drop(conn);
    let moved = TestMemory::fact().create(&pg, from).await?;

    // Raw UPDATEs on purpose: a trusted connection's move, and the first cap
    // of the new owner, before the commit-time reconcile of the old one ran.
    let mut tx = platform_tx(&pg).await?;
    for update in [
        "UPDATE proxiima_core.memory SET owner_id = $2 WHERE handle = $1",
        "UPDATE proxiima_core.memory_head SET owner_id = $2 WHERE handle = $1",
    ] {
        sqlx::query(update)
            .bind(moved.handle)
            .bind(to.into_inner())
            .execute(&mut *tx)
            .await?;
    }
    set_cap_in(
        &mut tx,
        to,
        HolderCap {
            memories: Some(10),
            cited_bytes: None,
        },
    )
    .await?;
    commit_with_holder_caps(tx).await?;
    assert_eq!(counters(&pg, from).await?.memories, 0);
    assert_eq!(counters(&pg, to).await?.memories, 1);
    assert_counters_equal_recount(&pg, &[from, to], "a first cap after a move").await?;
    Ok(())
}

/// Wait for the event that `count` backends of this database wait on a lock.
pub(crate) async fn wait_for_lock_waiters(pg: &PgStorage, count: i64) -> TestResult {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pg.pool_for_tests())
        .await?;
        if waiting == count {
            return Ok(());
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{count} waiters never showed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Move `handle`'s series to `to`, by the two raw updates a trusted
/// connection makes.
async fn move_series(conn: &mut PgConnection, handle: Uuid, to: OwnerId) -> sqlx::Result<()> {
    for update in [
        "UPDATE proxiima_core.memory SET owner_id = $2 WHERE handle = $1",
        "UPDATE proxiima_core.memory_head SET owner_id = $2 WHERE handle = $1",
    ] {
        sqlx::query(update)
            .bind(handle)
            .bind(to.into_inner())
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

async fn registered_owner(pg: &PgStorage) -> TestResult<OwnerId> {
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &owner).await?;
    Ok(owner)
}

fn bytes_cap(bytes: u64) -> HolderCap {
    HolderCap {
        memories: None,
        cited_bytes: Some(bytes),
    }
}

#[tokio::test]
async fn a_first_cap_does_not_refuse_a_unit_whose_final_holdings_fit() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = registered_owner(&pg).await?;
    let y_blob = completed_upload(&pg, owner, 80).await?;
    let x_blob = completed_upload(&pg, owner, 70).await?;
    let y = TestMemory::fact().blob(y_blob).create(&pg, owner).await?;

    // X arrives, the cap is set at 80 over the 80 bytes Y cites, X then cites
    // 70 and Y is forgotten: the unit ends at 70.
    let mut tx = platform_tx(&pg).await?;
    let x = insert_open_fact(&mut tx, owner).await?;
    set_cap_in(&mut tx, owner, bytes_cap(80)).await?;
    append_version(&mut tx, owner, x, Some(x_blob)).await?;
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE handle = $1")
        .bind(y.handle)
        .execute(&mut *tx)
        .await?;
    commit_with_holder_caps(tx).await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 70);
    Ok(())
}

#[tokio::test]
async fn an_addition_after_a_move_and_a_first_cap_still_counts_against_the_source() -> TestResult {
    let (pg, _guard) = fixture().await;
    let source = owner_with_cap(&pg, bytes_cap(50)).await?;
    let target = registered_owner(&pg).await?;
    let small = completed_upload(&pg, source, 10).await?;
    let mid = blob_like(&pg, small, 20).await?;
    let large = blob_like(&pg, small, 100).await?;
    let x = TestMemory::fact().blob(small).create(&pg, source).await?;
    let other = TestMemory::fact().create(&pg, source).await?;

    // Repoint X, move the other series away, set the target's first cap, then
    // X cites 100 bytes: the source ends at 100 over its 50.
    let mut tx = platform_tx(&pg).await?;
    sqlx::query("UPDATE proxiima_core.memory SET blob_id = $2 WHERE t = $1")
        .bind(x.memory_id.into_inner())
        .bind(mid)
        .execute(&mut *tx)
        .await?;
    move_series(&mut tx, other.handle, target).await?;
    set_cap_in(&mut tx, target, bytes_cap(1000)).await?;
    append_version(&mut tx, source, x.handle, Some(large)).await?;
    let refused = commit_with_holder_caps(tx)
        .await
        .expect_err("100 bytes are over a cap of 50");
    assert_eq!(refused_rule(&refused), &StorageRule::HolderCapCitedBytes);
    Ok(())
}

#[tokio::test]
async fn a_charge_ends_with_the_last_citation_across_a_move_and_a_first_cap() -> TestResult {
    let (pg, _guard) = fixture().await;
    let source = owner_with_cap(&pg, bytes_cap(1000)).await?;
    let target = registered_owner(&pg).await?;
    let blob = completed_upload(&pg, source, 40).await?;
    let x = TestMemory::fact().blob(blob).create(&pg, source).await?;
    let y = TestMemory::fact().blob(blob).create(&pg, source).await?;

    let mut tx = platform_tx(&pg).await?;
    move_series(&mut tx, x.handle, target).await?;
    set_cap_in(&mut tx, target, bytes_cap(1000)).await?;
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE handle = $1")
        .bind(y.handle)
        .execute(&mut *tx)
        .await?;
    commit_with_holder_caps(tx).await?;
    assert_eq!(counters(&pg, source).await?.cited_bytes, 0);
    assert_eq!(counters(&pg, target).await?.cited_bytes, 40);
    assert_counters_equal_recount(&pg, &[source, target], "a move and a first cap").await?;
    Ok(())
}

#[tokio::test]
async fn a_cap_set_again_starts_a_new_baseline() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = registered_owner(&pg).await?;
    let one = HolderCap {
        memories: Some(1),
        cited_bytes: None,
    };
    let mut tx = platform_tx(&pg).await?;
    let a = insert_open_fact(&mut tx, owner).await?;
    let b = insert_open_fact(&mut tx, owner).await?;
    set_cap_in(&mut tx, owner, one).await?;
    for handle in [a, b] {
        sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE handle = $1")
            .bind(handle)
            .execute(&mut *tx)
            .await?;
    }
    set_cap_in(&mut tx, owner, HolderCap::default()).await?;
    set_cap_in(&mut tx, owner, one).await?;
    insert_open_fact(&mut tx, owner).await?;
    insert_open_fact(&mut tx, owner).await?;
    let refused = commit_with_holder_caps(tx)
        .await
        .expect_err("two live series are over a cap of one");
    assert_eq!(refused_rule(&refused), &StorageRule::HolderCapMemories);
    Ok(())
}

#[tokio::test]
async fn a_cap_waits_for_a_writer_that_has_reconciled() -> TestResult {
    let (pg, _guard) = fixture().await;
    let source = owner_with_cap(
        &pg,
        HolderCap {
            memories: Some(100),
            cited_bytes: None,
        },
    )
    .await?;
    let target = registered_owner(&pg).await?;
    let first = TestMemory::fact().create(&pg, source).await?;
    let second = TestMemory::fact().create(&pg, source).await?;

    // The writer has reconciled, so it holds the cap regime shared.
    let mut writer = pg.pool_for_tests().begin().await?;
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *writer)
        .await?;
    insert_open_fact(&mut writer, source).await?;

    // The setter moved a series to the target and sets its first cap: it
    // waits for the regime while it holds nothing the writer needs.
    let setter_pg = pg.clone();
    let moved = first.handle;
    let setter = tokio::spawn(async move {
        let mut tx = platform_tx(&setter_pg)
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        move_series(&mut tx, moved, target).await?;
        set_cap_in(&mut tx, target, bytes_cap(1000))
            .await
            .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
        tx.commit().await
    });
    wait_for_lock_waiters(&pg, 1).await?;

    // The writer now moves a series to the target, which takes the target's
    // shared lock: no deadlock, and it commits.
    move_series(&mut writer, second.handle, target).await?;
    commit_with_holder_caps(writer).await?;
    setter.await??;
    assert_eq!(counters(&pg, target).await?.memories, 2);
    assert_counters_equal_recount(&pg, &[source, target], "a first cap beside a writer").await?;
    Ok(())
}

#[tokio::test]
async fn a_cap_change_that_loses_a_lock_cycle_answers_retryable() -> TestResult {
    let (pg, _guard) = fixture().await;
    let source = owner_with_cap(
        &pg,
        HolderCap {
            memories: Some(100),
            cited_bytes: None,
        },
    )
    .await?;
    let target = registered_owner(&pg).await?;
    let moving = TestMemory::fact().create(&pg, source).await?;

    // The writer has reconciled a write, so it holds the cap regime shared.
    let mut writer = pg.pool_for_tests().begin().await?;
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *writer)
        .await?;
    insert_open_fact(&mut writer, source).await?;

    // The setter moves a series, holding its rows, then waits for the regime
    // exclusively, which the writer holds.
    let setter_pg = pg.clone();
    let handle = moving.handle;
    let setter = tokio::spawn(async move {
        let mut tx = platform_tx(&setter_pg).await?;
        move_series(&mut tx, handle, target)
            .await
            .map_err(map_err)?;
        set_cap_in(&mut tx, target, bytes_cap(1000)).await?;
        tx.commit().await.map_err(map_err)
    });
    wait_for_lock_waiters(&pg, 1).await?;

    // The writer now needs the series the setter holds: a cycle, and
    // PostgreSQL ends one of the two with a deadlock.
    let writer_result = move_series(&mut writer, moving.handle, target)
        .await
        .map_err(map_err);
    if writer_result.is_err() {
        drop(writer);
    } else {
        commit_with_holder_caps(writer).await?;
    }
    let setter_result = setter.await?;
    let losers: Vec<&StorageError> = [writer_result.as_ref().err(), setter_result.as_ref().err()]
        .into_iter()
        .flatten()
        .collect();
    assert!(
        matches!(losers.as_slice(), [StorageError::Retryable(_)]),
        "exactly one side loses the cycle, retryably: {losers:?}"
    );
    Ok(())
}

#[tokio::test]
async fn an_intermediate_byte_total_past_the_bigint_limit_does_not_abort_a_unit() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: Some(10),
            cited_bytes: None,
        },
    )
    .await?;
    let huge = completed_upload(&pg, owner, i64::MAX).await?;
    let small = completed_upload(&pg, owner, 1).await?;
    let original = TestMemory::fact().blob(huge).create(&pg, owner).await?;

    // The new series is counted before the forget: i64::MAX + 1 on the way,
    // 1 byte at the end.
    let mut tx = pg.pool_for_tests().begin().await?;
    let fresh = insert_open_fact(&mut tx, owner).await?;
    append_version(&mut tx, owner, fresh, Some(small)).await?;
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE handle = $1")
        .bind(original.handle)
        .execute(&mut *tx)
        .await?;
    commit_with_holder_caps(tx).await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 1);
    assert_counters_equal_recount(&pg, &[owner], "a total past the bigint limit").await?;
    Ok(())
}

#[tokio::test]
async fn lifting_a_cap_under_an_owners_scope_is_refused_and_the_cap_holds() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: Some(1),
            cited_bytes: None,
        },
    )
    .await?;
    TestMemory::fact().create(&pg, owner).await?;

    // An owner's scope, no scope at all and an empty one: none is the platform's.
    for scope in [Some("owner"), None, Some("")] {
        for cap in [HolderCap::default(), bytes_cap(10)] {
            let mut tx = pg.pool_for_tests().begin().await?;
            if let Some(scope) = scope {
                sqlx::query("SELECT set_config('app.proxiima_scope', $1, true)")
                    .bind(scope)
                    .execute(&mut *tx)
                    .await?;
            }
            let refused = sqlx::query("SELECT proxiima_core.set_holder_cap($1, $2, $3)")
                .bind(owner.into_inner())
                .bind(cap.memories.map(u64::cast_signed))
                .bind(cap.cited_bytes.map(u64::cast_signed))
                .execute(&mut *tx)
                .await
                .map_err(map_err)
                .expect_err("only the platform scope may set caps");
            assert_eq!(
                refused_rule(&refused),
                &StorageRule::PlatformScopeRequired,
                "scope {scope:?}"
            );
        }
    }
    let still_capped = TestMemory::fact()
        .create(&pg, owner)
        .await
        .expect_err("the cap still holds");
    assert_eq!(refused_rule(&still_capped), &StorageRule::HolderCapMemories);
    Ok(())
}

#[tokio::test]
async fn a_runtime_connection_that_binds_the_platform_scope_gets_no_cap_access() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(
        &pg,
        HolderCap {
            memories: Some(1),
            cited_bytes: None,
        },
    )
    .await?;
    TestMemory::fact().create(&pg, owner).await?;

    // The setting alone is not the platform scope: the role must own the
    // tables the policy guards, or the reads see nothing and answer wrong.
    for call in [
        "SELECT proxiima_core.set_holder_cap($1, NULL, NULL)",
        "SELECT * FROM proxiima_core.holder_holdings(ARRAY[$1])",
    ] {
        let runtime = pg.clone_pool_for_backend();
        let mut tx = runtime.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        let refused = sqlx::query(call)
            .bind(owner.into_inner())
            .execute(&mut *tx)
            .await
            .map_err(map_err)
            .expect_err("the runtime role is not the platform");
        assert_eq!(
            refused_rule(&refused),
            &StorageRule::PlatformScopeRequired,
            "{call}"
        );
    }
    let still_capped = TestMemory::fact()
        .create(&pg, owner)
        .await
        .expect_err("the cap still holds");
    assert_eq!(refused_rule(&still_capped), &StorageRule::HolderCapMemories);
    Ok(())
}

/// Hold the cap regime in a platform transaction of its own, as setting
/// `owner`'s cap does.
async fn hold_cap_lock(
    pg: &PgStorage,
    owner: OwnerId,
) -> TestResult<Transaction<'static, Postgres>> {
    let mut holder = platform_tx(pg).await?;
    set_cap_in(&mut holder, owner, bytes_cap(7)).await?;
    Ok(holder)
}

#[tokio::test]
async fn a_cap_call_cancelled_while_it_waits_for_the_lock_changes_no_cap() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(&pg, bytes_cap(1000)).await?;
    let mut caller = platform_tx(&pg).await?;
    insert_open_fact(&mut caller, owner).await?;

    // Another transaction holds the cap regime; the call waits for it, and the
    // caller gives up (a timeout drops the future).
    let holder = hold_cap_lock(&pg, owner).await?;
    let waiting = tokio::time::timeout(
        Duration::from_millis(500),
        set_cap(&pg, owner, bytes_cap(1)),
    )
    .await;
    assert!(waiting.is_err(), "the call waits for the cap lock");
    holder.rollback().await?;

    // The cancelled call left nothing behind: the cap is the one set before,
    // and the caller's own transaction is untouched and commits.
    let cap: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT memories, cited_bytes FROM proxiima_core.holder_cap WHERE holder_id = $1",
    )
    .bind(owner.into_inner())
    .fetch_one(pg.pool_for_tests())
    .await?;
    assert_eq!(cap, (None, Some(1000)));
    commit_with_holder_caps(caller).await?;
    assert_eq!(counters(&pg, owner).await?.memories, 1);
    Ok(())
}

#[tokio::test]
async fn an_upload_an_evolution_moves_onto_a_cited_blob_is_charged_again() -> TestResult {
    let (pg, _guard) = fixture().await;
    let owner = owner_with_cap(&pg, bytes_cap(1000)).await?;
    let target = completed_upload(&pg, owner, 10).await?;
    TestMemory::fact().blob(target).create(&pg, owner).await?;
    let larger = blob_like(&pg, target, 90).await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 10);

    // As a schema evolution's finish moves an upload onto its target blob.
    let mut tx = pg.pool_for_tests().begin().await?;
    sqlx::query("UPDATE proxiima_core.blob_uploads SET blob_id = $2 WHERE blob_id = $1")
        .bind(larger)
        .bind(target)
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT proxiima_core.holder_recharge_blobs($1::uuid[])")
        .bind(vec![larger, target])
        .execute(&mut *tx)
        .await?;
    commit_with_holder_caps(tx).await?;
    assert_eq!(counters(&pg, owner).await?.cited_bytes, 90);
    assert_counters_equal_recount(&pg, &[owner], "an upload moved onto a cited blob").await?;
    Ok(())
}

/// A person at their cap, who administers a group holding one memory, and the
/// engine's prepared move of the whole group into the person's own space: the
/// state a host redoes a group move from, after the destination reached its
/// cap by other means.
struct MoveIntoCap {
    pg: PgStorage,
    _guard: DbGuard,
    engine: Engine,
    group: GroupId,
    destination: OwnerId,
}

async fn move_into_a_destination_at_its_cap() -> TestResult<MoveIntoCap> {
    let (pg, guard) = fixture().await;
    let person = UserId::new(Uuid::now_v7());
    let destination = OwnerId::from(person);
    let group = GroupId::new(Uuid::now_v7());
    create_group(pg.pool_for_tests(), group).await?;
    add_member(pg.pool_for_tests(), group, person, Relation::Admin).await?;
    TestMemory::fact().create(&pg, OwnerId::from(group)).await?;
    TestMemory::fact().create(&pg, destination).await?;
    let mut conn = pg.pool_for_tests().acquire().await?;
    ensure_owner_row(&mut conn, &destination).await?;
    set_cap(
        &pg,
        destination,
        HolderCap {
            memories: Some(1),
            cited_bytes: None,
        },
    )
    .await?;
    assert_eq!(held(&pg, destination).await?.memories, 1, "at its cap");
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(pg.clone()).storage_ports(),
    );
    Ok(MoveIntoCap {
        pg,
        _guard: guard,
        engine,
        group,
        destination,
    })
}

/// Which commit ends a host's group-move transaction
/// (`Proxiima.HolderCaps.CommittedBy`).
#[derive(Clone, Copy)]
enum MoveCommit {
    HostsOwn,
    WithHolderCaps,
}

impl MoveIntoCap {
    /// The complete move and the emptying of the group on one host
    /// transaction, as a host redoes a committed move, ended by `commit`.
    async fn move_whole_group(&self, commit: MoveCommit) -> TestResult<Result<(), StorageError>> {
        let authz = authenticated_context(AuthzContext::for_subject_with_role(
            UserId::new(self.destination.into_inner()),
            [(OwnerId::from(self.group), Role::admin())],
            AuthPath::HostBearer,
        ));
        let movement = self.engine.prepare_group_move(&authz, self.group).await?;
        let platform = self.pg.platform_scope_for_host();
        let mut moving = platform.begin_group_move(&movement).await?;
        assert_eq!(moving.move_whole_group().await?, 1);
        proxiima_storage_pg::empty_group(moving.transaction(), self.group).await?;
        Ok(match commit {
            MoveCommit::HostsOwn => moving.commit().await,
            MoveCommit::WithHolderCaps => moving.commit_with_holder_caps().await,
        })
    }
}

/// `Proxiima.HolderCaps.commitDoes` for
/// `Proxiima.HolderCaps.CommittedBy.theHostsOwnCommit`: a host that redoes a
/// state it had already accepted commits it itself, and no cap refuses it
/// (`Proxiima.HolderCaps.a_hosts_own_commit_refuses_nothing`). The holder then
/// stands over the cap with counters at a recount
/// (`Proxiima.HolderCaps.every_commit_counts`), and its next adding write is
/// refused.
#[tokio::test]
async fn a_hosts_own_commit_of_a_group_move_into_a_destination_at_its_cap_commits() -> TestResult {
    let w = move_into_a_destination_at_its_cap().await?;

    w.move_whole_group(MoveCommit::HostsOwn).await??;

    assert_eq!(
        held(&w.pg, w.destination).await?.memories,
        2,
        "over the cap"
    );
    assert_counters_equal_recount(&w.pg, &[w.destination], "the host's own commit").await?;
    let refused = TestMemory::fact()
        .create(&w.pg, w.destination)
        .await
        .expect_err("the next adding write of a holder over its cap");
    assert_eq!(refused_rule(&refused), &StorageRule::HolderCapMemories);
    Ok(())
}

/// The pair of the test above, for
/// `Proxiima.HolderCaps.CommittedBy.theEnginesCommit`
/// (`Proxiima.HolderCaps.commitDoes` refuses over the cap): the same move
/// committed through the holder check is refused and leaves the group where
/// it was.
#[tokio::test]
async fn the_same_group_move_committed_through_the_holder_check_is_refused() -> TestResult {
    let w = move_into_a_destination_at_its_cap().await?;

    let refused = w
        .move_whole_group(MoveCommit::WithHolderCaps)
        .await?
        .expect_err("a transfer in is an adding event for a destination at its cap");

    assert_eq!(refused_rule(&refused), &StorageRule::HolderCapMemories);
    assert_eq!(
        held(&w.pg, w.destination).await?.memories,
        1,
        "nothing moved"
    );
    assert_counters_equal_recount(&w.pg, &[w.destination], "the refused move").await?;
    Ok(())
}
