//! Tool `idempotency_key` request ledger, stored in `proxiima_core.ingest_keys`
//! under source `core/key/<scope>`.

use proxiima_core::verbs::fact_ingest::FactIngestOutcome;
use proxiima_core::verbs::idempotency::{
    ExistingHandle, KeyConflict, KeyVerdict, RequestKey, judge,
};
use proxiima_core::{MemoryId, OwnerId, StorageError};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::error::{internal, map_err};

/// Replay answer from the request ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestReplay {
    /// Admission `t` (= `memory_id`).
    pub memory_id: Uuid,
    /// Series handle.
    pub handle: Uuid,
    pub forgotten: bool,
}

impl From<RequestReplay> for FactIngestOutcome {
    fn from(replay: RequestReplay) -> Self {
        Self {
            receipt_id: None,
            memory_id: MemoryId::new(replay.memory_id),
            handle: replay.handle,
            idempotent_replay: true,
            cited_object_id: None,
            forgotten: replay.forgotten,
            displaced: None,
        }
    }
}

impl ExistingHandle for RequestReplay {
    fn as_existing_uuid(&self) -> Uuid {
        self.memory_id
    }
}

/// Judge a keyed request against the retained admission.
pub(crate) async fn judge_request(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    request: &RequestKey,
) -> Result<KeyVerdict<RequestReplay>, StorageError> {
    let owner_id = owner.into_inner();
    let source = request.scope().ledger_source();
    let request_row = request.request_row_key();
    let fingerprint_row = request.fingerprint_row_key();

    let Some(t): Option<Uuid> = sqlx::query_scalar(
        "SELECT t FROM proxiima_core.ingest_keys
          WHERE owner_id = $1 AND source_id = $2 AND ingest_key = $3",
    )
    .bind(owner_id)
    .bind(&source)
    .bind(&request_row)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?
    else {
        return judge(None, request.key()).map_err(conflict_to_storage);
    };

    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?;
    let row: Result<Option<(Uuid, bool)>, StorageError> = sqlx::query_as(
        "SELECT handle, forgotten_at IS NOT NULL
           FROM proxiima_core.memory_including_forgotten
          WHERE t = $1 AND owner_id = $2",
    )
    .bind(t)
    .bind(owner_id)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err);
    let Some((series_handle, forgotten)) = lifecycle.finish(tx.as_mut(), row).await? else {
        // A concurrent person-deletion may have erased the turn and moved its
        // key digest into `erased_utterance_key` between the two reads.
        if super::erased_conversations::is_erased_utterance_request(tx, owner_id, request).await? {
            return Err(StorageError::Refused {
                rule: proxiima_core::StorageRule::UtteranceErased,
                detail: "utterance key was erased by its person".into(),
            });
        }
        return Err(internal(format!(
            "request key claims t {t} with no memory row"
        )));
    };

    let fingerprint_matches: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM proxiima_core.ingest_keys
              WHERE owner_id = $1 AND source_id = $2 AND ingest_key = $3 AND t = $4
         )",
    )
    .bind(owner_id)
    .bind(&source)
    .bind(&fingerprint_row)
    .bind(t)
    .fetch_one(tx.as_mut())
    .await
    .map_err(map_err)?;

    let replay = RequestReplay {
        memory_id: t,
        handle: series_handle,
        forgotten,
    };
    judge(Some((replay, fingerprint_matches)), request.key()).map_err(conflict_to_storage)
}

/// Claim both ledger rows for a freshly admitted `t`, under the fence of the
/// ledger's source that its preparation took. On a race, re-judges and
/// returns the concurrent verdict instead of admitting twice.
pub(crate) async fn claim_request(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    request: &RequestKey,
    t: Uuid,
) -> Result<KeyVerdict<RequestReplay>, StorageError> {
    let owner_id = owner.into_inner();
    let source = request.scope().ledger_source();

    let request_row = request.request_row_key();
    let fingerprint_row = request.fingerprint_row_key();

    // The fingerprint row follows a claimed request row, never a lost one.
    let claimed: bool = sqlx::query_scalar(
        "WITH request AS (
             INSERT INTO proxiima_core.ingest_keys (owner_id, source_id, ingest_key, t)
             VALUES ($1, $2, $3, $5)
             ON CONFLICT (owner_id, source_id, ingest_key) DO NOTHING
             RETURNING owner_id, source_id, t
         ),
         fingerprint AS (
             INSERT INTO proxiima_core.ingest_keys (owner_id, source_id, ingest_key, t)
             SELECT owner_id, source_id, $4, t FROM request
             ON CONFLICT (owner_id, source_id, ingest_key) DO NOTHING
         )
         SELECT EXISTS (SELECT 1 FROM request)",
    )
    .bind(owner_id)
    .bind(&source)
    .bind(&request_row)
    .bind(&fingerprint_row)
    .bind(t)
    .fetch_one(tx.as_mut())
    .await
    .map_err(map_err)?;

    // A concurrent claim uses the same `Proxiima.Admission.requestVerdict`.
    if !claimed {
        return judge_request(tx, owner, request).await;
    }
    Ok(KeyVerdict::Fresh)
}

fn conflict_to_storage(conflict: KeyConflict) -> StorageError {
    StorageError::IdempotencyConflict {
        request_id: conflict.key,
        existing: Some(conflict.existing),
    }
}
