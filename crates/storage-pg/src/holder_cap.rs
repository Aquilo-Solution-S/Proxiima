//! A host's caps on what one person holds and on what one space holds, what
//! each holder holds, and the account a group's memories count against
//! (`Proxiima.HolderCaps`).
//!
//! A live memory counts against its holder (`proxiima_core.holder_of`): the
//! person whose own space holds it; in a group, the writer of its current
//! version while the writer is a registered person with a role there,
//! otherwise the group's account.
//! The engine enforces a cap where the write commits, by a trigger over
//! `proxiima_core.holder_cap` (see `definitions/triggers.sql`); a write past it
//! is refused with [`proxiima_core::StorageRule::HolderCapMemories`] or
//! [`proxiima_core::StorageRule::HolderCapCitedBytes`], and a write past a
//! space's cap with [`proxiima_core::StorageRule::SpaceCapMemories`].

use proxiima_core::{GroupId, OwnerId, Relation, StorageError};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::PgPlatformScope;
use crate::error::map_err;
use crate::sidecars::int_to_u64;

/// A host's cap for one person; `None` is no cap on that count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HolderCap {
    /// The most live memories the person may hold: one per series whose
    /// current version is not forgotten and counts against them.
    pub memories: Option<u64>,
    /// The most bytes the person's live memories may cite: per space and
    /// writer, the distinct blobs they cite, each sized by the largest
    /// declared size of any upload of it, whatever its status.
    pub cited_bytes: Option<u64>,
}

/// What a holder holds, counted as [`HolderCap`] bounds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HolderHoldings {
    /// Live memories: one per series whose current version is not forgotten.
    pub memories: u64,
    /// Bytes of the distinct blobs the live memories cite, per space and
    /// writer, each sized by the largest declared size of any upload of it.
    pub cited_bytes: u64,
}

/// A byte total the database sums as `numeric`, read once into the API's `u64`.
fn bytes_to_u64(total: &str) -> Result<u64, StorageError> {
    total.parse().map_err(|_| {
        StorageError::ConstraintViolation(format!(
            "the holder's cited bytes ({total}) do not fit in a u64"
        ))
    })
}

fn cap_column(value: Option<u64>, column: &str) -> Result<Option<i64>, StorageError> {
    value
        .map(|value| {
            i64::try_from(value).map_err(|_| {
                StorageError::ConstraintViolation(format!("holder cap {column} exceeds i64::MAX"))
            })
        })
        .transpose()
}

/// Set `holder`'s cap, replacing any earlier one; an all-`None` cap lifts it.
///
/// The store's first cap counts the whole store, and lifting its last cap
/// drops the counters (`Proxiima.HolderCaps.counterWork`); between them a
/// write costs two counter updates however much its holder holds. A cap
/// refuses nothing the holder already holds. The call runs in its own
/// platform-scope transaction, begun by `scope` and committed here. A host
/// that must set a cap inside its own transaction calls
/// `proxiima_core.set_holder_cap` in it as SQL, under the guard (the
/// table-owning role and the platform setting, in a READ COMMITTED
/// transaction). Every cap change holds the cap regime exclusively, so it
/// waits for every write that is committing; one made in a transaction that
/// also writes can lose a lock cycle with another writer, which answers
/// [`StorageError::Retryable`], and a host runs it again.
///
/// Like any committing write, a call that is dropped or times out may or may
/// not have committed. Each call replaces the cap: the last one to commit
/// stands.
///
/// # Errors
///
/// [`StorageError::ConstraintViolation`] for a value above `i64::MAX`,
/// [`StorageError::Conflict`] for a holder that is not a registered person,
/// and the database's refusal otherwise.
pub async fn set_holder_cap(
    scope: &PgPlatformScope,
    holder: OwnerId,
    cap: HolderCap,
) -> Result<(), StorageError> {
    let memories = cap_column(cap.memories, "memories")?;
    let cited_bytes = cap_column(cap.cited_bytes, "cited_bytes")?;
    let mut tx = scope.begin().await?;
    sqlx::query("SELECT proxiima_core.set_holder_cap($1, $2, $3)")
        .bind(holder.into_inner())
        .bind(memories)
        .bind(cited_bytes)
        .execute(&mut *tx)
        .await
        .map_err(map_err)?;
    tx.commit().await.map_err(map_err)
}

/// Set `space`'s cap on the live memories it holds, whoever wrote them,
/// replacing any earlier one; `None` lifts it and leaves the space uncapped.
///
/// The cap shares the holder caps' counters and regime: the store's first
/// holder or space cap counts the store, its last lift drops the counters, and
/// the change holds the cap regime exclusively, so it waits for every write
/// that is committing (`Proxiima.HolderCaps.counterWork`). The commit-time
/// check reads the space's total, which every write that changes it holds
/// until it commits, so concurrent writes and a batch alike stop at the cap
/// (`Proxiima.HolderCaps.holderCapRefuses`). A cap refuses nothing the space
/// already holds. The call runs in its own platform-scope transaction, begun
/// by `scope` and committed here; a host that sets it inside its own
/// transaction calls `proxiima_core.set_space_cap` there as SQL, under the
/// guard [`set_holder_cap`] names, before that transaction writes memories: a
/// census counts what it already wrote as held, and the check then sees no
/// raise for it.
///
/// # Errors
///
/// [`StorageError::ConstraintViolation`] for a value above `i64::MAX`,
/// [`StorageError::Conflict`] for a cap on a space that is not a registered
/// owner, and the database's refusal otherwise.
pub async fn set_space_cap(
    scope: &PgPlatformScope,
    space: OwnerId,
    memories: Option<u64>,
) -> Result<(), StorageError> {
    let memories = cap_column(memories, "memories")?;
    let mut tx = scope.begin().await?;
    sqlx::query("SELECT proxiima_core.set_space_cap($1, $2)")
        .bind(space.into_inner())
        .bind(memories)
        .execute(&mut *tx)
        .await
        .map_err(map_err)?;
    tx.commit().await.map_err(map_err)
}

/// Name `account` as the person `group`'s memories count against when their
/// writer has no role in it, or clear it with `None`, on the host's own
/// platform-scoped READ COMMITTED transaction (pass `&mut *tx`). It holds the
/// group's tree as a membership write does, and the old and the new account as
/// a commit-time check holds them, so it orders with the group's memory
/// writes, membership changes and every check of either account.
///
/// The account must hold a direct `admin` row in the group, and while it is
/// named the engine refuses ending or lowering that row; both refusals are
/// [`proxiima_core::StorageRule::GroupAccountAdmin`]
/// (`Proxiima.HolderCaps.adminRowWriteAdmitted`). To hand a group over, the
/// host adds the new account's `admin` row, names it here, then removes the
/// old row, in one transaction.
///
/// # Errors
///
/// [`StorageError::Refused`] as above, [`StorageError::Conflict`] for a
/// `group` that is not a registered group, and the database's refusal
/// otherwise.
pub async fn set_group_account(
    conn: &mut PgConnection,
    group: GroupId,
    account: Option<OwnerId>,
) -> Result<(), StorageError> {
    sqlx::query("SELECT proxiima_core.set_group_account($1, $2)")
        .bind(group.into_inner())
        .bind(account.map(OwnerId::into_inner))
        .execute(conn)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Take every member and every subgroup out of `group` and clear its account,
/// on the host's own platform-scoped READ COMMITTED transaction (pass
/// `&mut *tx`): what ending each membership with
/// [`remove_group_member`](crate::remove_group_member) and clearing the
/// account with [`set_group_account`] does, in one call that holds each lock
/// those removals take before the first row leaves, a kind at a time and each
/// kind in id order (`Proxiima.HolderCaps.batchLockOrder`). A group with no
/// member still has its account cleared.
///
/// # Errors
///
/// [`StorageError::Refused`] outside platform scope or READ COMMITTED, and the
/// database's refusal otherwise.
pub async fn empty_group(conn: &mut PgConnection, group: GroupId) -> Result<(), StorageError> {
    sqlx::query("SELECT proxiima_core.empty_group($1)")
        .bind(group.into_inner())
        .execute(conn)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Move the group `moved` out of the group that holds it, if one does, into
/// `entered` as `relation`, on the host's own platform-scoped READ COMMITTED
/// transaction (pass `&mut *tx`): what removing the old edge with
/// [`remove_group_member`](crate::remove_group_member) and adding the new one
/// with [`add_group_member`](crate::add_group_member) does, in one call that
/// holds each lock both take before either edge changes, a kind at a time and
/// each kind in id order (`Proxiima.HolderCaps.batchLockOrder`). Both groups
/// must be registered.
///
/// # Errors
///
/// [`StorageError::Refused`] outside platform scope or READ COMMITTED, for a
/// group moved into itself or below itself, and the database's refusal
/// otherwise.
pub async fn move_group(
    conn: &mut PgConnection,
    moved: GroupId,
    entered: GroupId,
    relation: Relation,
) -> Result<(), StorageError> {
    sqlx::query("SELECT proxiima_core.move_group($1, $2, $3)")
        .bind(moved.into_inner())
        .bind(entered.into_inner())
        .bind(relation)
        .execute(conn)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Whom a live memory of `space` written by `writer` counts against
/// (`Proxiima.HolderCaps.holderOf`), on the host's own platform-scoped
/// transaction: `None` in a group that names no account, for a writer with
/// no role in it.
///
/// # Errors
///
/// The database's refusal.
pub async fn holder_of(
    conn: &mut PgConnection,
    space: OwnerId,
    writer: Uuid,
) -> Result<Option<OwnerId>, StorageError> {
    let holder: Option<Uuid> = sqlx::query_scalar("SELECT proxiima_core.holder_of($1, $2)")
        .bind(space.into_inner())
        .bind(writer)
        .fetch_one(conn)
        .await
        .map_err(map_err)?;
    Ok(holder.map(OwnerId::new))
}

/// Hold, until the transaction ends, what an erase of `space` takes at its
/// commit: the cap regime shared and, while some holder has a cap, the
/// space's group tree shared. An erase takes them first, so a cap being set or
/// a change of roles waits for the erase, or fails it, before it pays anything
/// outside the database. An erase only settles, so it holds no holder.
pub(crate) async fn hold_for_erase(
    conn: &mut PgConnection,
    space: &OwnerId,
) -> Result<(), StorageError> {
    sqlx::query("SELECT proxiima_core.holder_hold($1)")
        .bind(space.into_inner())
        .execute(conn)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Commit `tx` after checking each holder and space it raised against its
/// cap, once every change of the transaction is counted. Every write the engine commits
/// goes through this; a host that writes memories on its own transaction and
/// wants its caps enforced commits through it as well.
///
/// This is the commit that refuses over a cap
/// (`Proxiima.HolderCaps.CommittedBy.theEnginesCommit`,
/// `Proxiima.HolderCaps.commitDoes`). A host that commits its own transaction
/// with `commit()` instead counts every change and refuses nothing
/// (`Proxiima.HolderCaps.every_commit_counts`,
/// `Proxiima.HolderCaps.a_hosts_own_commit_refuses_nothing`): the holder then
/// stands over its cap, as after a departure, and its next adding write is
/// refused. The counters follow the rows at either commit through the
/// `memory_head_holder` triggers, which are deferred and only count.
///
/// The check and the commit run on their own task, so a caller that stops
/// waiting cannot cancel the commit midway. The check covers what was written
/// up to the handle that commits: a handle nested in another transaction only
/// releases its savepoint, and the enclosing transaction is not checked.
///
/// # Errors
///
/// [`StorageError::Refused`] with [`proxiima_core::StorageRule::HolderCapMemories`]
/// or [`proxiima_core::StorageRule::HolderCapCitedBytes`] when the transaction
/// raised a holder and leaves them over a cap
/// (`Proxiima.HolderCaps.holderCapRefuses`),
/// [`proxiima_core::StorageRule::SpaceCapMemories`] when it raised a space and
/// leaves it over its cap (`Proxiima.HolderCaps.holderCapRefuses`), and the
/// database's error otherwise.
pub async fn commit_with_holder_caps(
    mut tx: Transaction<'static, Postgres>,
) -> Result<(), StorageError> {
    tokio::spawn(async move {
        sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
            .execute(&mut *tx)
            .await
            .map_err(map_err)?;
        sqlx::query("SELECT proxiima_core.holder_cap_commit_check()")
            .execute(&mut *tx)
            .await
            .map_err(map_err)?;
        tx.commit().await.map_err(map_err)
    })
    .await
    .map_err(|error| StorageError::Internal(format!("the commit task failed: {error}")))?
}

/// What each of `holders` holds, in one statement of a platform-scope
/// transaction of its own, begun by `scope`; a holder with nothing answers
/// zeros. It recounts from the rows and needs no counter, so it answers on a
/// store with no cap. The maintained byte totals charge a blob when its first
/// counted citation arrives and refund it when its last leaves; a change to
/// its upload record in between is not re-charged, so the two may differ.
///
/// # Errors
///
/// The database's refusal, [`StorageError::Internal`] for a negative count, or
/// [`StorageError::ConstraintViolation`] for a byte total above `u64::MAX`.
pub async fn holder_holdings(
    scope: &PgPlatformScope,
    holders: &[OwnerId],
) -> Result<Vec<(OwnerId, HolderHoldings)>, StorageError> {
    let holders: Vec<Uuid> = holders.iter().copied().map(OwnerId::into_inner).collect();
    let mut tx = scope.begin().await?;
    let rows: Vec<(Uuid, i64, String)> = sqlx::query_as(
        "SELECT holder_id, memories, cited_bytes::text
           FROM proxiima_core.holder_holdings($1::uuid[])
          ORDER BY holder_id",
    )
    .bind(&holders)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_err)?;
    rows.into_iter()
        .map(|(holder, memories, cited_bytes)| {
            Ok((
                OwnerId::new(holder),
                HolderHoldings {
                    memories: int_to_u64(memories, "memories")?,
                    cited_bytes: bytes_to_u64(&cited_bytes)?,
                },
            ))
        })
        .collect()
}
