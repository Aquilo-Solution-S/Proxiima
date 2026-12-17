//! The upload lifecycle and publishing a staged upload.

use crate::error::map_err;
use proxiima_core::storage_ports::ReuseProposal;
use proxiima_core::{OwnerId, StorageError, StorageRule};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

/// The database's closed upload lifecycle, shared by staging and publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(
    type_name = "proxiima_core.blob_upload_status",
    rename_all = "lowercase"
)]
pub enum UploadStatus {
    Pending,
    Completed,
    Aborted,
    Expired,
}

/// The result of publishing a staged upload against its cited object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishTransitionDecision {
    WonPending,
    AlreadyFinished,
}

/// Classify a locked upload publication result.
///
/// An upload has one outcome. Once an abort or an expiry is recorded, the
/// upload is final and no Fact may publish it: the abort or expiry is free
/// to let go of its bytes, so a late finish is refused rather than allowed
/// to cite them.
///
/// # Errors
/// [`StorageError::Conflict`] when the row is already aborted or expired;
/// refuses contradictory object identities or affected-row counts.
pub fn finish_transition_decision(
    observed_status: UploadStatus,
    observed_cited_object_id: Option<Uuid>,
    cited_object_id: Uuid,
    rows_affected: u64,
) -> Result<FinishTransitionDecision, StorageError> {
    match rows_affected {
        1 if observed_status == UploadStatus::Pending => Ok(FinishTransitionDecision::WonPending),
        1 => Err(StorageError::ConstraintViolation(
            "upload finish transitioned a non-pending row".into(),
        )),
        0 => match observed_status {
            UploadStatus::Completed if observed_cited_object_id == Some(cited_object_id) => {
                Ok(FinishTransitionDecision::AlreadyFinished)
            }
            UploadStatus::Completed => Err(StorageError::ConstraintViolation(
                "upload already completed against a different cited object".into(),
            )),
            UploadStatus::Aborted => Err(StorageError::Conflict(
                "upload is aborted; prepare and stage the bytes again".into(),
            )),
            UploadStatus::Expired => Err(StorageError::Conflict(
                "upload is expired; prepare and stage the bytes again".into(),
            )),
            UploadStatus::Pending => Err(StorageError::ConstraintViolation(
                "upload finish did not transition pending row".into(),
            )),
        },
        other => Err(StorageError::ConstraintViolation(format!(
            "upload finish affected {other} rows"
        ))),
    }
}

/// The canonical keys a completion fences, sorted: the upload's own and, for
/// a mount, the payload's (`Proxiima.Citations.publicationLockOrder`). Both
/// are known from the proposal, so no key joins the set later.
#[must_use]
pub fn completion_fence_keys(upload_id: Uuid, reuse: &ReuseProposal) -> Vec<String> {
    let mut keys = vec![proxiima_core::citations::uploaded_blob_object_key(
        upload_id,
    )];
    keys.extend(reuse.mounted_key());
    keys.sort();
    keys.dedup();
    keys
}

/// What a completion found its proposal to rest on, under its locks.
/// `Proxiima.Citations.ProposalKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposalKind {
    Mount,
    Own,
    KeepOwn,
}

/// How a completion settles its proposal.
/// `Proxiima.Citations.ProposalSettlement`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposalSettlement {
    Mount,
    Own,
    Refresh,
}

// `Proxiima.Citations.settleProposal`.
#[must_use]
pub const fn settle_proposal(
    kind: ProposalKind,
    witness_holds: bool,
    unseen_payload: bool,
) -> ProposalSettlement {
    match (kind, witness_holds, unseen_payload) {
        (ProposalKind::Mount, true, _) => ProposalSettlement::Mount,
        (ProposalKind::Own, _, false) | (ProposalKind::KeepOwn, _, _) => ProposalSettlement::Own,
        (ProposalKind::Mount, false, _) | (ProposalKind::Own, _, true) => {
            ProposalSettlement::Refresh
        }
    }
}

/// An earlier receipt of an upload's file as reuse compares it: each field
/// of `Proxiima.Citations.reuseFields` it shares with the upload, and
/// whether it holds its bytes at its mint's canonical key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one observation per input of the ledger decision"
)]
pub struct ReuseCandidate {
    pub owner: bool,
    pub cited_blob: bool,
    pub object_store: bool,
    pub bucket: bool,
    pub sha256: bool,
    pub byte_length: bool,
    pub held: bool,
}

/// What a completing upload does with one earlier receipt.
/// `Proxiima.Citations.ReuseAction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReuseAction {
    Mount,
    KeepOwn,
    RefuseIntegrity,
}

impl ReuseCandidate {
    // `Proxiima.Citations.reuseAction`.
    #[must_use]
    pub const fn action(self, verified: bool) -> ReuseAction {
        let Self {
            owner,
            cited_blob,
            object_store,
            bucket,
            sha256,
            byte_length,
            held,
        } = self;
        if owner && cited_blob && held && !(sha256 && byte_length) {
            ReuseAction::RefuseIntegrity
        } else if owner
            && cited_blob
            && object_store
            && bucket
            && sha256
            && byte_length
            && held
            && verified
        {
            ReuseAction::Mount
        } else {
            ReuseAction::KeepOwn
        }
    }
}

/// One earlier receipt of an upload's file, with the payload it names.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one observation per input of the ledger decision, as SQL answers them"
)]
pub struct EarlierReceipt {
    /// The earlier receipt.
    pub upload_id: Uuid,
    /// The upload that minted its payload.
    pub mint: Uuid,
    pub same_owner: bool,
    pub same_blob: bool,
    pub same_store: bool,
    pub same_bucket: bool,
    pub same_sha256: bool,
    pub same_length: bool,
    pub held: bool,
}

impl EarlierReceipt {
    #[must_use]
    pub const fn candidate(&self) -> ReuseCandidate {
        ReuseCandidate {
            owner: self.same_owner,
            cited_blob: self.same_blob,
            object_store: self.same_store,
            bucket: self.same_bucket,
            sha256: self.same_sha256,
            byte_length: self.same_length,
            held: self.held,
        }
    }
}

/// The earlier receipts of the staged upload `upload_id`'s file, by the
/// upload that minted their payload and then by receipt, each compared with
/// the upload on `Proxiima.Citations.reuseFields`. The file is the owner's
/// uploaded-blob row of the staged BLAKE3, so the cited blob, its schema
/// included, selects the receipts; one of an unstaged upload has none.
///
/// A receipt without a SHA-256 has no evidence to compare: it is neither
/// a payload to mount nor a contradiction, and the upload keeps its own
/// object beside it. Only a SHA-256 or length that is recorded and differs
/// is refused.
///
/// # Errors
///
/// A storage error when the read fails.
pub async fn earlier_receipts(
    connection: &mut sqlx::PgConnection,
    owner: &OwnerId,
    upload_id: Uuid,
) -> Result<Vec<EarlierReceipt>, StorageError> {
    sqlx::query_as(
        "SELECT c.upload_id,
                coalesce(c.mounted_from_upload_id, c.upload_id) AS mint,
                c.owner_id = me.owner_id AS same_owner,
                c.blob_id = b.blob_id AS same_blob,
                c.object_store = me.object_store AS same_store,
                c.bucket = me.bucket AS same_bucket,
                coalesce(c.sha256 = me.sha256, false) AS same_sha256,
                c.expected_byte_len = me.expected_byte_len AS same_length,
                (c.status = 'completed' AND c.not_carried IS NULL
                 AND c.object_key = $3::text
                     || coalesce(c.mounted_from_upload_id, c.upload_id)::text) AS held
           FROM proxiima_core.blob_uploads me
           JOIN proxiima_core.blob b
             ON b.owner_id = me.owner_id AND b.schema_id = $4
            AND b.content_hash = me.content_hash
           JOIN proxiima_core.blob_uploads c ON c.blob_id = b.blob_id
          WHERE me.owner_id = $1 AND me.upload_id = $2 AND c.upload_id <> me.upload_id
            AND octet_length(c.sha256) = 32
          ORDER BY mint, c.upload_id",
    )
    .bind(owner.into_inner())
    .bind(upload_id)
    .bind(crate::access::upload_keys::CANONICAL_PREFIX)
    .bind(proxiima_core::UPLOADED_BLOB_SCHEMA_ID)
    .fetch_all(connection)
    .await
    .map_err(map_err)
}

/// The refusal for an earlier receipt of the same file, and so the same
/// BLAKE3, that records other bytes.
#[must_use]
pub fn integrity_refusal(receipt: &EarlierReceipt) -> StorageError {
    StorageError::ConstraintViolation(format!(
        "upload {} of this file records another SHA-256 or length; the file's receipts \
         contradict each other",
        receipt.upload_id
    ))
}

/// What a settled completion did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    /// The bucket whose transfer key is now expendable.
    pub bucket: String,
    /// Debts the completion wrote: the upload's own object, when it mounted
    /// an earlier payload.
    pub owed: Vec<crate::verbs::forget::ColdPurgeEntry>,
}

/// The upload row a completion locks.
#[derive(sqlx::FromRow)]
struct LockedUpload {
    bucket: String,
    object_store: String,
    object_key: String,
    status: UploadStatus,
    blob_id: Option<Uuid>,
    content_hash: Option<Vec<u8>>,
    not_carried: Option<String>,
}

/// Publish an upload on the caller's transaction.
///
/// Shared by cited Fact admission and direct blob-port completion. Takes the
/// owner fence, the canonical keys of the upload and of any payload it
/// mounts, the upload row and then its cited file's row, in that order
/// (`Proxiima.Citations.publicationLockOrder`); the file's row serializes
/// completions of one file. It verifies the staged hash against the
/// owner-scoped cited object and settles the proposal
/// (`Proxiima.Citations.settleProposal`): a mount completes the receipt on
/// the verified payload and owes the upload's own object in this commit; an
/// own completion keeps it. A proposal that no longer matches what the
/// locks show writes nothing and is refused
/// [`StorageRule::ReuseProposalStale`]. Completed replays perform no write
/// and read no proposal. No transaction control or object I/O.
///
/// The debt needs no question across owners: the key given up is the
/// pending upload's own canonical key, which no other receipt claims, since
/// a pending upload is never transferred or mounted. Abort and expiry owe
/// the same key from the owner's transaction on the same argument.
///
/// # Errors
/// [`StorageError::Conflict`] for an aborted or expired upload (one outcome
/// per upload). Refuses absent uploads, unstaged or mismatched bytes,
/// contradictory completed objects and receipts of the file that record
/// other bytes. Database faults retain their storage error class.
pub async fn complete_upload_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    upload_id: Uuid,
    cited_object_id: Uuid,
    reuse: &ReuseProposal,
) -> Result<Completion, StorageError> {
    // `Proxiima.Citations.publicationLockOrder`.
    let own_key = proxiima_core::citations::uploaded_blob_object_key(upload_id);
    crate::access::fences::lock_owner_fence_shared_tx(tx, owner).await?;
    crate::access::fences::lock_object_keys_tx(tx, &completion_fence_keys(upload_id, reuse))
        .await?;
    let LockedUpload {
        bucket,
        object_store,
        object_key,
        status,
        blob_id,
        content_hash: hash,
        not_carried,
    } = sqlx::query_as(
        "SELECT bucket, object_store, object_key, status, blob_id, content_hash, not_carried
               FROM proxiima_core.blob_uploads
              WHERE owner_id = $1 AND upload_id = $2
              FOR UPDATE",
    )
    .bind(owner.into_inner())
    .bind(upload_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_err)?
    .ok_or_else(|| StorageError::ConstraintViolation("upload not found for Owner".into()))?;

    // A receipt an owner import wrote without its bytes completes nothing:
    // the file is uploaded again.
    if not_carried.is_some() {
        return Err(StorageError::Conflict(
            "the upload was imported without its bytes; upload the file again".into(),
        ));
    }
    if status != UploadStatus::Pending {
        // Completed replays the same object; aborted and expired are final.
        finish_transition_decision(status, blob_id, cited_object_id, 0)?;
        return Ok(Completion {
            bucket,
            owed: Vec::new(),
        });
    }
    let hash = hash
        .as_deref()
        .filter(|hash| hash.len() == 32)
        .ok_or_else(|| {
            StorageError::ConstraintViolation(
                "upload has no exact staged content identity; restage before finish".into(),
            )
        })?;
    if object_key != own_key {
        return Err(StorageError::ConstraintViolation(
            "upload does not record its own staged object; restage before finish".into(),
        ));
    }
    sqlx::query_scalar::<_, Vec<u8>>(
        "SELECT content_hash FROM proxiima_core.blob
          WHERE blob_id = $1 AND owner_id = $2
            AND schema_id = $3 AND content_hash = $4
          FOR NO KEY UPDATE",
    )
    .bind(cited_object_id)
    .bind(owner.into_inner())
    .bind(proxiima_core::UPLOADED_BLOB_SCHEMA_ID)
    .bind(hash)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_err)?
    .ok_or_else(|| {
        StorageError::ConstraintViolation(
            "cited object does not match the staged upload content identity".into(),
        )
    })?;

    let (changed, owed) = settle_locked_proposal(
        tx,
        owner,
        upload_id,
        cited_object_id,
        reuse,
        (&object_store, &bucket),
        &own_key,
    )
    .await?;
    finish_transition_decision(status, blob_id, cited_object_id, changed)?;
    Ok(Completion { bucket, owed })
}

/// Settle the proposal of the pending upload `upload_id` whose row and
/// cited file the caller has locked, and write the completion. Returns the
/// rows the guarded update changed and what it owes.
async fn settle_locked_proposal(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    upload_id: Uuid,
    cited_object_id: Uuid,
    reuse: &ReuseProposal,
    (store, bucket): (&str, &str),
    own_key: &str,
) -> Result<(u64, Vec<crate::verbs::forget::ColdPurgeEntry>), StorageError> {
    // Bytes verified at another endpoint or bucket say nothing about this
    // receipt's: refuse before giving up its own object.
    if let ReuseProposal::Mount(payload) = reuse
        && (payload.object_store().as_str() != store || payload.bucket() != bucket)
    {
        return Err(StorageError::ConstraintViolation(format!(
            "the payload was verified in object store {} bucket {}; upload {upload_id} is in \
             object store {store} bucket {bucket}",
            payload.object_store(),
            payload.bucket(),
        )));
    }
    // Read after the file's row lock, in a fresh statement: every completion
    // of the file that committed before this one is visible.
    let earlier = earlier_receipts(tx.as_mut(), owner, upload_id).await?;
    if let Some(contradiction) = earlier
        .iter()
        .find(|receipt| receipt.candidate().action(true) == ReuseAction::RefuseIntegrity)
    {
        return Err(integrity_refusal(contradiction));
    }
    let payloads = earlier
        .iter()
        .filter(|receipt| receipt.candidate().action(true) == ReuseAction::Mount);
    let (kind, witness_holds, unseen_payload) = match reuse {
        ReuseProposal::Mount(payload) => (
            ProposalKind::Mount,
            payloads.clone().any(|receipt| {
                receipt.upload_id == payload.witness() && receipt.mint == payload.mint()
            }),
            false,
        ),
        ReuseProposal::Own { failed } => (
            ProposalKind::Own,
            false,
            payloads
                .clone()
                .any(|receipt| !failed.contains(&receipt.mint)),
        ),
        ReuseProposal::KeepOwn => (ProposalKind::KeepOwn, false, false),
    };
    let (changed, owed) = match (settle_proposal(kind, witness_holds, unseen_payload), reuse) {
        (ProposalSettlement::Refresh, _) => {
            return Err(StorageError::Refused {
                rule: StorageRule::ReuseProposalStale,
                detail: "an earlier upload of this file completed or ended since the proposal"
                    .into(),
            });
        }
        (ProposalSettlement::Mount, ReuseProposal::Mount(payload)) => {
            let changed = sqlx::query(
                "UPDATE proxiima_core.blob_uploads
                    SET object_key = $1, status = 'completed', blob_id = $2, completed_at = now(),
                        mounted_from_upload_id = $5, etag = $6, reused_here = true
                  WHERE owner_id = $3 AND upload_id = $4 AND status = 'pending'",
            )
            .bind(proxiima_core::citations::uploaded_blob_object_key(
                payload.mint(),
            ))
            .bind(cited_object_id)
            .bind(owner.into_inner())
            .bind(upload_id)
            .bind(payload.mint())
            .bind(payload.etag())
            .execute(&mut **tx)
            .await
            .map_err(map_err)?
            .rows_affected();
            (
                changed,
                owe_relinquished_key(tx, store, owner, own_key).await?,
            )
        }
        (ProposalSettlement::Own, _) => {
            let changed = sqlx::query(
                "UPDATE proxiima_core.blob_uploads
                    SET object_key = $1, status = 'completed', blob_id = $2, completed_at = now()
                  WHERE owner_id = $3 AND upload_id = $4 AND status = 'pending'",
            )
            .bind(own_key)
            .bind(cited_object_id)
            .bind(owner.into_inner())
            .bind(upload_id)
            .execute(&mut **tx)
            .await
            .map_err(map_err)?
            .rows_affected();
            (changed, Vec::new())
        }
        (ProposalSettlement::Mount, ReuseProposal::Own { .. } | ReuseProposal::KeepOwn) => {
            return Err(StorageError::Internal(
                "an own proposal settled as a mount".into(),
            ));
        }
    };
    Ok((changed, owed))
}

/// Owe the canonical object a completion gave up for an earlier payload, in
/// its own transaction (`Proxiima.ObjectMaintenance.a_reused_receipt_owes_but_does_not_claim_its_own_key`).
async fn owe_relinquished_key(
    tx: &mut Transaction<'_, Postgres>,
    store: &str,
    owner: &OwnerId,
    key: &str,
) -> Result<Vec<crate::verbs::forget::ColdPurgeEntry>, StorageError> {
    let (object_key, object_store): (String, String) = sqlx::query_as(
        "INSERT INTO proxiima_core.cold_purge_pending (object_key, owner_id, object_store)
         VALUES ($1, $2, $3)
         ON CONFLICT (object_store, object_key) DO UPDATE
            SET enqueued_at = now(), next_attempt_at = now()
         RETURNING object_key, object_store",
    )
    .bind(key)
    .bind(owner.into_inner())
    .bind(store)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(vec![crate::verbs::forget::ColdPurgeEntry {
        object_key,
        object_store,
    }])
}

/// Refuse a transfer while upload publication can still attach one of the
/// cited blobs of the series of `handles` to its source-owned locator.
pub(super) async fn ensure_series_uploads_published(
    tx: &mut Transaction<'_, Postgres>,
    handles: &[uuid::Uuid],
    from_id: uuid::Uuid,
) -> Result<(), StorageError> {
    // Staged rows can still await publication by a direct blob-port caller
    // or an older host. Engine completion publishes its upload row in the
    // Fact transaction. Refuse a transfer while another staged row could
    // later attach this blob under the source owner.
    // The ordinary fence is identity- and series-scoped: an abandoned prepare
    // has no content identity, and an unrelated staged upload cannot claim
    // this series. The one exception is a row staged before 0007: it has a
    // canonical locator and SHA-256 witness but no BLAKE3 column to relate it
    // to a cited blob. That ambiguous upgrade state must fence the owner until
    // a completion retry re-hashes it; otherwise transfer can move the Fact's
    // blob before completion attaches the source upload row.
    let unpublished_upload: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
               FROM proxiima_core.blob_uploads u
               JOIN proxiima_core.blob b
                 ON b.owner_id = u.owner_id
                AND b.schema_id = 'core/uploaded-blob-v1'
                AND b.content_hash = u.content_hash
              WHERE u.owner_id = $1
                AND u.content_hash IS NOT NULL
                AND b.blob_id IN (
                    SELECT m.blob_id
                      FROM proxiima_core.memory_including_forgotten m
                     WHERE m.handle = ANY($2::uuid[])
                       AND m.owner_id = $1
                       AND m.blob_id IS NOT NULL
                )
                AND (
                    u.status = 'pending'
                    OR (u.status = 'completed' AND u.blob_id IS NULL)
                    OR (
                        u.status IN ('aborted', 'expired')
                        AND NOT EXISTS (
                            SELECT 1
                              FROM proxiima_core.blob_uploads p
                             WHERE p.owner_id = $1
                               AND p.blob_id = b.blob_id
                               AND p.status = 'completed'
                               AND p.completed_at IS NOT NULL
                               AND p.content_hash = b.content_hash
                               AND octet_length(p.sha256) = 32
                               AND p.expected_byte_len >= 0
                               AND btrim(p.bucket) <> ''
                               AND btrim(p.filename) <> ''
                               AND btrim(p.mime) <> ''
                               AND p.object_key = $3::text || COALESCE(
                                   p.mounted_from_upload_id, p.upload_id
                               )::text
                        )
                    )
                )
         ) OR EXISTS (
             SELECT 1
               FROM proxiima_core.blob_uploads u
              WHERE u.owner_id = $1
                AND u.content_hash IS NULL
                AND u.status = 'pending'
                AND u.completed_at IS NULL
                AND octet_length(u.sha256) = 32
                AND u.expected_byte_len >= 0
                AND btrim(u.bucket) <> ''
                AND btrim(u.filename) <> ''
                AND btrim(u.mime) <> ''
                AND u.object_key = $3::text || COALESCE(
                    u.mounted_from_upload_id, u.upload_id
                )::text
         )",
    )
    .bind(from_id)
    .bind(handles)
    .bind(super::upload_keys::CANONICAL_PREFIX)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_err)?;
    if unpublished_upload {
        return Err(StorageError::Conflict(
            "owner has an upload whose publication is not complete".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod reuse_decision_tests {
    use super::{ProposalKind, ProposalSettlement, ReuseAction, ReuseCandidate, settle_proposal};

    fn vectors(rule: &str) -> Vec<serde_json::Value> {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        vectors[rule].as_array().expect("rule vectors").clone()
    }

    fn flags(row: &serde_json::Value) -> Vec<bool> {
        row["in"]
            .as_array()
            .expect("inputs")
            .iter()
            .filter_map(serde_json::Value::as_bool)
            .collect()
    }

    /// `Proxiima.Citations.reuseAction` over every input, against the
    /// selector the proposal and the completion both use. The ledger proves
    /// `Proxiima.Citations.reuse_iff_verified_local_match` and
    /// `Proxiima.Citations.reuse_stays_in_one_owner_store_and_file` of it.
    #[test]
    fn reuse_actions_match_ledger_vectors() {
        let rows = vectors("Proxiima.Citations.reuseAction");
        assert_eq!(rows.len(), 256);
        for row in rows {
            let f = flags(&row);
            let candidate = ReuseCandidate {
                owner: f[0],
                cited_blob: f[1],
                object_store: f[2],
                bucket: f[3],
                sha256: f[4],
                byte_length: f[5],
                held: f[6],
            };
            let action = match candidate.action(f[7]) {
                ReuseAction::Mount => "mount",
                ReuseAction::KeepOwn => "keepOwn",
                ReuseAction::RefuseIntegrity => "refuseIntegrity",
            };
            assert_eq!(row["out"], action, "{f:?}");
        }
    }

    /// `Proxiima.Citations.settleProposal` over every input
    /// (`Proxiima.Citations.a_changed_observation_refreshes`,
    /// `Proxiima.Citations.keeping_the_own_object_never_refreshes`).
    #[test]
    fn proposal_settlements_match_ledger_vectors() {
        let rows = vectors("Proxiima.Citations.settleProposal");
        assert_eq!(rows.len(), 12);
        for row in rows {
            let kind = match row["in"][0].as_str() {
                Some("mount") => ProposalKind::Mount,
                Some("own") => ProposalKind::Own,
                Some("keepOwn") => ProposalKind::KeepOwn,
                other => panic!("unknown proposal {other:?}"),
            };
            let f = flags(&row);
            let settled = match settle_proposal(kind, f[0], f[1]) {
                ProposalSettlement::Mount => "mount",
                ProposalSettlement::Own => "own",
                ProposalSettlement::Refresh => "refresh",
            };
            assert_eq!(row["out"], settled, "{}", row["in"]);
        }
    }
}

#[cfg(test)]
#[path = "upload_completion_pg_tests.rs"]
mod upload_completion_pg_tests;
