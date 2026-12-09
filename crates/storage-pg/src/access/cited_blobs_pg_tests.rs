//! `load_cited_blob_source` fences the source owner itself, and a copy
//! carries each receipt's disposition.

use super::{CitedBlobUploads, copy_cited_blob_for_owner, load_cited_blob_source};
use crate::PgStorage;
use crate::test_fixtures::{create_core_db, create_user};
use proxiima_core::{OwnerId, UserId};
use proxiima_pg_testkit::{db_url, drop_db};
use uuid::Uuid;

#[tokio::test]
async fn loading_a_cited_blob_source_holds_the_source_owners_shared_fence() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        let pool = pg.pool_for_tests();
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        create_user(pool, user).await?;
        // Raw INSERT: no write path for blob reachable from test fixtures.
        let blob_id: Uuid = sqlx::query_scalar(
            "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
             VALUES ($1, 'core/uploaded-blob-v1', $2) RETURNING blob_id",
        )
        .bind(owner.into_inner())
        .bind([5_u8; 32].as_slice())
        .fetch_one(pool)
        .await?;

        // A transaction that took no fence before the call.
        let mut tx = pool.begin().await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(tx.as_mut())
            .await?;
        // The upload set is not exact, so the load refuses; the fence is held
        // from before the refusal.
        let _ = load_cited_blob_source(&mut tx, blob_id, owner.into_inner(), CitedBlobUploads::Owner)
            .await;
        let modes: Vec<String> = sqlx::query_scalar(
            "SELECT l.mode
               FROM pg_locks l,
                    LATERAL (SELECT hashtextextended('proxiima-owner-fence:' || $2::text, 0) AS key) k
              WHERE l.locktype = 'advisory' AND l.granted AND l.pid = $1
                AND l.classid::bigint = ((k.key >> 32) & 4294967295)
                AND l.objid::bigint = (k.key & 4294967295)",
        )
        .bind(pid)
        .bind(owner.into_inner())
        .fetch_all(pool)
        .await?;
        assert_eq!(modes, ["ShareLock"]);
        tx.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("source owner fence held");
}

/// One uploaded blob of `owner` with one completed receipt at its canonical
/// key, declared not carried when `not_carried` names a reason.
async fn uploaded_blob(
    pool: &sqlx::PgPool,
    owner: Uuid,
    not_carried: Option<&str>,
) -> (Uuid, String) {
    // Raw INSERT: no write path for blob reachable from test fixtures.
    let blob_id: Uuid = sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
         VALUES ($1, 'core/uploaded-blob-v1', $2) RETURNING blob_id",
    )
    .bind(owner)
    .bind([5_u8; 32].as_slice())
    .fetch_one(pool)
    .await
    .expect("blob");
    let upload_id = Uuid::now_v7();
    let key = format!(
        "{}{upload_id}",
        crate::access::upload_keys::CANONICAL_PREFIX
    );
    sqlx::query(
        "INSERT INTO proxiima_core.blob_uploads
            (upload_id, owner_id, bucket, object_store, object_key, filename, mime,
             expected_byte_len, status, blob_id, sha256, content_hash, expires_at,
             completed_at, not_carried)
         VALUES ($1, $2, 'bucket', 'obj:main', $3, 'oven.pdf', 'application/pdf', 4,
                 'completed', $4, $5, $6, now() + interval '1 hour', now(), $7)",
    )
    .bind(upload_id)
    .bind(owner)
    .bind(&key)
    .bind(blob_id)
    .bind([2_u8; 32].as_slice())
    .bind([5_u8; 32].as_slice())
    .bind(not_carried)
    .execute(pool)
    .await
    .expect("completed receipt");
    (blob_id, key)
}

/// The keys and dispositions of `blob_id`'s receipts.
async fn receipts(pool: &sqlx::PgPool, blob_id: Uuid) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT object_key, not_carried FROM proxiima_core.blob_uploads
          WHERE blob_id = $1 ORDER BY not_carried NULLS FIRST",
    )
    .bind(blob_id)
    .fetch_all(pool)
    .await
    .expect("receipts")
}

/// Two people, and the copy of `from`'s blob to `to` on one transaction.
struct Copy {
    pg: PgStorage,
    db_name: String,
    from: Uuid,
    to: Uuid,
}

impl Copy {
    async fn new() -> Self {
        let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
        create_core_db(&db_name).await.expect("test database");
        let pg = PgStorage::connect_for_tests(db_url(&db_name))
            .await
            .expect("test storage");
        let (from, to) = (Uuid::now_v7(), Uuid::now_v7());
        for person in [from, to] {
            create_user(pg.pool_for_tests(), UserId::new(person))
                .await
                .expect("person");
        }
        Self {
            pg,
            db_name,
            from,
            to,
        }
    }

    async fn copy(&self, blob_id: Uuid) -> Uuid {
        let mut tx = self.pg.pool_for_tests().begin().await.expect("tx");
        let copied = copy_cited_blob_for_owner(
            &mut tx,
            self.pg.surfaces(),
            self.from,
            self.to,
            blob_id,
            CitedBlobUploads::Owner,
        )
        .await
        .expect("copy");
        tx.commit().await.expect("commit");
        copied
    }

    async fn drop_db(self) {
        drop(self.pg);
        let _ = drop_db(&self.db_name).await;
    }
}

#[tokio::test]
async fn a_mounted_receipt_keeps_its_declared_reason() {
    let copy = Copy::new().await;
    let pool = copy.pg.pool_for_tests().clone();
    let (source, key) = uploaded_blob(&pool, copy.from, Some("not_held")).await;

    let mounted = copy.copy(source).await;
    assert_ne!(mounted, source);
    assert_eq!(
        receipts(&pool, mounted).await,
        [(key, Some("not_held".to_owned()))]
    );
    copy.drop_db().await;
}

#[tokio::test]
async fn a_destination_declared_without_bytes_takes_the_sources_bytes() {
    let copy = Copy::new().await;
    let pool = copy.pg.pool_for_tests().clone();
    let (declared, declared_key) = uploaded_blob(&pool, copy.to, Some("not_held")).await;
    let (source, key) = uploaded_blob(&pool, copy.from, None).await;

    assert_eq!(copy.copy(source).await, declared);
    let expected = [(key, None), (declared_key, Some("not_held".to_owned()))];
    assert_eq!(receipts(&pool, declared).await, expected);
    // A destination that holds the bytes takes no second receipt.
    assert_eq!(copy.copy(source).await, declared);
    assert_eq!(receipts(&pool, declared).await, expected);
    copy.drop_db().await;
}
