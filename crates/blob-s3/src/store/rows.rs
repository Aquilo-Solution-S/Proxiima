//! The Postgres side of the lane: the shapes it reads back, and the
//! queries behind them.
//!
//! Citation is `proxiima_core.blob` + `memory.blob_id`. Upload staging
//! lives in `proxiima_core.blob_uploads`. Every query is owner-scoped.

use proxiima_core::citations::UploadedBlobPayload;
use proxiima_core::storage_ports::{CitedBlobHeld, CitedBlobStaged};
use proxiima_core::{GoalHandle, MemoryId, OwnerId, UPLOADED_BLOB_SCHEMA_ID};
use proxiima_storage_pg::verbs::forget::ColdPurgeEntry;
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::error::BlobError;

use super::guards::lock_fence_and_keys;
use super::live_upload::with_live_blob_upload;
use proxiima_core::CompletedBlobDigests;

#[derive(Debug, Clone)]
pub(super) struct UploadRow {
    /// The store the upload was prepared in.
    pub(super) object_store: String,
    pub(super) bucket: String,
    pub(super) object_key: String,
    pub(super) filename: String,
    pub(super) mime: String,
    pub(super) expected_byte_len: u64,
    pub(super) status: UploadStatus,
    pub(super) blob_id: Option<Uuid>,
    pub(super) expires_at: OffsetDateTime,
    /// Completed as a mount of an earlier upload of the same file after
    /// staging its own object here.
    pub(super) reused: bool,
}

impl UploadRow {
    /// The one decoder of the columns both upload reads select.
    fn from_pg_row(row: &sqlx::postgres::PgRow) -> Result<Self, BlobError> {
        Ok(Self {
            object_store: row.get("object_store"),
            bucket: row.get("bucket"),
            object_key: row.get("object_key"),
            filename: row.get("filename"),
            mime: row.get("mime"),
            expected_byte_len: byte_len_from_column(row.get("expected_byte_len"))?,
            status: row.get("status"),
            blob_id: row.get("blob_id"),
            expires_at: row.get("expires_at"),
            reused: row.get("reused"),
        })
    }
}

pub(super) use proxiima_storage_pg::access::upload_completion::UploadStatus;

/// A stored bigint length as the length it is. A negative one is a corrupt row, refused where
/// it is read rather than replaced by a length nobody stored.
pub(super) fn byte_len_from_column(byte_len: i64) -> Result<u64, BlobError> {
    u64::try_from(byte_len).map_err(|_| BlobError::State("stored byte_len is negative".into()))
}

/// The SHA-256 a completed upload row must carry: its absence is a corrupt row, not zeros.
fn completed_sha256(row: &sqlx::postgres::PgRow) -> Result<[u8; 32], BlobError> {
    let bytes = row
        .get::<Option<Vec<u8>>, _>("sha256")
        .ok_or_else(|| BlobError::State("completed upload has no sha256".into()))?;
    hash32(&bytes, "sha256")
}

#[derive(Debug, Clone)]
pub(super) struct BlobReadRecord {
    pub(super) cited_object_id: Uuid,
    pub(super) content_hash: [u8; 32],
    pub(super) bucket: String,
    /// The store the row's bytes were published to.
    pub(super) object_store: String,
    pub(super) object_key: String,
    /// The upload row's primary key.
    pub(super) upload_id: Uuid,
    /// The source upload when this row mounts a transferred object.
    pub(super) mounted_from_upload_id: Option<Uuid>,
    pub(super) sha256: [u8; 32],
    pub(super) byte_len: u64,
    pub(super) mime: String,
    pub(super) filename: String,
    /// Why the bytes are absent, when the owner archive this receipt was
    /// imported from declared them not carried.
    pub(super) not_carried: Option<proxiima_core::NotCarriedReason>,
}

impl BlobReadRecord {
    /// What the row records about its bytes, which a read checks them against.
    pub(super) const fn digests(&self) -> CompletedBlobDigests {
        CompletedBlobDigests {
            byte_len: self.byte_len,
            sha256: self.sha256,
            content_hash: self.content_hash,
        }
    }
}

pub(super) async fn load_upload_optional_on_connection(
    pool: &mut sqlx::PgConnection,
    owner: &OwnerId,
    upload_id: Uuid,
) -> Result<Option<UploadRow>, BlobError> {
    let owner_id = owner.into_inner();
    let row = sqlx::query(
        "SELECT object_store, bucket, object_key, filename, mime, expected_byte_len, \
                status, blob_id, expires_at, reused_here IS TRUE AS reused \
           FROM proxiima_core.blob_uploads \
          WHERE owner_id = $1 \
            AND upload_id = $2",
    )
    .bind(owner_id)
    .bind(upload_id)
    .fetch_optional(&mut *pool)
    .await
    .map_err(BlobError::Db)?;

    let Some(row) = row else {
        return Ok(None);
    };

    UploadRow::from_pg_row(&row).map(Some)
}

/// Read an upload row while the caller holds the owner admission fence.
/// `FOR UPDATE` makes the status decision and its owner-scoped transition one
/// row-level critical section; the fence then serializes it with owner
/// transfer and citation admission.
pub(super) async fn load_upload_for_update(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: &OwnerId,
    upload_id: Uuid,
) -> Result<UploadRow, BlobError> {
    load_upload_optional_for_update(tx, owner, upload_id)
        .await?
        .ok_or_else(|| BlobError::State("upload not found for Owner".into()))
}

/// The same locked read for callers that must tell an erased owner row from a
/// terminal one rather than collapsing both into an error.
pub(super) async fn load_upload_optional_for_update(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: &OwnerId,
    upload_id: Uuid,
) -> Result<Option<UploadRow>, BlobError> {
    let owner_id = owner.into_inner();
    let row = sqlx::query(
        "SELECT object_store, bucket, object_key, filename, mime, expected_byte_len, \
                status, blob_id, expires_at, reused_here IS TRUE AS reused \
           FROM proxiima_core.blob_uploads \
          WHERE owner_id = $1 \
            AND upload_id = $2 \
          FOR UPDATE",
    )
    .bind(owner_id)
    .bind(upload_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(BlobError::Db)?;

    let Some(row) = row else {
        return Ok(None);
    };

    UploadRow::from_pg_row(&row).map(Some)
}

/// Expire a pending row past its TTL under the owner fence, the canonical
/// key's object fence and the row lock, and owe both keys the upload implies
/// in the same transaction.
///
/// Returns the status the row now has — `Pending` for a staged row (one with
/// a recorded content identity), which never expires — and the debts the
/// expiry owes, for the caller to purge after commit.
pub(super) async fn mark_upload_expired_on_connection(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    store: &proxiima_core::ObjectStoreId,
    owner: &OwnerId,
    upload_id: Uuid,
) -> Result<(UploadStatus, Vec<ColdPurgeEntry>), BlobError> {
    // `Proxiima.Citations.settlementLockOrder`.
    lock_fence_and_keys(tx, owner, &[super::keys::canonical_object_key(upload_id)]).await?;
    let row = load_upload_optional_for_update(tx, owner, upload_id)
        .await?
        .ok_or_else(|| BlobError::State("upload not found for Owner".into()))?;
    if row.status != UploadStatus::Pending {
        return Ok((row.status, Vec::new()));
    }
    // A staged row is not expirable: its bytes are verified and published
    // under the canonical key, and only a finish (or an abort) may decide it.
    let expired = sqlx::query(
        "UPDATE proxiima_core.blob_uploads SET status = 'expired', error_message = 'upload expired'
          WHERE owner_id = $1 AND upload_id = $2 AND status = 'pending'
            AND content_hash IS NULL",
    )
    .bind(owner.into_inner())
    .bind(upload_id)
    .execute(&mut **tx)
    .await
    .map_err(BlobError::Db)?
    .rows_affected();
    if expired != 1 {
        return Ok((UploadStatus::Pending, Vec::new()));
    }
    let owed = proxiima_storage_pg::access::upload_keys::owe_terminal_upload_keys_tx(
        tx, store, owner, upload_id,
    )
    .await?;
    Ok((UploadStatus::Expired, owed))
}

// `Proxiima.Citations.storedMetadataChecks`.
pub(super) async fn load_staged_payload_on_connection(
    pool: &mut sqlx::PgConnection,
    owner: &OwnerId,
    upload_id: Uuid,
    blob_id: Uuid,
) -> Result<CitedBlobStaged, BlobError> {
    let owner_id = owner.into_inner();
    let row = sqlx::query(
        "SELECT b.content_hash, u.bucket, u.object_key, u.sha256, \
                u.expected_byte_len AS byte_len, u.mime, u.filename, u.etag, \
                u.completed_at AS uploaded_at, u.not_carried \
           FROM proxiima_core.blob b \
           JOIN proxiima_core.blob_uploads u ON u.blob_id = b.blob_id \
          WHERE b.blob_id = $1 \
            AND b.owner_id = $2 \
            AND u.owner_id = $2 \
            AND b.schema_id = $3 \
            AND u.status = 'completed' \
            AND u.owner_id = $2 \
            AND u.upload_id = $4",
    )
    .bind(blob_id)
    .bind(owner_id)
    .bind(UPLOADED_BLOB_SCHEMA_ID)
    .bind(upload_id)
    .fetch_optional(&mut *pool)
    .await
    .map_err(BlobError::Db)?
    .ok_or_else(|| BlobError::State("cited object not found for Owner".into()))?;

    // A completion replayed on a receipt an import wrote without its bytes
    // has no object to hand back: the file is uploaded again.
    if row.get::<Option<String>, _>("not_carried").is_some() {
        return Err(BlobError::State(
            "the upload was imported without its bytes; upload the file again".into(),
        ));
    }
    let sha256 = completed_sha256(&row)?;
    let uploaded_at = row
        .get::<Option<OffsetDateTime>, _>("uploaded_at")
        .ok_or_else(|| BlobError::State("completed upload has no completion time".into()))?;
    Ok(CitedBlobStaged {
        payload: UploadedBlobPayload {
            content_hash: hash32(&row.get::<Vec<u8>, _>("content_hash"), "content_hash")?,
            bucket: row.get("bucket"),
            object_key: row.get("object_key"),
            sha256,
            byte_len: byte_len_from_column(row.get("byte_len"))?,
            mime: row.get("mime"),
            filename: row.get("filename"),
            etag: row.get("etag"),
            uploaded_at,
        },
        already_completed: Some(blob_id),
        reuse: proxiima_core::storage_ports::ReuseProposal::own_object(),
    })
}

fn hash32(bytes: &[u8], field: &str) -> Result<[u8; 32], BlobError> {
    <[u8; 32]>::try_from(bytes)
        .map_err(|_| BlobError::State(format!("stored {field} is not 32 bytes")))
}

pub(super) async fn find_held_blobs_on_connection(
    pool: &mut sqlx::PgConnection,
    owner: &OwnerId,
    content_hashes: &[[u8; 32]],
) -> Result<Vec<CitedBlobHeld>, BlobError> {
    const SQL: &str = with_live_blob_upload!(
        "SELECT b.content_hash, b.blob_id,
                u.expected_byte_len AS byte_len, u.mime, u.filename
           FROM proxiima_core.blob b
           JOIN",
        "WHERE b.owner_id = $1
            AND b.schema_id = $2
            AND b.content_hash = ANY($3::bytea[])
            -- Held only through a receipt whose bytes reached this store:
            -- a declared one asks for the file again.
            AND u.not_carried IS NULL"
    );
    let owner_id = owner.into_inner();
    let digests: Vec<Vec<u8>> = content_hashes.iter().map(|hash| hash.to_vec()).collect();
    let rows = sqlx::query(SQL)
        .bind(owner_id)
        .bind(UPLOADED_BLOB_SCHEMA_ID)
        .bind(&digests)
        .fetch_all(&mut *pool)
        .await
        .map_err(BlobError::Db)?;

    rows.into_iter()
        .map(|row| {
            Ok(CitedBlobHeld {
                content_hash: hash32(&row.get::<Vec<u8>, _>("content_hash"), "content_hash")?,
                cited_object_id: row.get("blob_id"),
                byte_len: byte_len_from_column(row.get("byte_len"))?,
                mime: row.get("mime"),
                filename: row.get("filename"),
            })
        })
        .collect()
}

pub(super) async fn load_blob_read_record_on_connection(
    pool: &mut sqlx::PgConnection,
    owner: &OwnerId,
    blob_id: Uuid,
) -> Result<Option<BlobReadRecord>, BlobError> {
    const SQL: &str = with_live_blob_upload!(
        "SELECT b.blob_id, b.content_hash, u.bucket, u.object_store, u.object_key, u.upload_id,
                u.mounted_from_upload_id,
                u.sha256, u.expected_byte_len AS byte_len, u.mime, u.filename,
                u.not_carried
           FROM proxiima_core.blob b
           JOIN",
        "WHERE b.blob_id = $1
            AND b.owner_id = $2
            AND b.schema_id = $3"
    );
    let owner_id = owner.into_inner();
    let row = sqlx::query(SQL)
        .bind(blob_id)
        .bind(owner_id)
        .bind(UPLOADED_BLOB_SCHEMA_ID)
        .fetch_optional(&mut *pool)
        .await
        .map_err(BlobError::Db)?;

    row.map(|row| decode_blob_read_record(&row)).transpose()
}

// `Proxiima.Citations.storedMetadataChecks`.
fn decode_blob_read_record(row: &sqlx::postgres::PgRow) -> Result<BlobReadRecord, BlobError> {
    let sha256 = completed_sha256(row)?;
    Ok(BlobReadRecord {
        cited_object_id: row.get("blob_id"),
        content_hash: hash32(&row.get::<Vec<u8>, _>("content_hash"), "content_hash")?,
        bucket: row.get("bucket"),
        object_store: row.get("object_store"),
        object_key: row.get("object_key"),
        upload_id: row.get("upload_id"),
        mounted_from_upload_id: row.get("mounted_from_upload_id"),
        sha256,
        byte_len: byte_len_from_column(row.get("byte_len"))?,
        mime: row.get("mime"),
        filename: row.get("filename"),
        not_carried: row
            .get::<Option<String>, _>(proxiima_core::owner_inverse::NOT_CARRIED_COLUMN)
            .map(|reason| proxiima_core::NotCarriedReason::parse(&reason))
            .transpose()
            .map_err(|_| {
                BlobError::State("a not-carried receipt holds a malformed reason".into())
            })?,
    })
}

/// Read one blob named by a Fact that is visible through the caller's exact
/// Goal route. The route function and the Fact/blob join execute in the same
/// owner-scoped transaction, so revocation and erase cannot be observed as a
/// stale read between authorization and locator lookup.
pub(super) async fn load_goal_blob_read_record_on_connection(
    pool: &mut sqlx::PgConnection,
    owner: &OwnerId,
    goal: GoalHandle,
    fact_memory: MemoryId,
    blob_id: Uuid,
) -> Result<Option<BlobReadRecord>, BlobError> {
    const SQL: &str = "SELECT b.blob_id, b.content_hash, u.bucket, u.object_store, u.object_key,
                u.upload_id, u.mounted_from_upload_id, u.sha256,
                u.expected_byte_len AS byte_len, u.mime, u.filename, u.not_carried
           FROM proxiima_core.blob b
           JOIN proxiima_core.live_memory m ON m.blob_id = b.blob_id
           JOIN proxiima_core.goal_memory_publication p
             ON p.memory_t = m.t AND p.goal_handle = $4
           JOIN proxiima_core.goal_memory_read_routes() route
             ON route.memory_t = m.t AND route.goal_handle = p.goal_handle
           JOIN proxiima_core.blob_uploads u
             ON u.upload_id = p.cited_upload_id
            AND u.blob_id = b.blob_id
            AND u.owner_id = m.owner_id
            AND u.status = 'completed'
          WHERE b.blob_id = $1
            AND m.t = $2
            AND m.owner_id = $3
            AND b.owner_id = m.owner_id
            AND b.schema_id = $5";
    let row = sqlx::query(SQL)
        .bind(blob_id)
        .bind(fact_memory.into_inner())
        .bind(owner.into_inner())
        .bind(goal.into_inner())
        .bind(UPLOADED_BLOB_SCHEMA_ID)
        .fetch_optional(&mut *pool)
        .await
        .map_err(BlobError::Db)?;

    row.map(|row| decode_blob_read_record(&row)).transpose()
}

#[cfg(test)]
mod tests {
    use proxiima_pg_testkit::{db_url, drop_db, unique_db_name};
    use proxiima_storage_pg::PgStorage;
    use proxiima_storage_pg::test_fixtures::{create_core_db, create_user};

    use super::*;

    #[test]
    fn a_negative_stored_length_is_refused_not_replaced() {
        assert_eq!(byte_len_from_column(7).expect("a length"), 7);
        let error = byte_len_from_column(-1).expect_err("a negative length is corrupt");
        assert!(matches!(error, BlobError::State(_)), "{error}");
    }

    /// A completed row that lost its digest or its completion time is a corrupt row: a replay must
    /// refuse it, not return zeros or the current time as if they had been stored. A row an
    /// import declared without its bytes has none to hand back: its replay is refused too.
    #[tokio::test]
    async fn a_completed_row_without_its_digest_or_time_is_refused_not_invented() {
        let db_name = unique_db_name("proxiima_blob_rows_test");
        create_core_db(&db_name).await.expect("test database");
        let pg = PgStorage::connect_for_tests(db_url(&db_name))
            .await
            .expect("test storage");
        let pool = pg.pool_for_tests().clone();
        let owner_id = Uuid::now_v7();
        let upload_id = Uuid::now_v7();
        create_user(&pool, proxiima_core::UserId::new(owner_id))
            .await
            .expect("owner");
        // Raw INSERT: production completes an upload and writes its blob inside the admission of
        // the Fact that cites it, after the store has prepared and staged the object. This test
        // has no object store, so it cannot get there. The two rows below.
        let blob_id: Uuid = sqlx::query_scalar(
            "INSERT INTO proxiima_core.blob (schema_id, owner_id, content_hash)
             VALUES ($1, $2, $3) RETURNING blob_id",
        )
        .bind(UPLOADED_BLOB_SCHEMA_ID)
        .bind(owner_id)
        .bind(vec![1_u8; 32])
        .fetch_one(&pool)
        .await
        .expect("blob");
        sqlx::query(
            "INSERT INTO proxiima_core.blob_uploads
                (upload_id, owner_id, bucket, object_key, filename, mime, expected_byte_len,
                 status, blob_id, sha256, expires_at, completed_at, object_store)
             VALUES ($1, $2, 'bucket', 'objects/key', 'f.pdf', 'application/pdf', 4,
                     'completed', $3, $4, now() + interval '1 hour', now(), 'obj:main')",
        )
        .bind(upload_id)
        .bind(owner_id)
        .bind(blob_id)
        .bind(vec![2_u8; 32])
        .execute(&pool)
        .await
        .expect("completed upload");
        let owner = OwnerId::from(proxiima_core::UserId::new(owner_id));

        let mut connection = pool.acquire().await.expect("connection");
        let staged = load_staged_payload_on_connection(&mut connection, &owner, upload_id, blob_id)
            .await
            .expect("a complete row reads back");
        assert_eq!(staged.payload.sha256, [2; 32]);
        assert_eq!(staged.payload.byte_len, 4);

        sqlx::query("UPDATE proxiima_core.blob_uploads SET sha256 = NULL WHERE upload_id = $1")
            .bind(upload_id)
            .execute(&pool)
            .await
            .expect("drop digest");
        let error = load_staged_payload_on_connection(&mut connection, &owner, upload_id, blob_id)
            .await
            .expect_err("no digest, no payload");
        assert!(error.to_string().contains("no sha256"), "{error}");
        let error = load_blob_read_record_on_connection(&mut connection, &owner, blob_id)
            .await
            .expect_err("no digest, no read record");
        assert!(error.to_string().contains("no sha256"), "{error}");

        sqlx::query(
            "UPDATE proxiima_core.blob_uploads SET sha256 = $2, completed_at = NULL
              WHERE upload_id = $1",
        )
        .bind(upload_id)
        .bind(vec![2_u8; 32])
        .execute(&pool)
        .await
        .expect("drop time");
        let error = load_staged_payload_on_connection(&mut connection, &owner, upload_id, blob_id)
            .await
            .expect_err("no completion time, no payload");
        assert!(error.to_string().contains("no completion time"), "{error}");

        sqlx::query(
            "UPDATE proxiima_core.blob_uploads
                SET completed_at = now(), not_carried = 'not_held'
              WHERE upload_id = $1",
        )
        .bind(upload_id)
        .execute(&pool)
        .await
        .expect("declare the bytes not carried");
        let error = load_staged_payload_on_connection(&mut connection, &owner, upload_id, blob_id)
            .await
            .expect_err("an imported receipt without its bytes is no staged upload");
        assert!(
            error.to_string().contains("upload the file again"),
            "{error}"
        );

        drop(connection);
        drop_db(&db_name).await.expect("drop db");
    }
}
