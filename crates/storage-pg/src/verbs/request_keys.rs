//! Tool `idempotency_key` request ledger, stored in `proxiima_core.ingest_keys`
//! under source `core/key/<scope>`.

use std::collections::{BTreeMap, BTreeSet};

use proxiima_core::verbs::fact_ingest::FactIngestOutcome;
use proxiima_core::verbs::idempotency::{
    ExistingHandle, KeyConflict, KeyVerdict, RequestKey, judge,
};
use proxiima_core::{MemoryId, OwnerId, StorageError};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::error::{internal, map_err};

/// Replay answer from the request ledger.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct RequestReplay {
    /// Admission `t` (= `memory_id`).
    pub memory_id: Uuid,
    /// Series handle.
    pub handle: Uuid,
    pub forgotten: bool,
    /// The object the admission cites, a forgotten one's too.
    pub cited_object_id: Option<Uuid>,
}

impl From<RequestReplay> for FactIngestOutcome {
    fn from(replay: RequestReplay) -> Self {
        Self {
            receipt_id: None,
            memory_id: MemoryId::new(replay.memory_id),
            handle: replay.handle,
            idempotent_replay: true,
            cited_object_id: replay.cited_object_id,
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
    one(judge_requests(tx, owner, &[request]).await?)
}

/// One keyed request's verdict, or the conflict that refuses it.
pub(crate) type Judged = Result<KeyVerdict<RequestReplay>, KeyConflict>;

fn one(judged: Vec<Judged>) -> Result<KeyVerdict<RequestReplay>, StorageError> {
    judged
        .into_iter()
        .next()
        .ok_or_else(|| internal("a judged request has no verdict".to_owned()))?
        .map_err(Into::into)
}

/// Judge keyed requests against the retained admissions, one verdict per
/// request in their order.
pub(crate) async fn judge_requests(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    requests: &[&RequestKey],
) -> Result<Vec<Judged>, StorageError> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    let owner_id = owner.into_inner();
    // A memory can go between the two reads of `stored_requests`: an erase
    // frees its key in the same transaction, and a schema evolution gives the
    // key to another memory. The ledger read once more tells which.
    let mut found = match stored_requests(tx, owner_id, requests).await? {
        Some(found) => found,
        None => stored_requests(tx, owner_id, requests)
            .await?
            .ok_or_else(|| {
                StorageError::Retryable("the memories of request keys keep moving".into())
            })?,
    };
    Ok((1..)
        .zip(requests)
        .map(|(n, request)| judge(found.remove(&n), request.key()))
        .collect())
}

/// What the ledger retains for `requests`, by their place from 1: the
/// admission a claimed one names, and whether its fingerprint is the same.
/// None when a memory it names is gone.
async fn stored_requests(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    requests: &[&RequestKey],
) -> Result<Option<BTreeMap<i64, (RequestReplay, bool)>>, StorageError> {
    let sources: Vec<String> = requests.iter().map(|r| r.scope().ledger_source()).collect();
    let request_rows: Vec<String> = requests.iter().map(|r| r.request_row_key()).collect();
    let fingerprint_rows: Vec<String> = requests.iter().map(|r| r.fingerprint_row_key()).collect();
    let claimed: Vec<(i64, Uuid, bool)> = sqlx::query_as(
        "SELECT asked.n, request.t, fingerprint.t IS NOT NULL
           FROM unnest($2::text[], $3::text[], $4::text[]) WITH ORDINALITY
                AS asked(source, request, fingerprint, n)
           JOIN proxiima_core.ingest_keys request
             ON request.owner_id = $1 AND request.source_id = asked.source
            AND request.ingest_key = asked.request
           LEFT JOIN proxiima_core.ingest_keys fingerprint
             ON fingerprint.owner_id = $1 AND fingerprint.source_id = asked.source
            AND fingerprint.ingest_key = asked.fingerprint AND fingerprint.t = request.t",
    )
    .bind(owner_id)
    .bind(&sources)
    .bind(&request_rows)
    .bind(&fingerprint_rows)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    if claimed.is_empty() {
        return Ok(Some(BTreeMap::new()));
    }
    #[cfg(test)]
    crate::pause_point::reach(crate::pause_point::AFTER_LEDGER_READ, owner_id).await;
    let replays = request_replays(tx, owner_id, claimed.iter().map(|row| row.1)).await?;
    Ok(claimed
        .into_iter()
        .map(|(n, t, fingerprint_matches)| {
            Some((n, (replays.get(&t).cloned()?, fingerprint_matches)))
        })
        .collect())
}

/// The admissions at `ts`, forgotten ones included.
async fn request_replays(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    ts: impl Iterator<Item = Uuid>,
) -> Result<BTreeMap<Uuid, RequestReplay>, StorageError> {
    let ts: Vec<Uuid> = ts.collect();
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?;
    let rows: Result<Vec<RequestReplay>, StorageError> = sqlx::query_as(
        "SELECT t AS memory_id, handle, forgotten_at IS NOT NULL AS forgotten,
                blob_id AS cited_object_id
           FROM proxiima_core.memory_including_forgotten
          WHERE t = ANY($1::uuid[]) AND owner_id = $2",
    )
    .bind(&ts)
    .bind(owner_id)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err);
    let rows = lifecycle.finish(tx.as_mut(), rows).await?;
    Ok(rows.into_iter().map(|row| (row.memory_id, row)).collect())
}

/// Claim both ledger rows for a freshly admitted `t`
/// ([`claim_requests`]).
pub(crate) async fn claim_request(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    request: &RequestKey,
    t: Uuid,
) -> Result<KeyVerdict<RequestReplay>, StorageError> {
    one(claim_requests(tx, owner, &[(request, t)]).await?)
}

/// Claim both ledger rows of each freshly admitted `t`, under the fence of
/// the ledger's source that its preparation took. A request that lost its
/// race is judged again and answers the concurrent verdict instead of
/// admitting twice.
pub(crate) async fn claim_requests(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    claims: &[(&RequestKey, Uuid)],
) -> Result<Vec<Judged>, StorageError> {
    if claims.is_empty() {
        return Ok(Vec::new());
    }
    // In key order, so two sets that share keys wait for each other's rows
    // in one order.
    let mut rows: Vec<(String, String, String, Uuid)> = claims
        .iter()
        .map(|&(request, t)| {
            (
                request.scope().ledger_source(),
                request.request_row_key(),
                request.fingerprint_row_key(),
                t,
            )
        })
        .collect();
    rows.sort_unstable();
    let ts: Vec<Uuid> = rows.iter().map(|row| row.3).collect();
    let sources: Vec<&str> = rows.iter().map(|row| row.0.as_str()).collect();
    let request_rows: Vec<&str> = rows.iter().map(|row| row.1.as_str()).collect();
    let fingerprint_rows: Vec<&str> = rows.iter().map(|row| row.2.as_str()).collect();

    // The fingerprint row follows a claimed request row, never a lost one.
    let claimed: BTreeSet<Uuid> = sqlx::query_scalar(
        "WITH asked AS (
             SELECT * FROM unnest($2::text[], $3::text[], $4::text[], $5::uuid[])
                 AS asked(source_id, request, fingerprint, t)
         ),
         request AS (
             INSERT INTO proxiima_core.ingest_keys (owner_id, source_id, ingest_key, t)
             SELECT $1, source_id, request, t FROM asked
             ON CONFLICT (owner_id, source_id, ingest_key) DO NOTHING
             RETURNING t
         ),
         fingerprint AS (
             INSERT INTO proxiima_core.ingest_keys (owner_id, source_id, ingest_key, t)
             SELECT $1, asked.source_id, asked.fingerprint, asked.t
               FROM asked JOIN request USING (t)
             ON CONFLICT (owner_id, source_id, ingest_key) DO NOTHING
         )
         SELECT t FROM request",
    )
    .bind(owner.into_inner())
    .bind(&sources)
    .bind(&request_rows)
    .bind(&fingerprint_rows)
    .bind(&ts)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?
    .into_iter()
    .collect();

    // A concurrent claim uses the same `Proxiima.Admission.requestVerdict`.
    let lost: Vec<&RequestKey> = claims
        .iter()
        .filter(|(_, t)| !claimed.contains(t))
        .map(|&(request, _)| request)
        .collect();
    let mut lost = judge_requests(tx, owner, &lost).await?.into_iter();
    claims
        .iter()
        .map(|(_, t)| {
            if claimed.contains(t) {
                return Ok(Ok(KeyVerdict::Fresh));
            }
            match lost.next() {
                Some(Ok(KeyVerdict::Fresh)) => Err(StorageError::Retryable(
                    "the key a request lost was freed again".into(),
                )),
                Some(verdict) => Ok(verdict),
                None => Err(internal("a lost request has no verdict".to_owned())),
            }
        })
        .collect()
}
