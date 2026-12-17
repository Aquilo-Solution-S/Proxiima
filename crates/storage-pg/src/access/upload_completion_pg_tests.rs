//! The completing transaction settles a reuse proposal under its locks
//! (`Proxiima.Citations.settleProposal`), over planted receipts: no object
//! store is involved, since the proposal's byte verification is the store's
//! and only its settlement is tested here.

use super::{UploadStatus, complete_upload_in_tx};
use crate::PgStorage;
use crate::test_fixtures::{create_core_db, create_user};
use proxiima_core::storage_ports::{ReuseProposal, VerifiedPayload};
use proxiima_core::{ObjectStoreId, OwnerId, StorageError, StorageRule, UserId};
use proxiima_pg_testkit::{db_url, drop_db};
use sqlx::PgPool;
use uuid::Uuid;

const STORE: &str = "obj:one";

struct File {
    owner: OwnerId,
    blob: Uuid,
}

async fn file(pool: &PgPool) -> File {
    let user = UserId::new(Uuid::now_v7());
    create_user(pool, user).await.expect("owner");
    let owner = OwnerId::from(user);
    let blob = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
         VALUES ($1, 'core/uploaded-blob-v1', $2) RETURNING blob_id",
    )
    .bind(owner.into_inner())
    .bind([9_u8; 32].as_slice())
    .fetch_one(pool)
    .await
    .expect("blob");
    File { owner, blob }
}

/// A staged receipt of the file, pending, or completed on it when
/// `completed`. `sha256` is the digest it records.
async fn receipt(pool: &PgPool, file: &File, completed: bool, sha256: [u8; 32]) -> Uuid {
    let upload_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO proxiima_core.blob_uploads
             (upload_id, owner_id, bucket, object_key, filename, mime, expected_byte_len,
              status, blob_id, sha256, content_hash, expires_at, completed_at, object_store)
         VALUES ($1, $2, 'b', 'objects/' || $1::text, 'f', 'text/plain', 3,
                 CASE WHEN $3 THEN 'completed' ELSE 'pending' END::proxiima_core.blob_upload_status,
                 CASE WHEN $3 THEN $4::uuid END, $5, $6, now() + interval '1 day',
                 CASE WHEN $3 THEN now() END, $7)",
    )
    .bind(upload_id)
    .bind(file.owner.into_inner())
    .bind(completed)
    .bind(file.blob)
    .bind(sha256.as_slice())
    .bind([9_u8; 32].as_slice())
    .bind(STORE)
    .execute(pool)
    .await
    .expect("receipt");
    upload_id
}

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct Settled {
    status: UploadStatus,
    object_key: String,
    mounted_from_upload_id: Option<Uuid>,
    reused_here: Option<bool>,
}

async fn settled(pool: &PgPool, upload_id: Uuid) -> Settled {
    sqlx::query_as(
        "SELECT status, object_key, mounted_from_upload_id, reused_here
           FROM proxiima_core.blob_uploads WHERE upload_id = $1",
    )
    .bind(upload_id)
    .fetch_one(pool)
    .await
    .expect("receipt")
}

async fn debts(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT object_key FROM proxiima_core.cold_purge_pending ORDER BY 1")
        .fetch_all(pool)
        .await
        .expect("debts")
}

fn stale(outcome: &Result<super::Completion, StorageError>) -> bool {
    matches!(
        outcome,
        Err(StorageError::Refused {
            rule: StorageRule::ReuseProposalStale,
            ..
        })
    )
}

fn mount(mint: Uuid, witness: Uuid) -> ReuseProposal {
    mount_read_in(STORE, "b", mint, witness)
}

/// A mount whose bytes were read in `bucket` of `store`.
fn mount_read_in(store: &str, bucket: &str, mint: Uuid, witness: Uuid) -> ReuseProposal {
    ReuseProposal::Mount(VerifiedPayload::read_and_hashed(
        ObjectStoreId::parse(store).expect("store id"),
        bucket.to_owned(),
        mint,
        witness,
        Some("etag".into()),
    ))
}

async fn with_db<F, Fut>(body: F)
where
    F: FnOnce(PgPool) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let pg = PgStorage::connect_for_tests(db_url(&db_name))
        .await
        .expect("connect");
    body(pg.pool_for_tests().clone()).await;
    let _ = drop_db(&db_name).await;
}

/// Wait until a backend waits on a lock.
async fn wait_for_lock_waiter(pool: &PgPool) {
    for _ in 0..200 {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                             WHERE datname = current_database() AND wait_event_type = 'Lock')",
        )
        .fetch_one(pool)
        .await
        .expect("activity");
        if waiting {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no completion waited on the file's lock");
}

/// Two staged uploads of one file both propose their own object. The first
/// to lock the file keeps its own; the second waits on the file's row and,
/// once the first commits, finds its payload: its proposal is stale, and
/// nothing is written. Proposed again as a mount, it completes on that
/// payload and owes its own object in the same commit. Had the first rolled
/// back instead, the second would have kept its own.
#[tokio::test]
async fn a_completion_that_loses_the_file_refreshes_and_mounts() {
    with_db(|pool| async move {
        let f = file(&pool).await;
        let (first, second) = (
            receipt(&pool, &f, false, [1; 32]).await,
            receipt(&pool, &f, false, [1; 32]).await,
        );
        let mut winner = pool.begin().await.expect("begin");
        complete_upload_in_tx(
            &mut winner,
            &f.owner,
            first,
            f.blob,
            &ReuseProposal::own_object(),
        )
        .await
        .expect("the first keeps its own");
        let racer = {
            let pool = pool.clone();
            let owner = f.owner;
            let blob = f.blob;
            tokio::spawn(async move {
                let mut tx = pool.begin().await.expect("begin");
                let outcome = complete_upload_in_tx(
                    &mut tx,
                    &owner,
                    second,
                    blob,
                    &ReuseProposal::own_object(),
                )
                .await;
                drop(tx);
                outcome
            })
        };
        wait_for_lock_waiter(&pool).await;
        winner.commit().await.expect("commit");
        let outcome = racer.await.expect("racer");
        assert!(stale(&outcome), "{outcome:?}");
        assert_eq!(settled(&pool, second).await.status, UploadStatus::Pending);
        assert!(
            debts(&pool).await.is_empty(),
            "a stale proposal writes nothing"
        );

        let mut tx = pool.begin().await.expect("begin");
        let done = complete_upload_in_tx(&mut tx, &f.owner, second, f.blob, &mount(first, first))
            .await
            .expect("the refreshed proposal mounts");
        tx.commit().await.expect("commit");
        assert_eq!(done.owed.len(), 1);
        assert_eq!(
            settled(&pool, second).await,
            Settled {
                status: UploadStatus::Completed,
                object_key: format!("objects/{first}"),
                mounted_from_upload_id: Some(first),
                reused_here: Some(true),
            }
        );
        assert_eq!(debts(&pool).await, vec![format!("objects/{second}")]);

        // The same upload completed again is a replay: no write, no debt.
        let mut tx = pool.begin().await.expect("begin");
        let replay = complete_upload_in_tx(&mut tx, &f.owner, second, f.blob, &mount(first, first))
            .await
            .expect("replay");
        tx.commit().await.expect("commit");
        assert!(replay.owed.is_empty());
        assert_eq!(debts(&pool).await, vec![format!("objects/{second}")]);
    })
    .await;
}

/// The first completion rolls back while the second waits on the file:
/// the second then finds no payload and keeps its own object.
#[tokio::test]
async fn a_rolled_back_winner_leaves_the_other_its_own_object() {
    with_db(|pool| async move {
        let f = file(&pool).await;
        let (first, second) = (
            receipt(&pool, &f, false, [1; 32]).await,
            receipt(&pool, &f, false, [1; 32]).await,
        );
        let mut winner = pool.begin().await.expect("begin");
        complete_upload_in_tx(
            &mut winner,
            &f.owner,
            first,
            f.blob,
            &ReuseProposal::own_object(),
        )
        .await
        .expect("first");
        let racer = {
            let pool = pool.clone();
            let owner = f.owner;
            let blob = f.blob;
            tokio::spawn(async move {
                let mut tx = pool.begin().await.expect("begin");
                let outcome = complete_upload_in_tx(
                    &mut tx,
                    &owner,
                    second,
                    blob,
                    &ReuseProposal::own_object(),
                )
                .await;
                if outcome.is_ok() {
                    tx.commit().await.expect("commit");
                }
                outcome
            })
        };
        wait_for_lock_waiter(&pool).await;
        winner.rollback().await.expect("rollback");
        racer
            .await
            .expect("racer")
            .expect("the second keeps its own");
        assert_eq!(settled(&pool, first).await.status, UploadStatus::Pending);
        assert_eq!(
            settled(&pool, second).await,
            Settled {
                status: UploadStatus::Completed,
                object_key: format!("objects/{second}"),
                mounted_from_upload_id: None,
                reused_here: None,
            }
        );
        assert!(debts(&pool).await.is_empty());
    })
    .await;
}

/// A mount rolled back after its completion statement leaves no debt and
/// no completed receipt: the debt commits with the receipt or not at all.
/// A mount whose witness is gone, or another than the one found, is stale.
/// An own proposal that saw a payload fail keeps its own object.
#[tokio::test]
async fn a_mount_commits_with_its_debt_or_not_at_all() {
    with_db(|pool| async move {
        let f = file(&pool).await;
        let keeper = receipt(&pool, &f, true, [1; 32]).await;
        let staged = receipt(&pool, &f, false, [1; 32]).await;

        let mut tx = pool.begin().await.expect("begin");
        complete_upload_in_tx(&mut tx, &f.owner, staged, f.blob, &mount(keeper, keeper))
            .await
            .expect("mount");
        let inside: i64 =
            sqlx::query_scalar("SELECT count(*) FROM proxiima_core.cold_purge_pending")
                .fetch_one(&mut *tx)
                .await
                .expect("debt inside");
        assert_eq!(inside, 1, "the debt is written with the receipt");
        tx.rollback().await.expect("rollback");
        assert_eq!(settled(&pool, staged).await.status, UploadStatus::Pending);
        assert!(debts(&pool).await.is_empty(), "and leaves with it");

        for proposal in [mount(Uuid::now_v7(), keeper), mount(keeper, Uuid::now_v7())] {
            let mut tx = pool.begin().await.expect("begin");
            let outcome = complete_upload_in_tx(&mut tx, &f.owner, staged, f.blob, &proposal).await;
            assert!(stale(&outcome), "{proposal:?}: {outcome:?}");
        }
        let unseen = ReuseProposal::own_object();
        let mut tx = pool.begin().await.expect("begin");
        let outcome = complete_upload_in_tx(&mut tx, &f.owner, staged, f.blob, &unseen).await;
        assert!(
            stale(&outcome),
            "a payload the proposal never saw: {outcome:?}"
        );
        drop(tx);

        let mut tx = pool.begin().await.expect("begin");
        complete_upload_in_tx(
            &mut tx,
            &f.owner,
            staged,
            f.blob,
            &ReuseProposal::Own {
                failed: vec![keeper],
            },
        )
        .await
        .expect("a failed payload leaves the upload its own object");
        tx.commit().await.expect("commit");
        assert_eq!(settled(&pool, staged).await.reused_here, None);
        assert!(debts(&pool).await.is_empty());
    })
    .await;
}

/// An earlier receipt of the file holding its bytes under another SHA-256
/// contradicts the BLAKE3 both share: the completion is refused, whatever
/// it proposed, and writes nothing.
#[tokio::test]
async fn a_contradicting_receipt_refuses_the_completion() {
    with_db(|pool| async move {
        let f = file(&pool).await;
        let other = receipt(&pool, &f, true, [2; 32]).await;
        let staged = receipt(&pool, &f, false, [1; 32]).await;
        for proposal in [
            ReuseProposal::own_object(),
            ReuseProposal::KeepOwn,
            mount(other, other),
        ] {
            let mut tx = pool.begin().await.expect("begin");
            let outcome = complete_upload_in_tx(&mut tx, &f.owner, staged, f.blob, &proposal).await;
            assert!(
                matches!(&outcome, Err(StorageError::ConstraintViolation(message)) if message.contains("another SHA-256")),
                "{outcome:?}"
            );
        }
        assert_eq!(settled(&pool, staged).await.status, UploadStatus::Pending);
        assert!(debts(&pool).await.is_empty());
    })
    .await;
}

/// A completed receipt of the file that records no SHA-256 has no evidence
/// to compare: it is neither a payload to mount nor a contradiction, and the
/// upload completes on its own object beside it. A recorded SHA-256 that
/// differs is refused (`a_contradicting_receipt_refuses_the_completion`).
#[tokio::test]
async fn a_receipt_without_a_sha256_neither_mounts_nor_refuses() {
    with_db(|pool| async move {
        let f = file(&pool).await;
        let legacy = receipt(&pool, &f, true, [1; 32]).await;
        sqlx::query("UPDATE proxiima_core.blob_uploads SET sha256 = NULL WHERE upload_id = $1")
            .bind(legacy)
            .execute(&pool)
            .await
            .expect("no digest evidence");
        let staged = receipt(&pool, &f, false, [1; 32]).await;
        let mut tx = pool.begin().await.expect("begin");
        complete_upload_in_tx(
            &mut tx,
            &f.owner,
            staged,
            f.blob,
            &ReuseProposal::own_object(),
        )
        .await
        .expect("the upload keeps its own object");
        tx.commit().await.expect("commit");
        assert_eq!(
            settled(&pool, staged).await,
            Settled {
                status: UploadStatus::Completed,
                object_key: format!("objects/{staged}"),
                mounted_from_upload_id: None,
                reused_here: None,
            }
        );
        assert!(debts(&pool).await.is_empty());
    })
    .await;
}

/// Bytes verified in another object store or bucket say nothing about this
/// receipt's: the mount is refused under the locks before the upload's own
/// object is given up.
#[tokio::test]
async fn a_payload_verified_elsewhere_gives_up_nothing() {
    with_db(|pool| async move {
        let f = file(&pool).await;
        let keeper = receipt(&pool, &f, true, [1; 32]).await;
        let staged = receipt(&pool, &f, false, [1; 32]).await;
        for proposal in [
            mount_read_in("obj:two", "b", keeper, keeper),
            mount_read_in(STORE, "other", keeper, keeper),
        ] {
            let mut tx = pool.begin().await.expect("begin");
            let outcome = complete_upload_in_tx(&mut tx, &f.owner, staged, f.blob, &proposal).await;
            assert!(
                matches!(&outcome, Err(StorageError::ConstraintViolation(message)) if message.contains("was verified in")),
                "{outcome:?}"
            );
        }
        assert_eq!(settled(&pool, staged).await.status, UploadStatus::Pending);
        assert!(debts(&pool).await.is_empty());

        let mut tx = pool.begin().await.expect("begin");
        complete_upload_in_tx(&mut tx, &f.owner, staged, f.blob, &mount(keeper, keeper))
            .await
            .expect("the same store and bucket mount");
        tx.commit().await.expect("commit");
        assert_eq!(debts(&pool).await, vec![format!("objects/{staged}")]);
    })
    .await;
}

/// An own proposal beside a payload it never saw is stale; keeping the own
/// object settles there and gives up nothing
/// (`Proxiima.Citations.keeping_the_own_object_never_refreshes`).
#[tokio::test]
async fn keeping_the_own_object_settles_beside_an_unseen_payload() {
    with_db(|pool| async move {
        let f = file(&pool).await;
        receipt(&pool, &f, true, [1; 32]).await;
        let staged = receipt(&pool, &f, false, [1; 32]).await;
        let mut tx = pool.begin().await.expect("begin");
        let outcome = complete_upload_in_tx(
            &mut tx,
            &f.owner,
            staged,
            f.blob,
            &ReuseProposal::own_object(),
        )
        .await;
        assert!(stale(&outcome), "{outcome:?}");
        drop(tx);

        let mut tx = pool.begin().await.expect("begin");
        complete_upload_in_tx(&mut tx, &f.owner, staged, f.blob, &ReuseProposal::KeepOwn)
            .await
            .expect("a kept own object settles");
        tx.commit().await.expect("commit");
        let done = settled(&pool, staged).await;
        assert_eq!(
            (done.status, done.object_key, done.reused_here),
            (UploadStatus::Completed, format!("objects/{staged}"), None)
        );
        assert!(debts(&pool).await.is_empty());
    })
    .await;
}
