//! A host's caps on what one owner holds, and what each owner holds.
//!
//! The engine enforces a cap where the write commits, by a trigger over
//! `proxiima_core.owner_cap` (see `definitions/triggers.sql`); a write past it
//! is refused with [`proxiima_core::StorageRule::OwnerCapMemories`] or
//! [`proxiima_core::StorageRule::OwnerCapCitedBytes`]. These two functions are the host's
//! surface: set a cap, read the holdings the cap is checked against.

use proxiima_core::{OwnerId, StorageError};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::PgPlatformScope;
use crate::error::map_err;
use crate::sidecars::int_to_u64;

/// A host's cap for one owner; `None` is no cap on that count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OwnerCap {
    /// The most live memories the owner may hold: one per series whose
    /// current version is not forgotten.
    pub memories: Option<u64>,
    /// The most bytes the owner's live memories may cite: the distinct blobs
    /// they cite, each sized by the largest declared size of any upload of
    /// it, whatever its status.
    pub cited_bytes: Option<u64>,
}

/// What an owner holds, counted as [`OwnerCap`] bounds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerHoldings {
    /// Live memories: one per series whose current version is not forgotten.
    pub memories: u64,
    /// Bytes of the distinct blobs the live memories cite, each sized by the
    /// largest declared size of any upload of it, whatever its status.
    pub cited_bytes: u64,
}

/// A byte total the database sums as `numeric`, read once into the API's `u64`.
fn bytes_to_u64(total: &str) -> Result<u64, StorageError> {
    total.parse().map_err(|_| {
        StorageError::ConstraintViolation(format!(
            "the owner's cited bytes ({total}) do not fit in a u64"
        ))
    })
}

fn cap_column(value: Option<u64>, column: &str) -> Result<Option<i64>, StorageError> {
    value
        .map(|value| {
            i64::try_from(value).map_err(|_| {
                StorageError::ConstraintViolation(format!("owner cap {column} exceeds i64::MAX"))
            })
        })
        .transpose()
}

/// Set `owner`'s cap, replacing any earlier one; an all-`None` cap lifts it
/// and drops the accounting kept for it.
///
/// A cap's first setting counts what the owner holds, so the owner's later
/// writes cost one counter update however much it holds. It refuses nothing the
/// owner already holds. The call runs in its own platform-scope transaction,
/// begun by `scope` and committed here: it never touches a caller's
/// transaction, and a refused call leaves no cap change. A host that must set a
/// cap inside its own transaction calls `proxiima_core.set_owner_cap` in it as
/// SQL, under the guard (the table-owning role and the platform setting, in a
/// READ COMMITTED transaction); that call counts the transaction's own writes
/// first. It needs a registered owner (the row is locked until the commit), can
/// lose a lock cycle with a writer, which answers [`StorageError::Retryable`],
/// and a host runs it again.
///
/// Like any committing write, a call that is dropped or times out may or may
/// not have committed. Each call replaces the cap: the last one to commit
/// stands.
///
/// # Errors
///
/// [`StorageError::ConstraintViolation`] for a value above `i64::MAX`,
/// [`StorageError::Conflict`] for an unregistered owner, and the database's
/// refusal otherwise.
pub async fn set_owner_cap(
    scope: &PgPlatformScope,
    owner: OwnerId,
    cap: OwnerCap,
) -> Result<(), StorageError> {
    let memories = cap_column(cap.memories, "memories")?;
    let cited_bytes = cap_column(cap.cited_bytes, "cited_bytes")?;
    let mut tx = scope.begin().await?;
    sqlx::query("SELECT proxiima_core.set_owner_cap($1, $2, $3)")
        .bind(owner.into_inner())
        .bind(memories)
        .bind(cited_bytes)
        .execute(&mut *tx)
        .await
        .map_err(map_err)?;
    tx.commit().await.map_err(map_err)
}

/// Hold `owner`'s cap lock shared and, when the owner has a cap, its cap row,
/// until the transaction ends. An erase takes them first, so a cap being set
/// and a writer of another source of the owner wait for the erase, or fail it,
/// before it pays anything outside the database; the commit-time reconcile
/// then holds both already. The row is read by the database under the
/// platform scope, so the erase's own scope does not hide it.
pub(crate) async fn hold_owner_cap_shared(
    conn: &mut PgConnection,
    owner: &OwnerId,
) -> Result<(), StorageError> {
    sqlx::query("SELECT proxiima_core.owner_cap_hold($1)")
        .bind(owner.into_inner())
        .execute(conn)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Commit `tx` after checking each owner it changed against its cap, once
/// every change of the transaction is counted. Every write the engine commits
/// goes through this; a host that writes memories on its own transaction and
/// wants its caps enforced commits through it as well.
///
/// The check and the commit run on their own task, so a caller that stops
/// waiting cannot cancel the commit midway. The check covers what was written
/// up to the handle that commits: a handle nested in another transaction only
/// releases its savepoint, and the enclosing transaction is not checked.
///
/// # Errors
///
/// [`StorageError::Refused`] with [`proxiima_core::StorageRule::OwnerCapMemories`]
/// or [`proxiima_core::StorageRule::OwnerCapCitedBytes`] when the transaction
/// leaves an owner over a cap it raised, and the database's error otherwise.
pub async fn commit_with_owner_caps(
    mut tx: Transaction<'static, Postgres>,
) -> Result<(), StorageError> {
    tokio::spawn(async move {
        sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
            .execute(&mut *tx)
            .await
            .map_err(map_err)?;
        sqlx::query("SELECT proxiima_core.owner_cap_commit_check()")
            .execute(&mut *tx)
            .await
            .map_err(map_err)?;
        tx.commit().await.map_err(map_err)
    })
    .await
    .map_err(|error| StorageError::Internal(format!("the commit task failed: {error}")))?
}

/// What each of `owners` holds, in one statement of a platform-scope
/// transaction of its own, begun by `scope`; an owner with nothing answers
/// zeros. It recounts: the maintained byte
/// total charges a blob when its first counted citation arrives and refunds it
/// when its last leaves; a change to its upload record in between is not
/// re-charged, so the two may differ.
///
/// # Errors
///
/// The database's refusal, [`StorageError::Internal`] for a negative count, or
/// [`StorageError::ConstraintViolation`] for a byte total above `u64::MAX`.
pub async fn owner_holdings(
    scope: &PgPlatformScope,
    owners: &[OwnerId],
) -> Result<Vec<(OwnerId, OwnerHoldings)>, StorageError> {
    let owners: Vec<Uuid> = owners.iter().copied().map(OwnerId::into_inner).collect();
    let mut tx = scope.begin().await?;
    let rows: Vec<(Uuid, i64, String)> = sqlx::query_as(
        "SELECT owner_id, memories, cited_bytes::text
           FROM proxiima_core.owner_holdings($1::uuid[])
          ORDER BY owner_id",
    )
    .bind(&owners)
    .fetch_all(&mut *tx)
    .await
    .map_err(map_err)?;
    rows.into_iter()
        .map(|(owner, memories, cited_bytes)| {
            Ok((
                OwnerId::new(owner),
                OwnerHoldings {
                    memories: int_to_u64(memories, "memories")?,
                    cited_bytes: bytes_to_u64(&cited_bytes)?,
                },
            ))
        })
        .collect()
}
