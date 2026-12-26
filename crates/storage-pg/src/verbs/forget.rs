//! Forget / erase.
#![allow(clippy::missing_errors_doc, clippy::doc_markdown)]

use proxiima_core::count_u64;
use std::collections::BTreeSet;

use proxiima_core::owner_inverse::OwnerSurfaces;
use proxiima_core::spiice::ForgetLeg;
use proxiima_core::{
    ColdObjectStore, ObjectCallDeadline, ObjectStoreId, OwnerId, PgIdent, PurgeDeleted, SqlText,
    StorageError,
};

use crate::access::fences::lock_owner_fence_shared_tx;
use crate::access::upload_keys::{
    CANONICAL_PREFIX, TRANSFER_PREFIX, other_upload_implies_key_sql, upload_implied_keys_sql,
};
use crate::verbs::maintenance::PurgeBackoff;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::error::map_err;
use crate::pg_enums::PgMemoryKind;
use crate::sidecars::PgSidecarRegistryFrozen;

/// The in-process purge stub dev and test hosts wire when no object store
/// is configured. It is [`ObjectStoreId::memory`], so it drains only debts it
/// was handed and never an S3 store's.
#[derive(Debug, Default)]
pub struct MemoryColdStore;

static MEMORY_STORE_ID: std::sync::LazyLock<ObjectStoreId> =
    std::sync::LazyLock::new(ObjectStoreId::memory);

#[async_trait::async_trait]
impl ColdObjectStore for MemoryColdStore {
    fn store_id(&self) -> &ObjectStoreId {
        // This cannot be an S3 store. A host that boots without its S3
        // configuration must not acknowledge that store's durable debts.
        &MEMORY_STORE_ID
    }

    async fn delete(&self, _key: &str) -> Result<PurgeDeleted, StorageError> {
        Ok(PurgeDeleted::Absent)
    }
}

/// The rows a lifecycle call may reach: one owner's, of every stored Memory
/// kind up to the permit's write limit. Forget and restore see rows in
/// either state, so this is where the rule narrows their rows.
#[derive(Debug, Clone)]
pub(crate) struct Reach {
    owner_id: Uuid,
    kinds: Vec<PgMemoryKind>,
}

impl Reach {
    pub(crate) fn of(permit: &proxiima_core::storage_ports::OwnerWritePermit) -> Self {
        Self {
            owner_id: permit.owner().into_inner(),
            kinds: kinds_within(permit.authority().memory_limit()),
        }
    }
}

/// The stored Memory kinds at or below `limit`; none without a limit.
pub(crate) fn kinds_within(limit: Option<proxiima_core::MemoryKind>) -> Vec<PgMemoryKind> {
    proxiima_core::MemoryKind::ALL
        .into_iter()
        .filter(|kind| {
            limit.is_some_and(|limit| proxiima_core::AccessCeiling::covering(limit).allows(*kind))
        })
        .map(PgMemoryKind::from)
        .collect()
}

/// `Proxiima.Payloads.pinnedInverse`. A pinned audit row can outlive its Memory.
fn is_owner_pinned(sidecars: &PgSidecarRegistryFrozen, table: &str) -> bool {
    sidecars.is_owner_pinned_memory_sidecar_table(table)
}

/// Blob objects a committed erase still owes the object store.
///
/// An erase marks each locator in `proxiima_core.cold_purge_pending` inside the
/// transaction that deletes its upload row, and destroys the object only
/// after that transaction commits (`purge_cold_objects_after_commit`).
/// Deleting from inside the transaction loses the object outright when the
/// transaction later rolls back — the locator comes back, the bytes do not —
/// and a crash between commit and destruction leaves a reclaimable mark rather
/// than a row naming nothing.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ColdPurgePlan {
    entries: Vec<ColdPurgeEntry>,
}

/// One debt: the key, and the object store that holds those bytes.
///
/// The store travels with the key because the queue outlives the process
/// that wrote it, and a redeployment may wire another store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColdPurgeEntry {
    pub object_key: String,
    /// The stored [`ObjectStoreId`] text the debt was incurred against.
    pub object_store: String,
}

impl ColdPurgePlan {
    pub(crate) fn from_entries(entries: Vec<ColdPurgeEntry>) -> Self {
        Self { entries }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn entries(&self) -> &[ColdPurgeEntry] {
        &self.entries
    }

    #[must_use]
    pub fn object_keys(&self) -> Vec<String> {
        self.entries
            .iter()
            .map(|entry| entry.object_key.clone())
            .collect()
    }
}

/// Result of one post-commit exact-key purge attempt.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ColdPurgeOutcome {
    pub attempted: u64,
    /// Deleted, or already retired by another drain.
    pub purged: u64,
    /// The key held nothing; the debt is cleared.
    pub absent: u64,
    pub failed: u64,
    /// At least one durable row could not be reconciled. This deliberately
    /// over-reports when object deletion succeeded but the database write did
    /// not: repeating an exact-key delete is safe.
    pub pending: bool,
}

/// Destroy the objects a committed erase marked pending, clearing each
/// mark as its object goes.
///
/// Best effort by construction: the erase is already committed, so a refusing
/// object store cannot undo it. A key whose destruction (or whose mark clear)
/// fails keeps its `cold_purge_pending` row, which is the durable record the
/// drain reads; the failed attempt is recorded so backoff starts at the first
/// failure. Counts reconciled plan entries, including debts already retired
/// by another drain before provider I/O begins.
#[cfg(test)]
pub(crate) async fn purge_cold_objects_after_commit(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    cold: &dyn ColdObjectStore,
    plan: &ColdPurgePlan,
) -> ColdPurgeOutcome {
    purge_cold_objects_after_commit_with_platform(pool, platform, cold, plan).await
}

pub(crate) async fn purge_cold_objects_after_commit_with_platform(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    cold: &dyn ColdObjectStore,
    plan: &ColdPurgePlan,
) -> ColdPurgeOutcome {
    purge_cold_objects_with_backoff(pool, platform, cold, plan, PurgeBackoff::default()).await
}

/// How one debt was discharged.
enum Discharged {
    Removed,
    Absent,
    /// Another drain cleared it before this one looked.
    Retired,
    /// An owner import's lease ended on an object a receipt names: the
    /// debt is cleared and the object stays.
    Kept,
    /// Not this drain's to take yet: an import's lease still runs, another
    /// drain's deletion is in flight, or the debt is not due.
    Deferred,
    /// A live receipt still claims the key: the debt stays, backed off, and
    /// is reported rather than deleted.
    Contested,
}

pub(crate) async fn purge_cold_objects_with_backoff(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    cold: &dyn ColdObjectStore,
    plan: &ColdPurgePlan,
    backoff: PurgeBackoff,
) -> ColdPurgeOutcome {
    let mut outcome = ColdPurgeOutcome {
        attempted: count_u64(plan.entries().len()),
        ..ColdPurgeOutcome::default()
    };
    for entry in plan.entries() {
        let key = entry.object_key.as_str();
        // Only debt for the exact wired store authorizes deletion. Count unmatched debt in the receipt.
        if entry.object_store != cold.store_id().as_str() {
            outcome.failed = outcome.failed.saturating_add(1);
            tracing::warn!(
                key,
                row_store = entry.object_store,
                wired_store = %cold.store_id(),
                "purge debt names an object store this process is not wired to; leaving it queued"
            );
            continue;
        }
        match purge_current_cold_debt(pool, platform, cold, key, backoff).await {
            Ok(Discharged::Removed | Discharged::Retired | Discharged::Kept) => {
                outcome.purged = outcome.purged.saturating_add(1);
            }
            Ok(Discharged::Absent) => outcome.absent = outcome.absent.saturating_add(1),
            Ok(Discharged::Deferred) => {}
            Ok(Discharged::Contested) => {
                outcome.failed = outcome.failed.saturating_add(1);
                tracing::error!(
                    key,
                    store = %cold.store_id(),
                    "purge debt names an object a live receipt still claims; it is kept and not deleted"
                );
            }
            Err(error) => {
                outcome.failed = outcome.failed.saturating_add(1);
                tracing::warn!(
                    %error,
                    key,
                    "object outlives its committed erase; the purge-pending mark stays for retry"
                );
            }
        }
    }
    outcome.pending = outcome.purged.saturating_add(outcome.absent) != outcome.attempted;
    outcome
}

/// A queue row's version, used only for the duration of one provider call.
/// These PostgreSQL stamps are not persistent object or transaction IDs.
/// Chosen over a schema `version` column so the guard needs no migration
/// (AGENTS.md migration policy); a row moved by VACUUM FULL or a HOT update
/// simply fails the compare, which leaves the debt queued for retry.
#[derive(sqlx::FromRow)]
struct ColdPurgeVersion {
    row_xmin: String,
    row_ctid: String,
    /// This drain's claim on the deletion, as it was written.
    claim: String,
}

/// How many of the store's call deadlines one drain's claim on a deletion
/// lasts. The drain sends the deletion only while a whole deadline of its
/// claim is left, and abandons it after that deadline, so the claim outlives
/// every call it made; a drain that stopped mid-deletion leaves the claim to
/// end, and the next drain deletes again.
const PURGE_CLAIM_DEADLINES: u32 = 3;

/// What one drain does with a debt under its lock.
/// `Proxiima.ObjectMaintenance.drainDebt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainDecision {
    /// Not due, or an import's lease still runs, which the debt then waits
    /// out.
    Defer { lease_running: bool },
    /// An import's lease ended on a key a receipt names: clear the debt and
    /// keep the object.
    Keep,
    /// A live receipt claims the key: keep the debt, back it off, report it.
    Contest,
    /// Claim the debt and delete the key.
    Delete,
}

// `Proxiima.ObjectMaintenance.drainDebt`.
#[allow(
    clippy::fn_params_excessive_bools,
    reason = "the four observations the ledger decision takes"
)]
const fn drain_debt(
    due: bool,
    lease_running: bool,
    lease_ended_on_named_key: bool,
    live_claim: bool,
) -> DrainDecision {
    match (due, lease_running, lease_ended_on_named_key, live_claim) {
        (false, lease_running, _, _) | (true, lease_running @ true, _, _) => {
            DrainDecision::Defer { lease_running }
        }
        (true, false, true, _) => DrainDecision::Keep,
        (true, false, false, true) => DrainDecision::Contest,
        (true, false, false, false) => DrainDecision::Delete,
    }
}

/// The failure a contested debt records.
const CONTESTED_DEBT_ERROR: &str = "a live receipt still claims this object; not deleted";

/// What a drain finds on a debt's row, under its lock.
enum DebtClaim {
    Settled(Discharged),
    /// The row this drain claimed, and the instant its claim ends at the
    /// latest, on this process's clock: the clock was read before the
    /// database stamped the claim.
    Claimed {
        version: ColdPurgeVersion,
        ends: tokio::time::Instant,
    },
}

/// Take the debt on `object_key` for one deletion. The row is locked first
/// and read after, on the database's clock: an owner import's commit holds
/// its leases' rows until the receipts it writes are visible, and another
/// drain's claim is on the row this one reads. An import's lease that ended
/// on a key a receipt names is cleared and its object kept.
///
/// A debt whose key a pending or completed receipt of the store still
/// claims, by its mint, is kept, backed off and reported instead of
/// deleted: the enqueue is the liveness decision, and this is its backstop
/// (`Proxiima.ObjectMaintenance.drainDebt`,
/// `Proxiima.ObjectMaintenance.a_claimed_key_is_not_deleted`). The
/// question runs under the platform scope, so it sees every owner's
/// receipts.
async fn claim_cold_debt(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    store: &ObjectStoreId,
    object_key: &str,
    deadline: ObjectCallDeadline,
    backoff: PurgeBackoff,
) -> Result<DebtClaim, StorageError> {
    let claim = deadline.get() * PURGE_CLAIM_DEADLINES;
    let ends = tokio::time::Instant::now() + claim;
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    let locked: Option<i32> = sqlx::query_scalar(
        "SELECT 1
           FROM proxiima_core.cold_purge_pending
          WHERE object_store = $1 AND object_key = $2
            FOR UPDATE",
    )
    .bind(store.as_str())
    .bind(object_key)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?;
    if locked.is_none() {
        // Another drain already retired this entry. A stale plan no longer
        // authorizes deleting whatever may now occupy the same object key,
        // and a debt that arrived since is not locked here: its own drain
        // takes it.
        tx.commit().await.map_err(map_err)?;
        return Ok(DebtClaim::Settled(Discharged::Retired));
    }
    let decision = read_drain_decision(&mut tx, store, object_key).await?;
    let settled = match decision {
        // The locked row cannot have gone; read as retired all the same.
        None => Discharged::Retired,
        Some(DrainDecision::Defer {
            lease_running: false,
        }) => Discharged::Deferred,
        Some(DrainDecision::Contest) => {
            contest_debt(&mut tx, store, object_key, backoff).await?;
            Discharged::Contested
        }
        // A running lease is waited for: its writes may still land.
        Some(DrainDecision::Defer {
            lease_running: true,
        }) => {
            sqlx::query(
                "UPDATE proxiima_core.cold_purge_pending
                    SET next_attempt_at = lease_until
                  WHERE object_store = $1 AND object_key = $2",
            )
            .bind(store.as_str())
            .bind(object_key)
            .execute(tx.as_mut())
            .await
            .map_err(map_err)?;
            Discharged::Deferred
        }
        Some(DrainDecision::Keep) => {
            sqlx::query(
                "DELETE FROM proxiima_core.cold_purge_pending
                  WHERE object_store = $1 AND object_key = $2",
            )
            .bind(store.as_str())
            .bind(object_key)
            .execute(tx.as_mut())
            .await
            .map_err(map_err)?;
            Discharged::Kept
        }
        Some(DrainDecision::Delete) => {
            let version: ColdPurgeVersion = sqlx::query_as(
                "UPDATE proxiima_core.cold_purge_pending
                    SET purge_claimed_until = clock_timestamp() + make_interval(secs => $3),
                        next_attempt_at = clock_timestamp() + make_interval(secs => $3)
                  WHERE object_store = $1 AND object_key = $2
              RETURNING xmin::text AS row_xmin, ctid::text AS row_ctid,
                        purge_claimed_until::text AS claim",
            )
            .bind(store.as_str())
            .bind(object_key)
            .bind(claim.as_secs_f64())
            .fetch_one(tx.as_mut())
            .await
            .map_err(map_err)?;
            tx.commit().await.map_err(map_err)?;
            return Ok(DebtClaim::Claimed { version, ends });
        }
    };
    tx.commit().await.map_err(map_err)?;
    Ok(DebtClaim::Settled(settled))
}

/// What a drain does with the locked debt on `object_key`, read under its
/// lock: whether it is due and free of any other drain's claim, under a
/// running import lease, kept by a receipt that names the key after its
/// lease, or claimed by a live receipt (`Proxiima.ObjectMaintenance.claims`, the
/// same rule an erase asks): its mint's canonical object, the key it records,
/// and an unmounted receipt's own keys, its transfer key in flight included.
/// `None` when the row is gone.
async fn read_drain_decision(
    tx: &mut Transaction<'static, Postgres>,
    store: &ObjectStoreId,
    object_key: &str,
) -> Result<Option<DrainDecision>, StorageError> {
    let (key_kind, key_id) = claimed_key(object_key);
    let state: Option<(bool, bool, bool, bool)> = sqlx::query_as(concat!(
        "SELECT p.next_attempt_at <= clock_timestamp()
                    AND (p.purge_claimed_until IS NULL
                         OR p.purge_claimed_until <= clock_timestamp()),
                COALESCE(p.lease_until > clock_timestamp(), false),
                p.import_lease IS NOT NULL AND EXISTS (
                    SELECT 1 FROM proxiima_core.blob_uploads u
                     WHERE u.object_store = p.object_store
                       AND u.object_key = p.object_key
                ),
                EXISTS (
                    SELECT 1
                      FROM proxiima_core.blob_uploads other
                     CROSS JOIN (SELECT p.object_store AS object_store) u
                     CROSS JOIN (VALUES (p.object_key, $3::text, $4::uuid))
                                AS k(object_key, key_kind, key_id)
                     WHERE other.status IN ('pending', 'completed')
                       AND other.not_carried IS NULL
                       AND ",
        other_upload_implies_key_sql!(),
        "
                )
           FROM proxiima_core.cold_purge_pending p
          WHERE p.object_store = $1 AND p.object_key = $2"
    ))
    .bind(store.as_str())
    .bind(object_key)
    .bind(key_kind)
    .bind(key_id)
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(state.map(
        |(due, lease_running, lease_ended_on_named_key, live_claim)| {
            drain_debt(due, lease_running, lease_ended_on_named_key, live_claim)
        },
    ))
}

/// A debt's key as the claims rule reads it: a canonical or a transfer key
/// with the upload it names, or a key some receipt may only record.
fn claimed_key(object_key: &str) -> (&'static str, Option<Uuid>) {
    let named = |prefix: &str| {
        object_key
            .strip_prefix(prefix)
            .and_then(|id| Uuid::parse_str(id).ok())
    };
    match (named(CANONICAL_PREFIX), named(TRANSFER_PREFIX)) {
        (Some(id), _) => ("objects", Some(id)),
        (None, Some(id)) => ("pending", Some(id)),
        (None, None) => ("recorded", None),
    }
}

/// Keep a debt whose key a live receipt claims, record why, and back it
/// off like a failed delete: it is reported every time it comes due, and an
/// operator resolves it.
async fn contest_debt(
    tx: &mut Transaction<'static, Postgres>,
    store: &ObjectStoreId,
    object_key: &str,
    backoff: PurgeBackoff,
) -> Result<(), StorageError> {
    sqlx::query(
        "UPDATE proxiima_core.cold_purge_pending
            SET attempts = attempts + 1,
                last_attempt_at = now(),
                last_error = $3,
                next_attempt_at = now() + make_interval(secs => LEAST(
                    $4::double precision * power(2::double precision, LEAST(attempts, $6::integer)),
                    $5::double precision))
          WHERE object_store = $1 AND object_key = $2",
    )
    .bind(store.as_str())
    .bind(object_key)
    .bind(CONTESTED_DEBT_ERROR)
    .bind(backoff.base.as_secs_f64())
    .bind(backoff.max.as_secs_f64())
    .bind(proxiima_core::ledger!(
        Proxiima.ObjectMaintenance.purgeBackoffExponentMax
    ))
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

/// End this drain's claim on `object_key`, if it still holds it.
async fn release_cold_claim(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    store: &ObjectStoreId,
    object_key: &str,
    version: &ColdPurgeVersion,
) -> Result<(), StorageError> {
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    sqlx::query(
        "UPDATE proxiima_core.cold_purge_pending
            SET purge_claimed_until = NULL
          WHERE object_store = $1 AND object_key = $2
            AND purge_claimed_until::text = $3",
    )
    .bind(store.as_str())
    .bind(object_key)
    .bind(&version.claim)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    tx.commit().await.map_err(map_err)
}

async fn purge_current_cold_debt(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    cold: &dyn ColdObjectStore,
    object_key: &str,
    backoff: PurgeBackoff,
) -> Result<Discharged, StorageError> {
    let deadline = cold.deadline();
    let (version, ends) = match claim_cold_debt(
        pool,
        platform,
        cold.store_id(),
        object_key,
        deadline,
        backoff,
    )
    .await?
    {
        DebtClaim::Settled(discharged) => return Ok(discharged),
        DebtClaim::Claimed { version, ends } => (version, ends),
    };
    // No database transaction or connection remains held during provider I/O.
    // The claim keeps every other drain and every import's lease off the key
    // until it is settled. A producer may publish bytes and renew this debt
    // while delete is in flight; its new row version must survive our earlier
    // acknowledgement. `Proxiima.ObjectMaintenance.settlePurge`.
    // The deletion is sent only while its whole deadline fits in the claim,
    // so any answer it gets arrives while the claim holds.
    if tokio::time::Instant::now() + deadline.get() > ends {
        return Err(StorageError::Unavailable(format!(
            "the claim on deleting {object_key} ran out before the deletion was sent; \
             the next drain sends it"
        )));
    }
    let deleted = tokio::time::timeout(deadline.get(), cold.delete(object_key))
        .await
        .unwrap_or_else(|_| {
            Err(StorageError::Unavailable(format!(
                "deleting {object_key} outlasted its deadline of {:?}",
                deadline.get()
            )))
        });
    let discharged = match deleted {
        Ok(PurgeDeleted::Absent) | Err(StorageError::NotFound) => Discharged::Absent,
        Ok(_) => Discharged::Removed,
        Err(error) => {
            // A deletion that failed, timed out or lost its answer may still
            // land, so the claim is kept to its end and the debt stays owed:
            // only a definite success settles it. The same version guard as
            // the clear: a debt renewed while the delete was in flight keeps
            // its fresh schedule.
            if let Err(record) = record_purge_failure(
                pool,
                platform,
                cold.store_id(),
                object_key,
                &version,
                backoff,
                &error,
            )
            .await
            {
                tracing::warn!(%record, key = object_key, "could not record a failed purge attempt");
            }
            return Err(error);
        }
    };
    if !clear_cold_purge_pending(pool, platform, cold.store_id(), object_key, &version).await? {
        release_cold_claim(pool, platform, cold.store_id(), object_key, &version).await?;
        return Err(StorageError::Unavailable(format!(
            "cold purge debt for {object_key} changed during deletion; leaving it for retry"
        )));
    }
    Ok(discharged)
}

/// Longest failure text a debt keeps, in bytes.
const MAX_PURGE_ERROR_BYTES: usize =
    proxiima_core::ledger!(Proxiima.ObjectMaintenance.purgeErrorMaxBytes);

/// The diagnostic preserves printable content, replaces control characters with spaces and truncates at a character boundary.
fn purge_error_text(error: &StorageError) -> String {
    let text: String = error
        .to_string()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if text.len() <= MAX_PURGE_ERROR_BYTES {
        return text;
    }
    let mut end = MAX_PURGE_ERROR_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Record one failed attempt and back the debt off, if it is still the
/// version the attempt observed.
async fn record_purge_failure(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    store: &ObjectStoreId,
    object_key: &str,
    version: &ColdPurgeVersion,
    backoff: PurgeBackoff,
    error: &StorageError,
) -> Result<(), StorageError> {
    const EXPONENT_MAX: i32 =
        proxiima_core::ledger!(Proxiima.ObjectMaintenance.purgeBackoffExponentMax);
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    // `Causa.purgeRetryDelay`. Postgres uses fractional seconds and counts prior failures.
    sqlx::query(
        "UPDATE proxiima_core.cold_purge_pending
            SET attempts = attempts + 1,
                last_attempt_at = now(),
                last_error = $5,
                next_attempt_at = now() + make_interval(secs => LEAST(
                    $6::double precision * power(2::double precision, LEAST(attempts, $8::integer)),
                    $7::double precision))
          WHERE object_store = $1 AND object_key = $2
            AND xmin::text = $3 AND ctid::text = $4",
    )
    .bind(store.as_str())
    .bind(object_key)
    .bind(&version.row_xmin)
    .bind(&version.row_ctid)
    .bind(purge_error_text(error))
    .bind(backoff.base.as_secs_f64())
    .bind(backoff.max.as_secs_f64())
    .bind(EXPONENT_MAX)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    tx.commit().await.map_err(map_err)
}

/// A deletion retires the queue version it observed.
///
/// The queue IS the debt. The drain answers "is anything owed" by counting
/// rows, not by trusting a flag that a crash between two writes could leave
/// set forever.
async fn clear_cold_purge_pending(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    store: &ObjectStoreId,
    object_key: &str,
    version: &ColdPurgeVersion,
) -> Result<bool, StorageError> {
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    let deleted = sqlx::query(
        "DELETE FROM proxiima_core.cold_purge_pending
          WHERE object_store = $1 AND object_key = $2
            AND xmin::text = $3 AND ctid::text = $4",
    )
    .bind(store.as_str())
    .bind(object_key)
    .bind(&version.row_xmin)
    .bind(&version.row_ctid)
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    tx.commit().await.map_err(map_err)?;
    Ok(deleted.rows_affected() == 1)
}

/// Take a sorted, deduplicated advisory-lock set in one round-trip.
///
/// The ordering guarantee — the whole point of these locks — comes from two
/// facts, not from an `ORDER BY`. `unnest` over an array plans as a bare
/// `Function Scan` that yields elements in array order with no sort node
/// above it, and `pg_advisory_xact_lock` is `VOLATILE` and `PARALLEL
/// RESTRICTED`, so the planner can neither hoist the call nor push it into a
/// worker that would evaluate it out of order. The array is therefore sorted
/// here, in Rust, and the statement carries no `ORDER BY`: one would sort the
/// returned rows, which nothing reads, and imply an ordering guarantee the
/// projection does not get from it.
///
/// A per-id statement would be the same locks in the same order; it would
/// just pay a network round-trip for each one, and these sets are as large as
/// an admission's pin count or a series erase's version count.
async fn lock_advisory_ids_tx(
    tx: &mut PgConnection,
    namespace: &str,
    ids: &[Uuid],
) -> Result<(), StorageError> {
    if ids.is_empty() {
        return Ok(());
    }
    let mut sorted = ids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended($1::text || id::text, 0))
           FROM unnest($2::uuid[]) AS id",
    )
    .bind(namespace)
    .bind(&sorted)
    .execute(&mut *tx)
    .await
    .map_err(map_err)?;
    Ok(())
}

/// Acquire the one advisory lock vocabulary used by Memory series handles.
///
/// Handle locks are deliberately a different namespace from the `t` locks
/// below: a caller-supplied handle may equal a caller-supplied `t`, and
/// conflating those identities would make an unrelated series and admission
/// serialize. Memory admission, per-entity lifecycle, and series erase acquire
/// their complete handle set in sorted order before any lifecycle `t` lock.
pub(crate) async fn lock_memory_handles_tx(
    tx: &mut PgConnection,
    handles: &[Uuid],
) -> Result<(), StorageError> {
    lock_advisory_ids_tx(tx, "proxiima-memory-handle:", handles).await
}

/// Acquire the one lifecycle lock vocabulary used by admission, hydration,
/// transfer, forget and erase. Callers hand in the complete target set before
/// taking any row/blob lock; sorting makes crossed declarations wait rather
/// than deadlock. Memory callers acquire all handle locks before entering this
/// helper; this helper itself never acquires a handle lock.
///
/// `proxiima_core.lock_pin_targets` is the one taker of the version lock: it
/// also holds the shared owner fence of every owner of a target row, so a
/// whole-owner erase, which holds that fence exclusively, needs no version lock.
pub(crate) async fn lock_lifecycle_targets_tx(
    tx: &mut PgConnection,
    targets: &[Uuid],
) -> Result<(), StorageError> {
    sqlx::query("SELECT proxiima_core.lock_pin_targets($1)")
        .bind(targets)
        .execute(&mut *tx)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// `Proxiima.ForgetRestore.footprintOrder`.
/// The SQL trigger takes the live set as a backstop. Growth retries to preserve lock order.
async fn lock_forget_footprint_tx(
    tx: &mut PgConnection,
    source_t: Uuid,
    source_handle: Uuid,
) -> Result<(), StorageError> {
    // Resolve every dependent handle before taking any lifecycle lock. A
    // dependent append takes its handle first and may name `source_t`; taking
    // only the source handle here would invert the order and leave the
    // dependent handle outside this operation's serialization domain.
    let dependent_handles: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT handle FROM proxiima_core.memory_including_forgotten
          WHERE kind <> 'fact'
            AND t <> $1
            AND (origins @> ARRAY[$1]::uuid[] OR refs @> ARRAY[$1]::uuid[])
          ORDER BY handle",
    )
    .bind(source_t)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_err)?;
    let mut handles = Vec::with_capacity(1 + dependent_handles.len());
    handles.push(source_handle);
    handles.extend(dependent_handles.iter().copied());
    lock_memory_handles_tx(tx, &handles).await?;

    let grounded: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT t, handle FROM proxiima_core.memory_including_forgotten
          WHERE kind <> 'fact'
            AND t <> $1
            AND (origins @> ARRAY[$1]::uuid[] OR refs @> ARRAY[$1]::uuid[])
          ORDER BY t",
    )
    .bind(source_t)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_err)?;
    // Recheck that every depender handle is locked before taking version locks.
    // The SQL result is sorted; prepending the source made `handles` unsorted.
    // Search its ordered tail to avoid a linear scan for every depender.
    let handle_was_locked =
        |handle: &Uuid| *handle == source_handle || dependent_handles.binary_search(handle).is_ok();
    if grounded
        .iter()
        .any(|(_, handle)| !handle_was_locked(handle))
    {
        return Err(StorageError::Retryable(
            "forget depender handle set grew before lifecycle lock acquisition".into(),
        ));
    }
    let dependents: Vec<Uuid> = grounded.into_iter().map(|(t, _)| t).collect();
    let mut targets = Vec::with_capacity(1 + dependents.len());
    targets.push(source_t);
    targets.extend(dependents.iter().copied());
    lock_lifecycle_targets_tx(tx, &targets).await?;

    let after: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT t, handle FROM proxiima_core.memory_including_forgotten
          WHERE kind <> 'fact'
            AND t <> $1
            AND (origins @> ARRAY[$1]::uuid[] OR refs @> ARRAY[$1]::uuid[])
          ORDER BY t",
    )
    .bind(source_t)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_err)?;
    // Both queries `ORDER BY t` and exclude `source_t`, so target membership is
    // a binary search over `dependents` rather than a scan of `targets`.
    if after.iter().all(|(target, handle)| {
        dependents.binary_search(target).is_ok() && handle_was_locked(handle)
    }) {
        return Ok(());
    }
    Err(StorageError::Retryable(
        "forget depender footprint grew after lifecycle lock acquisition".into(),
    ))
}

/// The owner transfer's half of the forget serialization: the same
/// per-memory advisory lock [`lock_lifecycle_targets_tx`] takes, over every `t`
/// of the series, in sorted order. Forget takes its single lock before any
/// row lock, and the transfer calls this before writing any row, so the two
/// paths cannot form an advisory-lock cycle — a forget on a locked `t`
/// simply queues behind the transfer (and vice versa).
pub(crate) async fn lock_forget_memories_tx(
    tx: &mut PgConnection,
    ts: &[Uuid],
) -> Result<(), StorageError> {
    lock_lifecycle_targets_tx(tx, ts).await
}

/// Hard erase walks stamped sidecars, then declared derived and retained legs.
/// The stamp selects the sidecars this version wrote, including retired tables.
async fn delete_memory_dependents(
    tx: &mut PgConnection,
    sidecars: &PgSidecarRegistryFrozen,
    surfaces: &OwnerSurfaces,
    sidecar_tables: &[String],
    t: Uuid,
) -> Result<(), StorageError> {
    let mut legs: Vec<(&str, &str)> = Vec::with_capacity(sidecar_tables.len() + 4);
    for table in sidecar_tables {
        if let Some(surface) = sidecars.retired_fact_surface(table) {
            let proxiima_core::spiice::KeyShape::MemoryT { column } = surface.key else {
                return Err(StorageError::Internal(
                    "retired inverse has no memory key".into(),
                ));
            };
            legs.push((table.as_str(), column));
            continue;
        }
        if !sidecars.is_memory_sidecar_table(table) {
            return Err(StorageError::ConstraintViolation(format!(
                "stamped sidecar table {table} is not registered"
            )));
        }
        // Pinned audit rows follow their own owner during erasure.
        if is_owner_pinned(sidecars, table) {
            continue;
        }
        // The declaration names the column when it has an opinion. It does
        // not always: a stamp may name a table the PG registry knows and no
        // contract declares, which arrives here as `Unreachable` and is the
        // case the skip-unregistered-scan test installs deliberately. `t` is
        // the fallback because it is what `pg_sidecar!` requires of every
        // memory sidecar it registers.
        //
        // `Kept` is spelled out rather than folded into that fallback, and
        // the fallback DELETES. A `Keep` declaration reaching a delete is
        // the failure this arm exists to make loud instead of silent: the
        // table was declared as one the forget does not touch, and the walk
        // is about to destroy it. `freeze_against`'s
        // `check_keep_is_owner_pinned` makes that unreachable — `Keep`
        // requires `SidecarOwnerMode::Pinned`, and Pinned tables were
        // skipped above — so this is the assertion that the boot check ran,
        // not a second policy.
        let key_column = match surfaces.forget_leg(table) {
            ForgetLeg::Marked => sidecars.memory_key_column(table).unwrap_or("t"),
            ForgetLeg::Kept { why } => {
                return Err(StorageError::Internal(format!(
                    "{table} declares ForgetRule::Keep ({why}) and is not owner-pinned, \
                     so the forget cannot honour it; freeze_against must refuse this registry"
                )));
            }
            ForgetLeg::Deleted { .. } | ForgetLeg::Cascaded { .. } | ForgetLeg::Unreachable => "t",
        };
        legs.push((table.as_str(), key_column));
    }
    for retired in sidecars.retired_fact_sidecars() {
        if sidecar_tables
            .iter()
            .any(|table| table == retired.sidecar_table())
        {
            for surface in retired.surfaces() {
                if !sidecar_tables.iter().any(|table| table == surface.table) {
                    let proxiima_core::spiice::KeyShape::MemoryT { column } = surface.key else {
                        return Err(StorageError::Internal(
                            "retired inverse has no memory key".into(),
                        ));
                    };
                    legs.push((surface.table, column));
                }
            }
        }
    }
    legs.extend(surfaces.generated_forget_legs());
    legs.extend(erase_kept_version_legs(surfaces));
    run_forget_legs(tx, legs, t).await
}

// `Proxiima.ForgetRestore.derivedDeleteOrder`.
async fn delete_derived_dependents(
    tx: &mut PgConnection,
    sidecars: &PgSidecarRegistryFrozen,
    surfaces: &OwnerSurfaces,
    t: Uuid,
) -> Result<(), StorageError> {
    let projections = sidecars.projection_tables();
    let mut legs: Vec<(&str, &str)> = projections
        .iter()
        .map(|table| {
            (
                table.as_str(),
                proxiima_core::spiice::PROJECTION_MEMORY_COLUMN,
            )
        })
        .collect();
    legs.extend(surfaces.generated_forget_legs());
    run_forget_legs(tx, legs, t).await
}

async fn run_forget_legs(
    tx: &mut PgConnection,
    legs: Vec<(&str, &str)>,
    t: Uuid,
) -> Result<(), StorageError> {
    for (table, key_column) in legs {
        let sql = forget_leg_sql(table, key_column)?;
        sqlx::query(sql)
            .bind(t)
            .execute(&mut *tx)
            .await
            .map_err(map_err)?;
    }
    Ok(())
}

/// The kept surfaces [`erase_memory`] deletes with a hand-written statement,
/// placed or scoped as the generated `DELETE ... WHERE <key> = $1` cannot be.
const ERASE_MEMORY_EXPLICIT: &[&str] = &[
    "proxiima_core.ingest_keys",
    "proxiima_core.publication_outbox",
];

/// Every surface a forget KEEPS that the erase of one version deletes by key,
/// minus the ones [`erase_memory`] deletes explicitly. Reading the set off the
/// declarations means a newly declared kept surface is reached without a named
/// leg (`memory_external_origin`, #478).
fn erase_kept_version_legs(surfaces: &OwnerSurfaces) -> Vec<(&'static str, &'static str)> {
    let mut legs = surfaces.generated_version_erase_legs();
    legs.retain(|(table, _)| !ERASE_MEMORY_EXPLICIT.contains(table));
    legs
}

/// The one statement a forget leg runs, over the forgotten `t`.
///
/// Every identifier here is a `&'static str` from a `const` contract or a
/// `pg_sidecar!` registration, both freeze-validated, and every contract one
/// is additionally resolved against `information_schema` by
/// `spiice_contract_acceptance::every_column_a_declaration_names_is_a_column_the_catalog_has`.
/// `PgIdent`'s whitelist is what makes the substitution `%I`-equivalent.
fn forget_leg_sql(table: &str, key_column: &str) -> Result<SqlText, StorageError> {
    let table = PgIdent::table(table)?;
    let key = PgIdent::column(key_column)?;
    let mut sql = SqlText::new("DELETE FROM ");
    sql.push_ident(&table)
        .push(" WHERE ")
        .push_ident(&key)
        .push(" = $1");
    Ok(sql)
}

/// `Proxiima.ForgetRestore.repairHead`.
/// The `memory.handle` FK keeps the head on the newest forgotten version when none are live.
/// The caller must hold the complete advisory lock for this handle.
pub(crate) async fn sync_memory_head(
    tx: &mut PgConnection,
    handle: Uuid,
) -> Result<(), StorageError> {
    let remaining: Option<Uuid> = sqlx::query_scalar(
        "SELECT t FROM proxiima_core.memory_including_forgotten WHERE handle = $1 ORDER BY (forgotten_at IS NULL) DESC, t DESC LIMIT 1",
    )
    .bind(handle)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_err)?;
    match remaining {
        Some(t) => {
            sqlx::query("UPDATE proxiima_core.memory_head SET t = $2 WHERE handle = $1")
                .bind(handle)
                .bind(t)
                .execute(&mut *tx)
                .await
                .map_err(map_err)?;
        }
        None => {
            sqlx::query("DELETE FROM proxiima_core.memory_head WHERE handle = $1")
                .bind(handle)
                .execute(&mut *tx)
                .await
                .map_err(map_err)?;
        }
    }
    Ok(())
}

async fn probe_memory_handle_for_owner(
    tx: &mut PgConnection,
    t: Uuid,
    owner_id: Uuid,
) -> Result<Option<Uuid>, StorageError> {
    sqlx::query_scalar(
        "SELECT handle FROM proxiima_core.memory_including_forgotten
          WHERE t = $1 AND owner_id = $2",
    )
    .bind(t)
    .bind(owner_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_err)
}

/// Forget requires a live row. An already forgotten version answers as absent.
const LOCK_LIVE_OWNED_SQL: &str = "SELECT handle, kind FROM proxiima_core.memory
          WHERE t = $1 AND owner_id = $2 AND forgotten_at IS NULL
          FOR UPDATE";

/// Runs in the caller's transaction and leaves lifecycle scope before returning.
pub(crate) async fn forget_memory(
    tx: &mut PgConnection,
    sidecars: &PgSidecarRegistryFrozen,
    surfaces: &OwnerSurfaces,
    t: Uuid,
    expected_owner_id: Uuid,
) -> Result<(), StorageError> {
    found(forget_marked(tx, sidecars, surfaces, t, expected_owner_id, None).await?)
}

pub(crate) async fn forget_memory_oneshot_in_transaction(
    mut tx: crate::platform_scope::RoleCheckedTransaction,
    sidecars: &PgSidecarRegistryFrozen,
    surfaces: &OwnerSurfaces,
    t: Uuid,
    reach: &Reach,
) -> Result<(), StorageError> {
    // The route revision lock comes before every other lock of the owner, as
    // a write session takes it before its forget: a purge batch holds it
    // exclusively while it deletes the vectors and heads this forget deletes,
    // in an order neither statement fixes.
    crate::verbs::fact_embeddings::hold_route_revision_tx(
        tx.as_mut(),
        &OwnerId::from(reach.owner_id),
    )
    .await?;
    found(
        forget_marked(
            &mut tx,
            sidecars,
            surfaces,
            t,
            reach.owner_id,
            Some(&reach.kinds),
        )
        .await?,
    )?;
    tx.commit().await
}

/// A forget verb answers a `t` it found nothing live to forget at as absent.
fn found(forgot: bool) -> Result<(), StorageError> {
    if forgot {
        Ok(())
    } else {
        Err(StorageError::NotFound)
    }
}

/// The memory forget a host runs on its own platform transaction, with the
/// sidecar registry and surfaces this storage booted with. It grants nothing
/// by itself: only a host holds a platform connection to call it on.
#[derive(Clone)]
pub struct HostMemoryForget(std::sync::Arc<(PgSidecarRegistryFrozen, OwnerSurfaces)>);

impl std::fmt::Debug for HostMemoryForget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostMemoryForget").finish_non_exhaustive()
    }
}

impl HostMemoryForget {
    pub(crate) fn new(sidecars: PgSidecarRegistryFrozen, surfaces: OwnerSurfaces) -> Self {
        Self(std::sync::Arc::new((sidecars, surfaces)))
    }

    /// The forget of a storage that registers no spiice: the core sidecars
    /// and spiice #0's surfaces, for a host's tests that run without a boot.
    #[cfg(feature = "testkit")]
    #[must_use]
    pub fn for_tests() -> Self {
        Self::new(crate::core_pg_sidecars(), crate::spiice_0_surfaces())
    }

    /// Forget each memory of `ts` that `owner` holds live, on the caller's
    /// platform transaction, by the steps every forget takes
    /// (`Proxiima.ForgetRestore.retainedOnForget`): the owner's route
    /// revision lock, then for each `t` in ascending order its lifecycle
    /// scope, the owner's shared fence and the forget footprint locks, the
    /// `forgotten_at` mark, its derived dependents, its undelivered
    /// publications, and its series head. A `t` the owner does not hold, or
    /// holds forgotten already, is skipped. Answers the forgotten `t`s.
    ///
    /// No authorization runs: the host vouches for this forget as for its
    /// own rows. This function never begins, commits, rolls back, retries or
    /// sets a scope; on a retryable error, the caller retries its whole
    /// transaction. Every effect is a row of that transaction, and a forget
    /// enqueues nothing a drain claims, so no call follows the commit.
    ///
    /// # Errors
    ///
    /// [`StorageError::Retryable`] when a dependent footprint grew while its
    /// locks were taken, and the database's error otherwise.
    pub async fn forget_memories_on_connection(
        &self,
        conn: &mut PgConnection,
        owner: OwnerId,
        ts: &[Uuid],
    ) -> Result<Vec<Uuid>, StorageError> {
        let mut ts = ts.to_vec();
        ts.sort_unstable();
        ts.dedup();
        crate::verbs::fact_embeddings::hold_route_revision_tx(conn, &owner).await?;
        let (sidecars, surfaces) = self.0.as_ref();
        let mut forgotten = Vec::with_capacity(ts.len());
        for t in ts {
            if forget_marked(conn, sidecars, surfaces, t, owner.into_inner(), None).await? {
                forgotten.push(t);
            }
        }
        Ok(forgotten)
    }
}

/// Forget `t` when `expected_owner_id` holds it live and, under `kinds`, of
/// one of them; answers whether it did.
async fn forget_marked(
    tx: &mut PgConnection,
    sidecars: &PgSidecarRegistryFrozen,
    surfaces: &OwnerSurfaces,
    t: Uuid,
    expected_owner_id: Uuid,
    kinds: Option<&[PgMemoryKind]>,
) -> Result<bool, StorageError> {
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(&mut *tx).await?;
    let result = forget_in_lifecycle(tx, sidecars, surfaces, t, expected_owner_id, kinds).await;
    lifecycle.finish(&mut *tx, result).await
}

async fn forget_in_lifecycle(
    tx: &mut PgConnection,
    sidecars: &PgSidecarRegistryFrozen,
    surfaces: &OwnerSurfaces,
    t: Uuid,
    expected_owner_id: Uuid,
    kinds: Option<&[PgMemoryKind]>,
) -> Result<bool, StorageError> {
    lock_owner_fence_shared_tx(tx, &OwnerId::from(expected_owner_id)).await?;
    let Some(handle) = probe_memory_handle_for_owner(tx, t, expected_owner_id).await? else {
        return Ok(false);
    };
    lock_forget_footprint_tx(tx, t, handle).await?;
    let Some((locked_handle, kind)): Option<(Uuid, PgMemoryKind)> =
        sqlx::query_as(LOCK_LIVE_OWNED_SQL)
            .bind(t)
            .bind(expected_owner_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_err)?
    else {
        return Ok(false);
    };
    // Recheck the series after taking its locks.
    // Absent, foreign or above-ceiling rows are not forgotten (`Proxiima.OwnerAuthority.covers`).
    if locked_handle != handle || kinds.is_some_and(|kinds| !kinds.contains(&kind)) {
        return Ok(false);
    }
    // `Proxiima.ForgetRestore.retainedOnForget`.
    sqlx::query(
        "UPDATE proxiima_core.memory
            SET forgotten_at = now()
          WHERE t = $1 AND owner_id = $2",
    )
    .bind(t)
    .bind(expected_owner_id)
    .execute(&mut *tx)
    .await
    .map_err(map_err)?;
    delete_derived_dependents(tx, sidecars, surfaces, t).await?;
    crate::verbs::publication_outbox::cancel_undelivered_for_forget(tx, t).await?;
    sync_memory_head(tx, handle).await?;
    Ok(true)
}

/// The owner's row for `t`, locked, in either state.
const LOCK_OWNED_FOR_RESTORE_SQL: &str = "SELECT handle, kind, schema_id, sidecar_tables,
                lexical_language::text, forgotten_at IS NOT NULL
           FROM proxiima_core.memory
          WHERE t = $1 AND owner_id = $2
          FOR UPDATE";

/// Takes the same lock footprint as forget, leaves lifecycle scope and commits `tx`.
/// Answers whether the memory was forgotten and came back.
pub(crate) async fn restore_memory_oneshot_in_transaction(
    mut tx: crate::platform_scope::RoleCheckedTransaction,
    sidecars: &PgSidecarRegistryFrozen,
    t: Uuid,
    reach: &Reach,
    embeddings: crate::verbs::fact_embeddings::RouteSpaces<'_>,
) -> Result<bool, StorageError> {
    let restored = restore_marked(&mut tx, sidecars, t, reach, embeddings).await?;
    tx.commit().await?;
    Ok(restored)
}

pub(crate) async fn restore_marked(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    t: Uuid,
    reach: &Reach,
    embeddings: crate::verbs::fact_embeddings::RouteSpaces<'_>,
) -> Result<bool, StorageError> {
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?;
    let result = restore_in_lifecycle(tx, sidecars, t, reach, embeddings).await;
    lifecycle.finish(tx.as_mut(), result).await
}

async fn restore_in_lifecycle(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    t: Uuid,
    reach: &Reach,
    embeddings: crate::verbs::fact_embeddings::RouteSpaces<'_>,
) -> Result<bool, StorageError> {
    // The route revision lock comes before every other lock of the owner.
    let route = crate::verbs::fact_embeddings::admit_route_revision_tx(
        tx.as_mut(),
        &OwnerId::from(reach.owner_id),
        embeddings.spaces,
    )
    .await?;
    lock_owner_fence_shared_tx(tx, &OwnerId::from(reach.owner_id)).await?;
    let handle = probe_memory_handle_for_owner(tx, t, reach.owner_id)
        .await?
        .ok_or(StorageError::NotFound)?;
    lock_forget_footprint_tx(tx, t, handle).await?;
    let row: Option<(Uuid, PgMemoryKind, String, Vec<String>, String, bool)> =
        sqlx::query_as(LOCK_OWNED_FOR_RESTORE_SQL)
            .bind(t)
            .bind(reach.owner_id)
            .fetch_optional(tx.as_mut())
            .await
            .map_err(map_err)?;
    let (locked_handle, kind, schema_id, sidecar_tables, language, forgotten) =
        row.ok_or(StorageError::NotFound)?;
    // Absent, foreign or above-ceiling rows answer `NotFound` (`Proxiima.OwnerAuthority.covers`).
    if locked_handle != handle || !reach.kinds.contains(&kind) {
        return Err(StorageError::NotFound);
    }
    // `Proxiima.ForgetRestore.restoreAdmission`.
    sidecars.ensure_schema_restorable(&schema_id)?;
    // `Proxiima.ForgetRestore.restoreSteps`.
    if forgotten {
        sqlx::query(
            "UPDATE proxiima_core.memory
                SET forgotten_at = NULL
              WHERE t = $1 AND owner_id = $2",
        )
        .bind(t)
        .bind(reach.owner_id)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
        for table in &sidecar_tables {
            sidecars
                .rebuild_projection_for_table(
                    tx,
                    proxiima_core::MemoryId::new(t),
                    table,
                    &schema_id,
                    Some(language.as_str()),
                )
                .await?;
        }
        // Enqueue only for embeddable schemas in the owner's current write route.
        if !embeddings.spaces.is_empty() && !embeddings.non_embeddable_schemas.contains(&schema_id)
        {
            crate::verbs::fact_embeddings::enqueue_embedding_jobs_in_tx(
                tx,
                reach.owner_id,
                &[t],
                embeddings.spaces.spaces(),
            )
            .await?;
        }
        sync_memory_head(tx, handle).await?;
    }
    route.persist(tx.as_mut()).await?;
    Ok(forgotten)
}

/// Hard-delete one admission of an abandoned owner.
///
/// Returns an empty purge plan: a memory owes the object store nothing since
/// #488. The return type stays because [`erase_memory_series`] merges the
/// blob objects it owes into the same plan.
///
/// Runs in the lifecycle scope, so an owner-scope caller erases a forgotten
/// admission too, and leaves it before returning.
///
/// The sentences it introduced leave the search text of every other decision of
/// the space that lists them, a newer version of its own series included.
///
/// # Errors
///
/// Returns storage errors from the delete statements.
pub async fn erase_memory(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    context: &crate::PgHostStateEraseContext,
    owner: &OwnerId,
    t: Uuid,
) -> Result<ColdPurgePlan, StorageError> {
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?;
    let result = erase_memory_in_lifecycle(tx, sidecars, context, owner, t).await;
    lifecycle.finish(tx.as_mut(), result).await
}

#[allow(clippy::too_many_lines)] // the ordered hard-delete transaction keeps atomic DML sequencing visible
async fn erase_memory_in_lifecycle(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    context: &crate::PgHostStateEraseContext,
    owner: &OwnerId,
    t: Uuid,
) -> Result<ColdPurgePlan, StorageError> {
    context.lock_before_physical_erase(tx, owner).await?;
    let surfaces = &context.surfaces;
    // Probe the series identity first. The handle lock is the first
    // serialization boundary; a missing target is not a successful no-op.
    let probed_handle = probe_memory_handle_for_owner(tx, t, owner.into_inner())
        .await?
        .ok_or(StorageError::NotFound)?;
    lock_memory_handles_tx(tx, &[probed_handle]).await?;
    lock_lifecycle_targets_tx(tx, &[t]).await?;
    let handle = probe_memory_handle_for_owner(tx, t, owner.into_inner())
        .await?
        .ok_or(StorageError::NotFound)?;
    if handle != probed_handle {
        return Err(StorageError::Retryable(
            "memory target changed series while erasing".into(),
        ));
    }
    let content_id = sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT content_id FROM proxiima_core.memory_including_forgotten WHERE t = $1 AND owner_id = $2",
    )
    .bind(t)
    .bind(owner.into_inner())
    .fetch_optional(tx.as_mut())
    .await
    .map_err(map_err)?
    .flatten();
    let is_fact: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM proxiima_core.memory_including_forgotten WHERE t = $1 AND owner_id = $2 AND kind = 'fact'
         )",
    )
    .bind(t)
    .bind(owner.into_inner())
    .fetch_one(tx.as_mut())
    .await
    .map_err(map_err)?;
    crate::verbs::owner_erase::invoke_host_lifecycle_exact_erase(
        tx,
        context,
        *owner,
        if is_fact {
            std::slice::from_ref(&t)
        } else {
            &[]
        },
    )
    .await?;
    let stamped: Vec<String> = sqlx::query_scalar(
        "SELECT unnest(sidecar_tables) FROM proxiima_core.memory_including_forgotten WHERE t = $1 AND owner_id = $2",
    )
    .bind(t)
    .bind(owner.into_inner())
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    let sentences = super::decision_sentences::introduced_by(tx.as_mut(), t).await?;
    // Before the memory row: a kept surface with no owner column
    // (memory_external_origin) finds its owner through its memory, so its
    // delete must run while that parent is still there.
    delete_memory_dependents(tx, sidecars, surfaces, &stamped, t).await?;
    sqlx::query("DELETE FROM proxiima_core.memory WHERE t = $1 AND owner_id = $2")
        .bind(t)
        .bind(owner.into_inner())
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    super::decision_sentences::write_search_text(tx.as_mut(), owner.into_inner(), &sentences)
        .await?;
    if let Some(id) = content_id {
        super::content::gc_unreferenced_content(tx, id).await?;
    }
    sync_memory_head(tx, handle).await?;
    sqlx::query("DELETE FROM proxiima_core.ingest_keys WHERE t = $1 AND owner_id = $2")
        .bind(t)
        .bind(owner.into_inner())
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    // The captured publication, if this Fact had one. Hand-written for the
    // same reason as the receipt above: the row carries no foreign key into
    // `memory` (it must outlive a delete of the memory row), so the
    // generated memory-dependent legs do not reach it. Erasing a single
    // admission destroys its captured payload — an undelivered event is
    // still this owner's content, and compliance erasure is the one and
    // only way a record leaves this table.
    //
    // On `t` ALONE, deliberately, and this is the one delete in this
    // function without an `owner_id` predicate. `t` is the outbox's primary
    // key, so the predicate selects exactly this admission's record. Adding
    // `AND owner_id = $2` would look safer and would leak: the surface
    // declares `TransferRule::RetainAtSource`, so a transferred series
    // leaves its already-captured record under the SOURCE owner while the
    // memory row moves to the destination — and the destination erasing the
    // memory would then walk past a record still holding the full typed
    // payload. The caller has already authorized the erase of this `t`; the
    // record is that `t`'s content whichever owner it was captured for.
    // `Proxiima.Publication.laneLifecycle`.
    sqlx::query("DELETE FROM proxiima_core.publication_origin WHERE t = $1")
        .bind(t)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    sqlx::query("DELETE FROM proxiima_core.publication_outbox WHERE t = $1")
        .bind(t)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    // A memory owes the object store nothing since #488 (forget keeps the
    // row); the plan type stays for the blob purges a series erase returns.
    Ok(ColdPurgePlan::default())
}

/// Hard-delete every version of every series the given admissions belong to.
///
/// The kernel's own erase, applied to a set. A spiice tearing down one of
/// its scopes — a repo, a workspace, a project — knows which of ITS rows
/// belong to that scope and nothing about the substrate rows behind them;
/// this is the other half, and it is deliberately spiice-agnostic so the
/// spiice never writes a `proxiima_core` statement to get it.
///
/// Expansion to the whole series matters: a caller that collected ids from
/// its own tables, or matched only live versions, would erase some
/// versions and leave the rest of the series behind.
///
/// A cited blob goes when the last admission citing it does. That leg is
/// here rather than in [`erase_memory`] because it is a question about the
/// SET: erasing one version of a series says nothing about whether the
/// blob is still cited, and asking per-version would answer "still cited"
/// for every version but the last. `proxiima_core.blob` is referenced by
/// `memory.blob_id` and `blob_uploads.blob_id` and by nothing else, so once the admissions are gone the reference question is
/// answerable in one statement, which is what `gc_unreferenced_blobs`
/// below is.
///
/// Goal references are not foreign keys. Erased evidence resolves as
/// unavailable; source-scoped erasure leaves the Goal row intact.
///
/// Returns the number of admissions erased and the objects the erase
/// still owes the object store; see [`erase_memory`] for why the caller
/// commits first.
///
/// # Errors
///
/// Returns storage errors from the delete statements.
pub async fn erase_memory_series(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    context: &crate::PgHostStateEraseContext,
    owner: &OwnerId,
    ts: &[Uuid],
) -> Result<(u64, ColdPurgePlan), StorageError> {
    if ts.is_empty() {
        return Ok((0, ColdPurgePlan::default()));
    }
    context.lock_before_physical_erase(tx, owner).await?;
    // The lifecycle scope: an owner-scope caller must reach forgotten
    // versions too, or they would outlive the series erase.
    let lifecycle = crate::lifecycle_scope::PgLifecycleScope::enter(tx.as_mut()).await?;
    let owner_id = owner.into_inner();
    // Capture handles and membership in one statement before waiting. The
    // membership is the generation witness: handles are reusable after a
    // complete erase, so a non-empty post-lock series disjoint from this
    // snapshot is a replacement, not a late version of the requested series.
    let result = match snapshot_series_for_erase_tx(tx, owner_id, ts).await {
        Ok(before) => {
            erase_memory_series_after_snapshot(tx, sidecars, context, owner, before).await
        }
        Err(err) => Err(err),
    };
    lifecycle.finish(tx.as_mut(), result).await
}

async fn erase_memory_series_after_snapshot(
    tx: &mut Transaction<'_, Postgres>,
    sidecars: &PgSidecarRegistryFrozen,
    context: &crate::PgHostStateEraseContext,
    owner: &OwnerId,
    before: MemorySeriesSnapshot,
) -> Result<(u64, ColdPurgePlan), StorageError> {
    let owner_id = owner.into_inner();
    let handles = before.handles();
    lock_memory_handles_tx(tx, &handles).await?;
    let after = snapshot_series_for_handles_tx(tx, owner_id, &handles).await?;
    if generation_replaced(&before, &after) {
        return Err(StorageError::Retryable(
            "memory series was replaced while erase waited for its handle lock".into(),
        ));
    }
    let versions = after.versions();

    // Expansion includes every live and forgotten version before any cited blob
    // or row lock. Re-entering these locks in erase_memory is intentional: it
    // protects direct callers while preserving one global lock vocabulary.
    lock_lifecycle_targets_tx(tx, &versions).await?;

    // Captured BEFORE the loop, because the loop is what makes them
    // unreferenced: after it, no row is left to read `blob_id` from.
    let cited = cited_blobs_locked_for_erase(tx, owner, &versions).await?;

    let mut entries = Vec::new();
    let mut erased = 0_u64;
    for t in versions {
        let plan = erase_memory_in_lifecycle(tx, sidecars, context, owner, t).await?;
        entries.extend_from_slice(plan.entries());
        erased += 1;
    }
    entries.extend(gc_unreferenced_blobs(tx, owner_id, &cited).await?);
    Ok((erased, ColdPurgePlan::from_entries(entries)))
}

#[derive(Debug)]
struct MemorySeriesSnapshot {
    members: BTreeSet<(Uuid, Uuid)>,
}

impl MemorySeriesSnapshot {
    fn handles(&self) -> Vec<Uuid> {
        self.members
            .iter()
            .map(|(handle, _)| *handle)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn versions(&self) -> Vec<Uuid> {
        self.members
            .iter()
            .map(|(_, t)| *t)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

/// Did any handle in `after` turn over completely since `before` was taken?
///
/// Arguments are in chronological order. A handle is *witnessed* when at
/// least one of its `(handle, t)` members survived from `before`: the erase
/// is still looking at the same generation of that series, and the members
/// `before` did not have are late versions the expansion legitimately picks
/// up. A handle present in `after` with no surviving member was erased down
/// to nothing and re-admitted under the same handle, so `after` describes a
/// replacement series that this erase was never authorized to touch.
fn generation_replaced(before: &MemorySeriesSnapshot, after: &MemorySeriesSnapshot) -> bool {
    let witnessed = after
        .members
        .intersection(&before.members)
        .map(|(handle, _)| *handle)
        .collect::<BTreeSet<_>>();
    after
        .members
        .iter()
        .any(|(handle, _)| !witnessed.contains(handle))
}

/// Resolve every series and version named by target admissions in one
/// statement snapshot. Callers that mutate acquire `handles` in sorted order
/// and use the member pairs to distinguish late members from handle reuse.
async fn snapshot_series_for_erase_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    ts: &[Uuid],
) -> Result<MemorySeriesSnapshot, StorageError> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(SNAPSHOT_SERIES_FOR_ERASE_SQL)
        .bind(ts)
        .bind(owner_id)
        .fetch_all(tx.as_mut())
        .await
        .map_err(map_err)?;
    Ok(MemorySeriesSnapshot {
        members: rows.into_iter().collect(),
    })
}

const SNAPSHOT_SERIES_FOR_ERASE_SQL: &str = "\
WITH handles AS (
    SELECT DISTINCT handle FROM proxiima_core.memory_including_forgotten
     WHERE t = ANY($1::uuid[]) AND owner_id = $2
), versions AS (
    SELECT m.handle, m.t FROM proxiima_core.memory_including_forgotten m
      JOIN handles h ON h.handle = m.handle
     WHERE m.owner_id = $2
)
SELECT handle, t FROM versions ORDER BY handle, t";

async fn snapshot_series_for_handles_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    handles: &[Uuid],
) -> Result<MemorySeriesSnapshot, StorageError> {
    if handles.is_empty() {
        return Ok(MemorySeriesSnapshot {
            members: BTreeSet::new(),
        });
    }
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(SNAPSHOT_SERIES_BY_HANDLES_SQL)
        .bind(handles)
        .bind(owner_id)
        .fetch_all(tx.as_mut())
        .await
        .map_err(map_err)?;
    Ok(MemorySeriesSnapshot {
        members: rows.into_iter().collect(),
    })
}

const SNAPSHOT_SERIES_BY_HANDLES_SQL: &str = "\
SELECT m.handle, m.t FROM proxiima_core.memory_including_forgotten m
  JOIN unnest($1::uuid[]) h(handle) ON h.handle = m.handle
 WHERE m.owner_id = $2
 ORDER BY handle, t";

/// Take a row lock on admissions a scope erase is about to delete.
///
/// Not an optimisation and not a formality, and spiice-agnostic for the
/// same reason [`erase_memory_series`] is: a spiice computing which of its
/// rows belong to a scope needs several statements to do it, `READ
/// COMMITTED` gives each of them its own snapshot, and a row committed in
/// any of the gaps references a memory that is about to go. With a
/// `NO ACTION` foreign key that is not a leak — it is an abort, after all
/// the work.
///
/// `FOR UPDATE` on the referenced `memory` rows closes the gaps for real.
/// Inserting a row with a foreign key takes `FOR KEY SHARE` on the row it
/// references, and `FOR UPDATE` conflicts with `FOR KEY SHARE`, so a
/// concurrent writer that would create a dangling pointer blocks until this
/// transaction commits and then fails its own foreign key — in its
/// transaction rather than in the erase.
///
/// CALL IT ONCE, OVER THE WHOLE SET. The locks do last until the
/// transaction ends, so calling it per round of a fixpoint "works" — and
/// puts an arbitrarily long window between the rounds in which this
/// transaction holds some of the rows and is not yet asking for the rest.
/// A writer holding `FOR KEY SHARE` on a later row and waiting on an
/// earlier one turns that window into a deadlock, and `PostgreSQL` picks a
/// victim by which transaction is cheapest to abort, which is the one that
/// has not yet done its deletes: the erase. Computing the full set first
/// and locking it in one statement shrinks that window to the inside of
/// this statement.
///
/// The series handles are acquired before this lifecycle set. `ORDER BY t` is
/// the other half: two erases whose sets overlap then take the shared rows in
/// the same order and one waits instead of both dying.
/// It does not help against a writer, which takes its own locks in its own
/// order — nothing does, which is why a caller must also be prepared to
/// retry a `40P01`.
///
/// Handle resolution and the post-lock presence check are both scoped to
/// `owner`. If transfer wins after the caller's earlier ownership check, the
/// stale erase returns [`StorageError::Retryable`] without serializing the
/// destination owner's series behind its transaction lifetime.
///
/// # Errors
///
/// Returns storage errors from the lock statement.
/// `Proxiima.ErasureExport.selectionLockOrder`.
pub(crate) async fn lock_admissions_for_erase(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    ts: &[Uuid],
) -> Result<(), StorageError> {
    if ts.is_empty() {
        return Ok(());
    }
    // This is the mandatory seam before any admission `t` or row lock. The
    // caller has computed its complete footprint but has not started locking
    // it yet; acquire every named series handle here so a later series erase
    // only re-enters handles this transaction already owns.
    let handles: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT handle FROM proxiima_core.memory_including_forgotten
          WHERE t = ANY($1::uuid[]) AND owner_id = $2
          ORDER BY handle",
    )
    .bind(ts)
    .bind(owner.into_inner())
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    lock_memory_handles_tx(tx, &handles).await?;

    let present: Vec<Uuid> = sqlx::query_scalar(
        "SELECT t FROM proxiima_core.memory_including_forgotten
          WHERE t = ANY($1::uuid[]) AND owner_id = $2
          ORDER BY t",
    )
    .bind(ts)
    .bind(owner.into_inner())
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err)?;
    let mut expected = ts.to_vec();
    expected.sort_unstable();
    expected.dedup();
    if present != expected {
        return Err(StorageError::Retryable(
            "erase admission footprint changed before lifecycle lock acquisition".into(),
        ));
    }
    lock_lifecycle_targets_tx(tx, ts).await?;
    sqlx::query(LOCK_ADMISSIONS_SQL)
        .bind(ts)
        .execute(tx.as_mut())
        .await
        .map_err(map_err)?;
    Ok(())
}

const LOCK_ADMISSIONS_SQL: &str =
    "SELECT t FROM proxiima_core.memory WHERE t = ANY($1::uuid[]) ORDER BY t FOR UPDATE";

/// The blobs the given admissions cite, held.
///
/// Capture and lock in ONE statement, because doing one without the other
/// is never right and a seam between them is a line someone can delete.
/// `gc_unreferenced_blobs` decides "no admission cites this blob" and then
/// deletes it; `memory.blob_id` is `NO ACTION`, so a citation committed
/// between the deciding and the deleting makes the delete wait on the
/// citer's `FOR KEY SHARE`, and then raise `23503` and take the whole erase
/// down with it. `FOR UPDATE` taken here — before the erase loop, while the
/// citing rows are all still there — is what turns that into the citer
/// waiting on us and then failing its own foreign key in its own
/// transaction.
///
/// `FOR UPDATE` and not `FOR NO KEY UPDATE`. `FOR NO KEY UPDATE` is the
/// weaker mode that PERMITS concurrent key-share holders — exactly the
/// writer this has to exclude — so it would leave the race untouched while
/// looking like a fix. Measured on `PostgreSQL` 18, not assumed: against a
/// `FOR NO KEY UPDATE` holder a second session takes `FOR KEY SHARE` on the
/// same row immediately; against a `FOR UPDATE` holder it blocks until the
/// holder's transaction ends.
///
/// Locking every cited blob rather than only the orphans over-locks by
/// design: which of them are orphans is not known until the erase loop has
/// run, and a lock taken after the question is answered is a lock taken too
/// late. They are this owner's blobs and the transaction is short.
///
/// # Errors
///
/// Returns storage errors from the statement.
pub async fn cited_blobs_locked_for_erase(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    ts: &[Uuid],
) -> Result<Vec<Uuid>, StorageError> {
    if ts.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(CITED_BLOBS_LOCKED_SQL)
        .bind(ts)
        .bind(owner.into_inner())
        .fetch_all(tx.as_mut())
        .await
        .map_err(map_err)
}

/// The blobs the admissions about to be erased cite, locked against a
/// concurrent citation.
///
/// The `FOR UPDATE` binds to `b` — the one plain table in the outer
/// `FROM` — which is why the two-legged citation question lives in a CTE
/// rather than in a `UNION` the locking clause could not attach to.
const CITED_BLOBS_LOCKED_SQL: &str = "\
WITH cited AS (
    SELECT m.blob_id FROM proxiima_core.memory_including_forgotten m
     WHERE m.t = ANY($1::uuid[]) AND m.owner_id = $2 AND m.blob_id IS NOT NULL
)
SELECT b.blob_id FROM proxiima_core.blob b
 WHERE b.blob_id IN (SELECT blob_id FROM cited)
   AND b.owner_id = $2
 ORDER BY b.blob_id
   FOR UPDATE";

/// Delete each of `cited` that no admission still cites, with its upload
/// rows, and enqueue the objects that no other upload row names.
///
/// `gc_unreferenced_content`'s idiom, at the blob level, plus the refcount
/// a shared object needs when several upload rows name it.
/// `proxiima_core.blob` is
/// referenced by exactly two columns, `memory.blob_id` and
/// `blob_uploads.blob_id`, both `NO ACTION` — so "no
/// admission cites it" is the whole reference question. Citation schemas
/// are opaque and have no sidecar table, which is why
/// `OwnerSurfaces::for_registry` finds no cited-object family for
/// core or code to consult.
///
/// The three deletes and the enqueue are one statement so they share one
/// snapshot. That is what makes the object anti-join ask the right
/// question: "does a row OUTSIDE this orphan set name the key", evaluated
/// against the rows as they stood before any of them went, exactly as the
/// owner-erase arm evaluates it.
///
/// One snapshot is not one lock, though: the reference question is asked of
/// this transaction's snapshot and the delete is enforced against the
/// latest one, so a citation committed in between still aborts it. Every
/// candidate is held under `FOR UPDATE` from before the erase loop for
/// that; see [`cited_blobs_locked_for_erase`].
///
/// `b.owner_id = $1` is the Lean citation invariant restated
/// (`memory_cites m b -> memory_owner m = blob_owner b`). It costs nothing
/// when the invariant holds and, if it ever did not, leaves the row rather
/// than deleting another owner's blob.
// `Proxiima.ErasureExport.blobLiveness`.
async fn gc_unreferenced_blobs(
    tx: &mut Transaction<'_, Postgres>,
    owner_id: Uuid,
    cited: &[Uuid],
) -> Result<Vec<ColdPurgeEntry>, StorageError> {
    if cited.is_empty() {
        return Ok(Vec::new());
    }
    // One snapshot is still not one lock for the OBJECT question. The
    // anti-join below asks "does a row outside this orphan set name the key",
    // and another owner's erase asking the mirror-image question concurrently
    // would have both withhold and leak the bytes. The object-key fence is
    // what serializes the two; `FOR UPDATE` on `blob` cannot, because the
    // rows racing here belong to a different owner.
    let object_keys = crate::access::upload_keys::blob_upload_object_keys(tx, cited).await?;
    crate::access::fences::lock_object_keys_tx(tx, &object_keys).await?;
    sqlx::query_as::<_, (String, String)>(GC_UNREFERENCED_BLOBS_SQL)
        .bind(cited)
        .bind(owner_id)
        .bind(CANONICAL_PREFIX)
        .bind(TRANSFER_PREFIX)
        .fetch_all(tx.as_mut())
        .await
        .map_err(map_err)
        .map(|rows| {
            rows.into_iter()
                .map(|(object_key, object_store)| ColdPurgeEntry {
                    object_key,
                    object_store,
                })
                .collect()
        })
}

const GC_UNREFERENCED_BLOBS_SQL: &str = concat!(
    "\
WITH orphans AS MATERIALIZED (
    SELECT b.blob_id
      FROM proxiima_core.blob b
     WHERE b.blob_id = ANY($1::uuid[])
       AND b.owner_id = $2
       AND NOT EXISTS (
               SELECT 1 FROM proxiima_core.memory_including_forgotten m WHERE m.blob_id = b.blob_id
           )
),
enqueued AS (
    INSERT INTO proxiima_core.cold_purge_pending (object_key, owner_id, object_store)
    SELECT DISTINCT ON (u.object_store, k.object_key) k.object_key, u.owner_id, u.object_store
      FROM proxiima_core.blob_uploads u
      JOIN orphans o ON o.blob_id = u.blob_id ",
    upload_implied_keys_sql!(3, 4),
    "
     WHERE k.object_key IS NOT NULL
       AND NOT EXISTS (
               SELECT 1
                 FROM proxiima_core.blob_uploads other
                WHERE other.upload_id <> u.upload_id
                  AND NOT EXISTS (
                          SELECT 1 FROM orphans o2 WHERE o2.blob_id = other.blob_id
                      )
                  AND ",
    other_upload_implies_key_sql!(),
    "
           )
     ORDER BY u.object_store, k.object_key, u.upload_id
    ON CONFLICT (object_store, object_key) DO UPDATE
       SET enqueued_at = now(), next_attempt_at = now()
    RETURNING object_key, object_store
),
d_uploads AS (
    DELETE FROM proxiima_core.blob_uploads u
     USING orphans o
     WHERE u.blob_id = o.blob_id
),
d_blobs AS (
    DELETE FROM proxiima_core.blob b
     USING orphans o
     WHERE b.blob_id = o.blob_id
)
-- `d_uploads` and `d_blobs` are read by nothing on purpose: a
-- data-modifying WITH clause runs exactly once and to completion whether
-- or not the primary query reads its output.
SELECT object_key, object_store FROM enqueued"
);

/// The unreferenced-blob sweep statement, for the plan pin.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn gc_unreferenced_blobs_sql_for_tests() -> &'static str {
    GC_UNREFERENCED_BLOBS_SQL
}

// The forget/erase/hydrate suite. Crate-internal because it works at this
// layer deliberately: it stamps `sidecar_tables` lists by hand — including a
// registered table that does not exist in Postgres — to prove forget reads
// the stamp rather than the registry. The governed port would refuse those
// drafts, which is exactly why the test cannot be written above it.
#[cfg(test)]
#[path = "forget_pg_tests.rs"]
pub(crate) mod forget_pg_tests;

#[cfg(test)]
#[path = "forget_marks_pg_tests.rs"]
mod forget_marks_pg_tests;

#[cfg(test)]
mod drain_tests {
    use super::{DrainDecision, drain_debt};

    /// `Proxiima.ObjectMaintenance.drainDebt`, replayed over every input.
    #[test]
    fn drain_decisions_match_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let rows = vectors["Proxiima.ObjectMaintenance.drainDebt"]
            .as_array()
            .expect("drain vectors");
        assert_eq!(rows.len(), 16);
        for row in rows {
            let input: Vec<bool> = row["in"]
                .as_array()
                .expect("inputs")
                .iter()
                .map(|v| v.as_bool().expect("a boolean input"))
                .collect();
            let decided = match drain_debt(input[0], input[1], input[2], input[3]) {
                DrainDecision::Defer { .. } => "defer",
                DrainDecision::Keep => "keep",
                DrainDecision::Contest => "contest",
                DrainDecision::Delete => "delete",
            };
            assert_eq!(row["out"], decided, "{input:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ForgetLeg, OwnerSurfaces, forget_leg_sql};

    fn shipped() -> OwnerSurfaces {
        OwnerSurfaces::for_registry(
            &proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests(),
        )
    }

    /// The declared walk reaches exactly the three embedding tables and
    /// nothing else, with the embedding queue first (see
    /// `generated_forget_legs`). The sketch is not one of them since #488
    /// S14: it is the memory's own text, which a restore needs back.
    ///
    /// The key column is pinned too: all three are keyed on `entity_id`,
    /// not `t`. A walk that assumed `t` because the sidecar half does would
    /// delete nothing from any of them, and both lanes share
    /// `forget_leg_sql` precisely so that assumption cannot be made in one
    /// place and not the other.
    #[test]
    fn the_declared_forget_walk_is_exactly_the_derived_row_tables() {
        assert_eq!(
            shipped().generated_forget_legs(),
            vec![
                ("proxiima_core.embedding_jobs", "entity_id"),
                ("proxiima_core.embedding_heads", "entity_id"),
                ("proxiima_core.embeddings", "entity_id"),
            ]
        );
    }

    /// No surface resolves to `Unreachable`, and every leg this crate must
    /// execute is one it can build. The forget counterpart of
    /// `owner_erase`'s `every_declared_surface_has_a_leg_this_crate_can_run`.
    #[test]
    fn every_declared_surface_has_a_forget_leg_this_crate_can_run() {
        let surfaces = shipped();
        assert!(surfaces.surfaces().len() > 20);
        for surface in surfaces.surfaces() {
            match surfaces.forget_leg(surface.table) {
                ForgetLeg::Unreachable => panic!(
                    "{} resolves to Unreachable, which freeze should have refused",
                    surface.table
                ),
                ForgetLeg::Deleted { key_column } => {
                    forget_leg_sql(surface.table, key_column).unwrap_or_else(|e| {
                        panic!("{} is a leg this crate cannot build: {e}", surface.table)
                    });
                }
                ForgetLeg::Marked | ForgetLeg::Cascaded { .. } | ForgetLeg::Kept { .. } => {}
            }
        }
    }

    /// The statement, pinned. One shape serves both iteration sources.
    #[test]
    fn a_forget_leg_deletes_the_declared_key_column() {
        assert_eq!(
            forget_leg_sql("proxiima_core.embeddings", "entity_id")
                .expect("generates")
                .as_str(),
            "DELETE FROM proxiima_core.embeddings WHERE entity_id = $1"
        );
        assert!(
            forget_leg_sql("proxiima_core.embeddings", "entity_id; DROP TABLE x").is_err(),
            "the identifier whitelist is what makes this %I-equivalent"
        );
    }
}

#[cfg(test)]
mod erase_kept_partition_tests {
    use super::{ERASE_MEMORY_EXPLICIT, erase_kept_version_legs};
    use proxiima_core::owner_inverse::OwnerSurfaces;
    use proxiima_core::spiice::{EraseRule, ForgetLeg, KeyShape};

    /// The hard erase of one admission reaches every surface of the core
    /// contract that a memory or an entity keys and a forget keeps: by a named
    /// statement of its own, by the generated set, or by a cascade. Never two of
    /// the first two, never none. Only the erase witness stays
    /// (`Proxiima.ErasureExport.an_erased_version_takes_its_entity_keyed_rows`).
    #[test]
    fn explicit_and_generated_sets_partition_every_kept_version_keyed_surface() {
        let surfaces = OwnerSurfaces::for_registry(
            &proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests(),
        );
        let generated: Vec<&str> = erase_kept_version_legs(&surfaces)
            .into_iter()
            .map(|(table, _)| table)
            .collect();
        let mut kept = Vec::new();
        for surface in surfaces.surfaces() {
            let version_keyed = matches!(
                surface.key,
                KeyShape::MemoryT { .. } | KeyShape::EntityT { .. }
            );
            if !version_keyed
                || !matches!(surfaces.forget_leg(surface.table), ForgetLeg::Kept { .. })
                || matches!(
                    surface.erase,
                    EraseRule::Never { .. } | EraseRule::Cascade { .. }
                )
            {
                continue;
            }
            let table = surface.table;
            assert!(
                ERASE_MEMORY_EXPLICIT.contains(&table) != generated.contains(&table),
                "{table} must be reached by exactly one of the explicit and generated sets"
            );
            kept.push(table);
        }
        for table in &generated {
            assert!(
                kept.contains(table),
                "{table} is not a kept version-keyed surface"
            );
        }
        for table in [
            "proxiima_core.memory_external_origin",
            "proxiima_core.sketch",
        ] {
            assert!(
                generated.contains(&table),
                "{table} is reached by the generated set: {generated:?}"
            );
        }
    }
}
