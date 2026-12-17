//! The two key fragments against the ledger's receipt shapes, and against
//! their text before reuse for every receipt that is not reused.

use super::{CANONICAL_PREFIX, TRANSFER_PREFIX};
use crate::PgStorage;
use crate::test_fixtures::{create_core_db, create_user};
use proxiima_core::{OwnerId, UserId};
use proxiima_pg_testkit::{db_url, drop_db};
use sqlx::PgPool;
use uuid::Uuid;

/// One raw receipt row. Raw INSERT: the shapes include rows no write path
/// leaves behind together, such as a mount whose minting row is gone.
#[derive(Clone)]
struct Planted {
    upload_id: Uuid,
    owner: Uuid,
    store: &'static str,
    status: &'static str,
    object_key: String,
    mounted_from: Option<Uuid>,
    not_carried: Option<&'static str>,
    reused: Option<bool>,
    blob_id: Option<Uuid>,
}

impl Planted {
    /// A completed receipt holding its own bytes in `store`.
    fn prepared(owner: Uuid, store: &'static str) -> Self {
        let upload_id = Uuid::now_v7();
        Self {
            upload_id,
            owner,
            store,
            status: "completed",
            object_key: format!("{CANONICAL_PREFIX}{upload_id}"),
            mounted_from: None,
            not_carried: None,
            reused: None,
            blob_id: None,
        }
    }

    fn mount(owner: Uuid, store: &'static str, mint: Uuid) -> Self {
        Self {
            mounted_from: Some(mint),
            object_key: format!("{CANONICAL_PREFIX}{mint}"),
            ..Self::prepared(owner, store)
        }
    }

    async fn insert(&self, pool: &PgPool) {
        sqlx::query(
            "INSERT INTO proxiima_core.blob_uploads
                 (upload_id, owner_id, bucket, object_key, filename, mime, expected_byte_len,
                  status, blob_id, sha256, content_hash, expires_at, completed_at, aborted_at,
                  mounted_from_upload_id, object_store, not_carried, reused_here)
             VALUES ($1, $2, 'b', $3, 'f', 'text/plain', 3,
                     $4::proxiima_core.blob_upload_status, $5, $6, $6,
                     now() + interval '1 day',
                     CASE WHEN $4 = 'completed' THEN now() END,
                     CASE WHEN $4 IN ('aborted', 'expired') THEN now() END,
                     $7, $8, $9, $10)",
        )
        .bind(self.upload_id)
        .bind(self.owner)
        .bind(&self.object_key)
        .bind(self.status)
        .bind(self.blob_id)
        .bind([7_u8; 32].as_slice())
        .bind(self.mounted_from)
        .bind(self.store)
        .bind(self.not_carried)
        .bind(self.reused)
        .execute(pool)
        .await
        .expect("planted receipt");
    }
}

async fn owner(pool: &PgPool) -> Uuid {
    let user = UserId::new(Uuid::now_v7());
    create_user(pool, user).await.expect("owner");
    OwnerId::from(user).into_inner()
}

async fn blob(pool: &PgPool, owner: Uuid) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
         VALUES ($1, 'core/uploaded-blob-v1', $2) RETURNING blob_id",
    )
    .bind(owner)
    .bind([7_u8; 32].as_slice())
    .fetch_one(pool)
    .await
    .expect("blob")
}

/// Run `body` against a fresh core database, dropped after.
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

/// The keys `upload_id` owes when it ends, through the shipped fragment.
async fn owed_keys(pool: &PgPool, upload_id: Uuid) -> Vec<String> {
    sqlx::query_scalar(concat!(
        "SELECT DISTINCT k.object_key FROM proxiima_core.blob_uploads u ",
        super::upload_implied_keys_sql!(2, 3),
        " WHERE u.upload_id = $1 AND k.object_key IS NOT NULL ORDER BY 1"
    ))
    .bind(upload_id)
    .bind(CANONICAL_PREFIX)
    .bind(TRANSFER_PREFIX)
    .fetch_all(pool)
    .await
    .expect("owed keys")
}

/// Whether the receipt `claimant` claims the key `(object_key, kind, id)` in
/// `store`, through the shipped fragment.
async fn claimed(pool: &PgPool, claimant: Uuid, store: &str, key: (&str, &str, Uuid)) -> bool {
    sqlx::query_scalar(concat!(
        "SELECT EXISTS (
             SELECT 1
               FROM (SELECT $2::text AS object_store) u,
                    (SELECT $3::text AS object_key, $4::text AS key_kind, $5::uuid AS key_id) k,
                    proxiima_core.blob_uploads other
              WHERE other.upload_id = $1 AND ",
        super::other_upload_implies_key_sql!(),
        ")"
    ))
    .bind(claimant)
    .bind(store)
    .bind(key.0)
    .bind(key.1)
    .bind(key.2)
    .fetch_one(pool)
    .await
    .expect("claim")
}

/// `Proxiima.ObjectMaintenance.owesAtEnd` and
/// `Proxiima.ObjectMaintenance.claims`, replayed against the two SQL
/// fragments over one planted receipt of each shape.
#[tokio::test]
async fn receipt_shapes_match_ledger_vectors() {
    with_db(|pool| async move {
        let store = "obj:one";
        let holder = owner(&pool).await;
        let other_holder = owner(&pool).await;
        let file = blob(&pool, holder).await;
        // The keeper is the prepared shape; a transfer mount in another
        // owner and a reused receipt of the same owner mount it.
        let prepared = Planted {
            blob_id: Some(file),
            ..Planted::prepared(holder, store)
        };
        let transfer_mount = Planted::mount(other_holder, store, prepared.upload_id);
        let reused = Planted {
            reused: Some(true),
            blob_id: Some(file),
            ..Planted::mount(holder, store, prepared.upload_id)
        };
        for row in [&prepared, &transfer_mount, &reused] {
            row.insert(&pool).await;
        }
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        for (rule, expected_rows) in [
            ("Proxiima.ObjectMaintenance.owesAtEnd", 9),
            ("Proxiima.ObjectMaintenance.claims", 9),
        ] {
            let rows = vectors[rule].as_array().expect("shape vectors");
            assert_eq!(rows.len(), expected_rows, "{rule}");
            for row in rows {
                let receipt = match row["in"][0].as_str() {
                    Some("prepared") => &prepared,
                    Some("transferMount") => &transfer_mount,
                    Some("reused") => &reused,
                    other => panic!("unknown shape {other:?}"),
                };
                let mint = receipt.mounted_from.unwrap_or(receipt.upload_id);
                let own = receipt.upload_id;
                let key = match row["in"][1].as_str() {
                    Some("mintCanonical") => (format!("{CANONICAL_PREFIX}{mint}"), "objects", mint),
                    Some("ownCanonical") => (format!("{CANONICAL_PREFIX}{own}"), "objects", own),
                    Some("ownTransfer") => (format!("{TRANSFER_PREFIX}{own}"), "pending", own),
                    other => panic!("unknown key {other:?}"),
                };
                let answer = if rule.ends_with("owesAtEnd") {
                    owed_keys(&pool, own).await.contains(&key.0)
                } else {
                    claimed(&pool, own, store, (&key.0, key.1, key.2)).await
                };
                assert_eq!(row["out"], answer, "{rule} {}", row["in"]);
            }
        }
    })
    .await;
}

/// The fragments as they stood before reuse.
macro_rules! implied_keys_before_reuse {
    () => {
        "CROSS JOIN LATERAL (VALUES
            ($1::text || coalesce(u.mounted_from_upload_id, u.upload_id)::text,
             'objects', coalesce(u.mounted_from_upload_id, u.upload_id)),
            (CASE WHEN u.mounted_from_upload_id IS NULL
                  THEN $2::text || u.upload_id::text END,
             'pending', u.upload_id),
            (CASE WHEN u.object_key <> $1::text || coalesce(u.mounted_from_upload_id, u.upload_id)::text
                   AND u.object_key <> $2::text || u.upload_id::text
                  THEN u.object_key END,
             'recorded', NULL::uuid)
        ) AS k(object_key, key_kind, key_id)"
    };
}
macro_rules! claims_before_reuse {
    () => {
        "other.object_store = u.object_store
         AND (other.object_key = k.object_key
              OR (k.key_kind = 'objects'
                  AND (other.upload_id = k.key_id OR other.mounted_from_upload_id = k.key_id))
              OR (k.key_kind = 'pending'
                  AND other.upload_id = k.key_id AND other.mounted_from_upload_id IS NULL))"
    };
}

type KeyRow = (Uuid, String, String, Option<Uuid>);
type ClaimPair = (Uuid, String, Uuid);

/// For receipts that are not reused, both fragments answer what they
/// answered before reuse, over prepared, mounted, pending, aborted, expired,
/// not-carried, moved and odd-recorded rows in two stores and two owners.
#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "one generated fixture compared under both fragments"
)]
async fn unreused_receipts_keep_their_keys_and_claims() {
    with_db(|pool| async move {
        let a = owner(&pool).await;
        let b = owner(&pool).await;
        let p1 = Planted::prepared(a, "obj:one");
        let p3 = Planted {
            status: "pending",
            ..Planted::prepared(a, "obj:one")
        };
        let mut rows = vec![p1.clone(), p3.clone()];
        let mut pending_unstaged = Planted {
            status: "pending",
            ..Planted::prepared(a, "obj:one")
        };
        pending_unstaged.object_key = format!("{TRANSFER_PREFIX}{}", pending_unstaged.upload_id);
        rows.push(pending_unstaged);
        rows.push(Planted {
            status: "aborted",
            ..Planted::prepared(a, "obj:one")
        });
        let mut expired = Planted {
            status: "expired",
            ..Planted::prepared(a, "obj:one")
        };
        expired.object_key = format!("{TRANSFER_PREFIX}{}", expired.upload_id);
        rows.push(expired);
        rows.push(Planted::mount(b, "obj:one", p1.upload_id));
        // A mount whose minting row is gone.
        rows.push(Planted::mount(b, "obj:one", Uuid::now_v7()));
        rows.push(Planted {
            not_carried: Some("lost"),
            ..Planted::prepared(a, "obj:one")
        });
        // Moved in place to another owner.
        rows.push(Planted::prepared(b, "obj:one"));
        // The same mint in a second store.
        rows.push(Planted::mount(a, "obj:two", p1.upload_id));
        rows.push(Planted::prepared(a, "obj:two"));
        // A row recording a key it does not imply.
        rows.push(Planted {
            object_key: "objects/elsewhere".to_owned(),
            ..Planted::prepared(a, "obj:one")
        });
        rows.push(Planted::mount(a, "obj:one", p3.upload_id));
        for row in &rows {
            row.insert(&pool).await;
        }

        let keys = |sql: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_as::<_, KeyRow>(sql)
                    .bind(CANONICAL_PREFIX)
                    .bind(TRANSFER_PREFIX)
                    .fetch_all(&pool)
                    .await
                    .expect("keys")
            }
        };
        let before = keys(concat!(
            "SELECT u.upload_id, k.object_key, k.key_kind, k.key_id
               FROM proxiima_core.blob_uploads u ",
            implied_keys_before_reuse!(),
            " WHERE k.object_key IS NOT NULL ORDER BY 1, 2, 3"
        ))
        .await;
        let now = keys(concat!(
            "SELECT u.upload_id, k.object_key, k.key_kind, k.key_id
               FROM proxiima_core.blob_uploads u ",
            super::upload_implied_keys_sql!(1, 2),
            " WHERE k.object_key IS NOT NULL ORDER BY 1, 2, 3"
        ))
        .await;
        assert!(before.len() > rows.len(), "every row implies a key");
        assert_eq!(now, before, "implied keys of unreused receipts");

        let pairs = |sql: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_as::<_, ClaimPair>(sql)
                    .bind(CANONICAL_PREFIX)
                    .bind(TRANSFER_PREFIX)
                    .fetch_all(&pool)
                    .await
                    .expect("claims")
            }
        };
        let before = pairs(concat!(
            "SELECT u.upload_id, k.object_key, other.upload_id
               FROM proxiima_core.blob_uploads u ",
            implied_keys_before_reuse!(),
            " JOIN proxiima_core.blob_uploads other ON other.upload_id <> u.upload_id AND ",
            claims_before_reuse!(),
            " WHERE k.object_key IS NOT NULL ORDER BY 1, 2, 3"
        ))
        .await;
        let now = pairs(concat!(
            "SELECT u.upload_id, k.object_key, other.upload_id
               FROM proxiima_core.blob_uploads u ",
            super::upload_implied_keys_sql!(1, 2),
            " JOIN proxiima_core.blob_uploads other ON other.upload_id <> u.upload_id AND ",
            super::other_upload_implies_key_sql!(),
            " WHERE k.object_key IS NOT NULL ORDER BY 1, 2, 3"
        ))
        .await;
        assert!(!before.is_empty(), "the fixture shares keys");
        assert_eq!(now, before, "claims among unreused receipts");
    })
    .await;
}
