//! Owner, source, scope and object-key advisory-lock fences.

use crate::error::map_err;
use proxiima_core::scope::ScopeKind;
use proxiima_core::{OwnerId, StorageError};
use sqlx::{PgConnection, Postgres, Transaction};

/// Take the tables a schema evolution locks, in its order, before an erase,
/// owner import or host vector commit takes its first fence.
///
/// A schema evolution locks these four tables in SHARE ROW EXCLUSIVE mode
/// before it touches a row or a fence. A transaction that takes ROW
/// EXCLUSIVE on them first waits for a running evolution while it holds
/// nothing the evolution needs, and an evolution that starts later waits for
/// it while it holds nothing either, so the two cannot wait for each other.
/// The erase also selects its rows only after an evolution that replaces them
/// has committed.
///
/// # Errors
///
/// Returns [`StorageError`] when the wait runs into the transaction's lock
/// timeout (retryable) or Postgres refuses the lock.
pub(crate) async fn lock_evolution_tables_tx(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<(), StorageError> {
    sqlx::query(
        "LOCK TABLE proxiima_core.memory, proxiima_core.goal_head, proxiima_core.goal, \
         proxiima_core.blob IN ROW EXCLUSIVE MODE",
    )
    .execute(tx.as_mut())
    .await
    .map_err(map_err)?;
    Ok(())
}

/// The owner admission fence is a distinct advisory-lock namespace from
/// lifecycle keys and Memory series handles. Its key is the owner id alone
/// (`proxiima-owner-fence:<uuid>`): one id is one owner. Memory and Goal admission hold
/// this lock in shared mode, and so does every transaction that takes a version
/// lock (`proxiima_core.lock_pin_targets`) on a row of the owner. Source-scoped
/// erase also holds it shared while taking its source fence exclusively;
/// whole-owner erase takes the single-owner fence exclusively, which excludes
/// every version-lock holder on the owner's rows, so it takes no version, handle
/// or origin locks of its own. Multi-owner transfers use the separate
/// canonical-order exclusive helper below. The shared fence refuses an owner
/// a whole personal owner erase removed
/// (`Proxiima.ErasureExport.removedOwnerOrder`).
///
/// # Errors
///
/// Returns [`StorageError`] when Postgres cannot acquire the transaction
/// advisory lock.
pub async fn lock_owner_fence_shared_tx(
    tx: &mut PgConnection,
    owner: &OwnerId,
) -> Result<(), StorageError> {
    lock_owner_fences(tx, std::slice::from_ref(owner), false).await
}

/// Acquire shared owner fences in canonical owner order for a multi-owner
/// admission. Batched Goal writes use this before touching their handles and
/// lifecycle targets; sorting prevents crossed batches from forming an
/// owner-fence cycle. Transfers do not use shared fences: their two endpoints
/// need the exclusive helper below so an owner-scoped erase cannot interleave
/// with the move.
pub(crate) async fn lock_owner_fences_shared_tx(
    tx: &mut Transaction<'_, Postgres>,
    owners: &[OwnerId],
) -> Result<(), StorageError> {
    lock_owner_fences(tx, owners, false).await
}

/// Acquire an exclusive owner fence for the whole-owner erase boundary,
/// through `proxiima_core.lock_owner_fence_for_erase`: the one acquisition
/// that does not refuse a removed owner, so an erase of an owner it already
/// removed finishes (`Proxiima.ErasureExport.removedOwnerOrder`). Only the
/// erase calls it; the runtime role may not execute it.
pub(crate) async fn lock_owner_fence_for_erase_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
) -> Result<(), StorageError> {
    sqlx::query("SELECT proxiima_core.lock_owner_fence_for_erase($1)")
        .bind(owner.into_inner())
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Acquire a shared owner fence for a source-scope erase, through
/// `proxiima_core.lock_owner_fence_shared_for_erase`: like the whole erase's
/// own acquisition, it does not refuse a removed owner, so the erase answers
/// its admission (`Proxiima.ErasureExport.removedOwnerOrder`). Only the erase
/// calls it; the runtime role may not execute it.
pub(crate) async fn lock_owner_fence_shared_for_erase_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
) -> Result<(), StorageError> {
    sqlx::query("SELECT proxiima_core.lock_owner_fence_shared_for_erase($1)")
        .bind(owner.into_inner())
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Non-blocking shared owner fence (`try_lock` counterpart of
/// [`lock_owner_fence_shared_tx`]): returns `false` while a whole-owner erase
/// or transfer holds the owner's exclusive fence. Allows background vector
/// debt drain and sweep repair to serialize against whole-owner erase while
/// keeping whole-owner erase at O(1) advisory locks regardless of corpus size.
///
/// It does not refuse a removed owner, and need not: the erase that removed
/// the owner settled its debt, and no row of a removed owner can be written
/// again, since every other fence acquisition refuses it, so the drain finds
/// nothing of that owner to settle.
pub(crate) async fn try_lock_owner_fence_shared(
    tx: &mut sqlx::PgConnection,
    owner: OwnerId,
) -> Result<bool, StorageError> {
    sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock_shared(
             hashtextextended('proxiima-owner-fence:' || $1::text, 0)
         )",
    )
    .bind(owner.into_inner())
    .fetch_one(tx)
    .await
    .map_err(map_err)
}

/// Acquire exclusive owner fences in canonical order for an ownership move.
///
/// Transfer can add a sourced series to either endpoint's source scope while
/// it removes the same series from the other. Taking both owner boundaries
/// exclusively makes either source-scoped or whole-owner erase linearize
/// wholly before or after that move, without discovering a new source lock
/// after series locks. The same canonical order prevents crossed transfers
/// from forming an owner-fence cycle.
pub(crate) async fn lock_owner_fences_exclusive_tx(
    tx: &mut Transaction<'_, Postgres>,
    owners: &[OwnerId],
) -> Result<(), StorageError> {
    lock_owner_fences(tx, owners, true).await
}

/// The owner-fence acquisition for every caller but the erase. The entry
/// points above differ only in arity and lock mode; the key, the sorted order,
/// the exclusive-owner record and the refusal of a removed owner live in
/// `proxiima_core.lock_owner_fences`.
async fn lock_owner_fences(
    tx: &mut PgConnection,
    owners: &[OwnerId],
    exclusive: bool,
) -> Result<(), StorageError> {
    let ids: Vec<uuid::Uuid> = owners.iter().map(|owner| owner.into_inner()).collect();
    sqlx::query("SELECT proxiima_core.lock_owner_fences($1, $2)")
        .bind(&ids)
        .bind(exclusive)
        .execute(tx)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// What [`take_write_fences_tx`] takes beside the source fences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerStep {
    /// The owner's shared fence, and the owner's row after the source fences.
    FenceAndRegister,
    /// The owner's shared fence; the caller registers the owner later.
    Fence,
    /// Nothing: this transaction holds the fence and ensured the row.
    Held,
}

/// The fences a write takes before it claims a key or writes a row, in one
/// round trip: the owner's, then those of `sources` in the order given. The
/// owner portion is deliberately repeated in a source's key, so a source label
/// shared by two owners never serializes them.
pub(crate) async fn take_write_fences_tx(
    tx: &mut PgConnection,
    owner: &OwnerId,
    step: OwnerStep,
    sources: &[String],
) -> Result<(), StorageError> {
    if step == OwnerStep::Held && sources.is_empty() {
        return Ok(());
    }
    sqlx::query("SELECT proxiima_core.take_write_fences($1, $2, $3, $4)")
        .bind(owner.into_inner())
        .bind(step == OwnerStep::Held)
        .bind(sources)
        .bind(step == OwnerStep::FenceAndRegister)
        .execute(tx)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Exclusive source-scope erase fence.  The caller must already hold the
/// owner's shared fence, preserving owner -> source ordering.
pub(crate) async fn lock_source_fence_exclusive_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner: &OwnerId,
    source: &str,
) -> Result<(), StorageError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(
                    hashtextextended('proxiima-source-fence:' || $1::text || ':' || $2, 0))",
    )
    .bind(owner.into_inner())
    .bind(source)
    .execute(&mut **tx)
    .await
    .map_err(map_err)?;
    Ok(())
}

/// The spiice-owned lifecycle-scope fence — one substrate namespace for
/// every declared scope, whatever the spiice calls it.
///
/// A scope is a lifecycle the substrate could not previously see. Its rows
/// carry a bare `<scope>_id uuid` with no foreign key into the spiice's
/// registry, so the row lock an erase takes on the registry row constrains
/// nothing else, and two writes into two different scopes of one owner share
/// the owner fence and the one source fence with each other — neither
/// separates a scope's erase from a write into that same scope. This key
/// does.
///
/// Key: `proxiima-scope-fence:<scope_kind>:<owner_id>:<scope_id>`.
/// The scope KIND leads because two spiices' scopes must not collide on a
/// shared uuid, and the owner portion is repeated for the reason the source
/// fence repeats it: a scope id that somehow appeared under two owners must
/// never serialize them. Scope ids are NEVER hashed into the Memory
/// `t`/handle namespace — a scope is not an admission, and the alias would
/// make a scope id collide with a series handle.
///
/// Position in the global order: AFTER the owner and source fences, BEFORE
/// the Memory handle and lifecycle `t` locks and every row the write
/// touches. Writers take it shared, an erase takes it exclusive: the thing
/// a scope fence excludes is the erase, not the other writers into the same
/// scope.
const LOCK_SCOPE_FENCE_SHARED_SQL: &str = "\
SELECT pg_advisory_xact_lock_shared(
           hashtextextended(
               'proxiima-scope-fence:' || $1 || ':' || $2::text || ':' || $3::text,
               0
           )
       )";

const LOCK_SCOPE_FENCE_EXCLUSIVE_SQL: &str = "\
SELECT pg_advisory_xact_lock(
           hashtextextended(
               'proxiima-scope-fence:' || $1 || ':' || $2::text || ':' || $3::text,
               0
           )
       )";

/// Take one declared scope's fence SHARED, in an already-open transaction.
///
/// The admission side. Every transaction that persists a payload declaring
/// this scope takes it, before its handle/`t` locks, and re-asks under it
/// whether the scope's registry row is still there. Several writers into one
/// scope hold it together; the scope's eraser does not join them.
///
/// # Errors
///
/// [`StorageError`] when Postgres cannot acquire the advisory lock.
pub async fn lock_scope_fence_shared_tx(
    tx: &mut Transaction<'_, Postgres>,
    kind: ScopeKind,
    owner: &OwnerId,
    scope_id: uuid::Uuid,
) -> Result<(), StorageError> {
    lock_scope_fence(tx, kind, owner, scope_id, false).await
}

/// Take one declared scope's fence EXCLUSIVELY, in an already-open
/// transaction.
///
/// The erase side, and the reason the fence exists. A spiice's scope erase
/// takes it BEFORE it reads anything it intends to delete — fence before
/// select — so the footprint it computes is exact by construction rather
/// than by re-checking afterwards: a later writer waits here, and an earlier
/// one has already committed and is in the footprint.
///
/// # Errors
///
/// [`StorageError`] when Postgres cannot acquire the advisory lock.
pub async fn lock_scope_fence_exclusive_tx(
    tx: &mut Transaction<'_, Postgres>,
    kind: ScopeKind,
    owner: &OwnerId,
    scope_id: uuid::Uuid,
) -> Result<(), StorageError> {
    lock_scope_fence(tx, kind, owner, scope_id, true).await
}

/// One key, one bind chain; only the lock function differs by mode — the
/// same shape the owner and source fences above use, and for the same
/// reason: SQL cannot parameterize a function name, so the two constants
/// read side by side and a drift between them is visible.
async fn lock_scope_fence(
    tx: &mut Transaction<'_, Postgres>,
    kind: ScopeKind,
    owner: &OwnerId,
    scope_id: uuid::Uuid,
    exclusive: bool,
) -> Result<(), StorageError> {
    let sql = if exclusive {
        LOCK_SCOPE_FENCE_EXCLUSIVE_SQL
    } else {
        LOCK_SCOPE_FENCE_SHARED_SQL
    };
    sqlx::query(sql)
        .bind(kind.as_str())
        .bind(owner.into_inner())
        .bind(scope_id)
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Object-key fence: its own advisory-lock namespace, keyed by the object key
/// itself.
///
/// The invariant it buys: **every writer that creates, moves or destroys a
/// `blob_uploads` row's reference to an object key holds this lock, and every
/// reader that decides whether the object may be destroyed holds it too.**
/// That is what makes the retain anti-join ("no surviving `blob_uploads` row
/// names this key") true AT DECISION TIME rather than true of a READ
/// COMMITTED snapshot. Advisory xact locks are held to commit, so the second
/// of two concurrent erasers of a shared mounted object waits, then observes
/// the first's committed deletes — and the object is enqueued exactly once
/// instead of withheld by both.
///
/// Position in the global order: AFTER the owner and source fences, AFTER the
/// Memory handle and lifecycle `t` locks, and AFTER any row lock the caller
/// already holds — and BEFORE the retain/purge decision and the
/// `cold_purge_pending` insert that follows it. Erase is the one caller that
/// takes it before its row locks, because its rows are the ones the anti-join
/// is about; the pair can therefore still deadlock against a caller that
/// locked its row first, which is a `40P01` and exactly what the bounded
/// retry around both transactions is for.
///
/// Only `blob_uploads` keys are many-to-one, so only they are in this
/// namespace.
///
/// Takers: whole-owner erase (only keys another owner's upload also names; the
/// rest are covered by the owner fence every other taker holds), source-scope
/// erase (every key its blobs imply), upload
/// abort, the stage locator write, blob GC, and the two transfer legs that
/// re-home an upload row over an object — the in-place move and the mount.
///
/// # Errors
///
/// Returns [`StorageError`] when Postgres cannot acquire the transaction
/// advisory lock.
pub async fn lock_object_keys_tx(
    tx: &mut Transaction<'_, Postgres>,
    object_keys: &[String],
) -> Result<(), StorageError> {
    if object_keys.is_empty() {
        return Ok(());
    }
    // Sorted and deduplicated for the same reason the owner fences are:
    // crossed callers holding two keys each must agree on one order, and one
    // round trip must not take the same lock twice.
    let mut keys: Vec<&str> = object_keys.iter().map(String::as_str).collect();
    keys.sort_unstable();
    keys.dedup();
    sqlx::query(LOCK_OBJECT_KEYS_SQL)
        .bind(&keys)
        .execute(&mut **tx)
        .await
        .map_err(map_err)?;
    Ok(())
}

const LOCK_OBJECT_KEYS_SQL: &str = "\
SELECT pg_advisory_xact_lock(
           hashtextextended('proxiima-object-key:' || k, 0)
       )
  FROM unnest($1::text[]) AS f(k)";
