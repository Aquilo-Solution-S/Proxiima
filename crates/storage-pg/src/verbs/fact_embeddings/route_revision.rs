//! Each Owner's durable minimum embedding route revision and purge epoch,
//! and the transaction-scoped lock that orders them against writes.
//!
//! The lock (`proxiima-embedding-route-rev:<owner>`) is an advisory lock
//! taken before any other lock of the Owner a transaction takes, after only a
//! maintenance lease. A transaction that reads vectors or writes embedding
//! state through a route takes it shared and checks the minimum under it
//! ([`admit_read_routes_tx`], [`admit_write_routes_tx`]). Every other
//! transaction that deletes an Owner's embedding jobs, heads or vectors takes
//! it shared before its owner fence too ([`hold_route_revision_tx`]): a
//! forget, and an Owner or source erase. A schema evolution takes it after
//! its table locks and schema keys, without waiting
//! ([`try_hold_route_revision_tx`]): a purge waits on an owner fence a
//! transfer holds while the transfer waits on those table locks.
//! Raising the minimum for a fence or a purge takes it exclusively
//! ([`advance_embedding_route_revision`], and every batch of a purge), then
//! the owner fence shared, before it touches the Owner's row. The raise
//! therefore waits in `PostgreSQL` for every write transaction that took the
//! lock before it, on any replica and whatever became of the process that
//! opened it, and every write that takes the lock after it sees the raised
//! minimum. Several Owners are locked in ascending id order.
//!
//! A write admitted at a revision above the minimum raises the minimum to it
//! in its own transaction, so no purge routed below that revision can still
//! delete what the write commits. The admission only locks and reads: it
//! answers a [`RouteAdmission`], and the raise and the spaces routed again
//! (below) are written by [`RouteAdmission::persist`] once the write itself
//! succeeded, so a write refused after its admission, in a unit of work
//! that commits other writes, leaves the row as it was. Every admitted
//! write takes the Owner's
//! floor-write lock (`proxiima-embedding-route-floor:<owner>`), an advisory
//! lock that orders it against every such raise whether or not the Owner's
//! row exists yet: the route revision lock, then the floor-write lock, then
//! the owner fence, then rows. A write that raises the minimum or routes a
//! retired space again (below) takes it exclusively; every other write
//! takes it shared and reads the minimum again under it, so a raise either
//! waits until the write commits or commits before the write reads, and the
//! write then refuses below it. A write admitted at revision 7 therefore
//! never commits what its route kept or dropped after a write at revision 8
//! committed. A vector read takes the floor-write lock shared as well, after
//! its route revision lock and before it reads the minimum
//! ([`admit_read_routes_tx`]), so a read admitted at revision 7 never
//! selects candidates after a write at revision 8 committed. A transaction
//! that holds no Owner's lock waits for the lock; one that already holds any
//! Owner's lock, that Owner's included, takes it without waiting and refuses
//! as [`StorageError::Retryable`] ([`settle_route_without_waiting_tx`]),
//! which also covers a session that holds it shared and would raise: it
//! never waits to upgrade. A purge and a fence raise the minimum under the
//! route revision lock held exclusively, which no writer holds beside them,
//! so they take no floor-write lock. A purge that deletes vectors or heads
//! counts up the Owner's purge epoch, which a vector search cursor carries.
//!
//! The row also holds the Owner's retired spaces: each purge batch sets
//! them to the spaces outside its route that the Owner still has a job or a
//! head in, a `processing` claim the purge keeps included, so the last batch
//! leaves none; a fence drops the spaces its route names. Both write them
//! under the exclusive route revision lock, and a schema evolution, which
//! holds the lock shared, queues no successor in a retired space. A write
//! admitted at the minimum that routes a retired space again drops it under
//! the floor-write lock, taken as for a raise, after reading the minimum
//! again under it; a write at the minimum that routes no retired space
//! writes nothing.

use std::collections::HashMap;

use proxiima_core::{EmbeddingSpace, OwnerId, StorageError, WriteSpaces, revision_meets_floor};
use sqlx::PgConnection;

use crate::error::map_err;
use crate::sidecars::int_to_u64;

const LOCK_SHARED_SQL: &str = "\
SELECT pg_advisory_xact_lock_shared(
           hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0)
       )";

const TRY_LOCK_SHARED_SQL: &str = "\
SELECT pg_try_advisory_xact_lock_shared(
           hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0)
       )";

const LOCK_EXCLUSIVE_SQL: &str = "\
SELECT pg_advisory_xact_lock(
           hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0)
       )";

const TRY_LOCK_EXCLUSIVE_SQL: &str = "\
SELECT pg_try_advisory_xact_lock(
           hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0)
       )";

const FLOOR_WRITE_LOCK_SQL: &str = "\
SELECT pg_advisory_xact_lock(
           hashtextextended('proxiima-embedding-route-floor:' || $1::text, 0)
       )";

const TRY_FLOOR_WRITE_LOCK_SQL: &str = "\
SELECT pg_try_advisory_xact_lock(
           hashtextextended('proxiima-embedding-route-floor:' || $1::text, 0)
       )";

const FLOOR_WRITE_LOCK_SHARED_SQL: &str = "\
SELECT pg_advisory_xact_lock_shared(
           hashtextextended('proxiima-embedding-route-floor:' || $1::text, 0)
       )";

const TRY_FLOOR_WRITE_LOCK_SHARED_SQL: &str = "\
SELECT pg_try_advisory_xact_lock_shared(
           hashtextextended('proxiima-embedding-route-floor:' || $1::text, 0)
       )";

/// Why a route admission failed: the database's own error, kept raw so a
/// caller that settles its transaction by SQLSTATE and severity (a
/// reconcile, whose lock wait may end in a `FATAL` transaction timeout)
/// still sees both, or a refusal such as a stale revision.
#[derive(Debug)]
pub(crate) enum AdmissionError {
    Sqlx(sqlx::Error),
    Refused(StorageError),
}

impl From<AdmissionError> for StorageError {
    fn from(err: AdmissionError) -> Self {
        match err {
            AdmissionError::Sqlx(err) => map_err(err),
            AdmissionError::Refused(err) => err,
        }
    }
}

/// Take `owners`' route revision locks in ascending id order.
async fn lock(
    conn: &mut PgConnection,
    owners: &[OwnerId],
    exclusive: bool,
) -> Result<(), AdmissionError> {
    let mut ids: Vec<uuid::Uuid> = owners.iter().map(|owner| owner.into_inner()).collect();
    ids.sort_unstable();
    ids.dedup();
    let sql = if exclusive {
        LOCK_EXCLUSIVE_SQL
    } else {
        LOCK_SHARED_SQL
    };
    for id in ids {
        sqlx::query(sql)
            .bind(id)
            .execute(&mut *conn)
            .await
            .map_err(AdmissionError::Sqlx)?;
    }
    Ok(())
}

/// Hold `owner`'s route revision lock shared until the transaction ends,
/// without checking a revision: a write session takes it before its first
/// write of the Owner, so a later embedding write of the session never takes
/// it after a lock a purge waits for.
///
/// # Errors
///
/// Storage errors from the lock.
pub(crate) async fn hold_route_revision_tx(
    conn: &mut PgConnection,
    owner: &OwnerId,
) -> Result<(), StorageError> {
    Ok(lock(conn, std::slice::from_ref(owner), false).await?)
}

/// [`hold_route_revision_tx`] without waiting: whether the lock was taken.
/// A transaction that already holds another Owner's locks, or a table lock
/// an owner-fenced writer waits on, takes a further Owner's this way, since
/// waiting there on a purge that waits for a lock it holds would close a
/// cycle.
///
/// # Errors
///
/// Storage errors from the lock.
pub(crate) async fn try_hold_route_revision_tx(
    conn: &mut PgConnection,
    owner: &OwnerId,
) -> Result<bool, StorageError> {
    sqlx::query_scalar::<_, bool>(TRY_LOCK_SHARED_SQL)
        .bind(owner.into_inner())
        .fetch_one(&mut *conn)
        .await
        .map_err(map_err)
}

/// `owner`'s minimum route revision, read on the transaction's own
/// connection, so a caller that already holds the pool's connection does
/// not wait for a second one.
///
/// # Errors
///
/// Storage errors from the read.
pub(crate) async fn route_min_revision_tx(
    conn: &mut PgConnection,
    owner: &OwnerId,
) -> Result<Option<u64>, StorageError> {
    Ok(floor_of(
        &stored_rows(conn, std::slice::from_ref(owner)).await?,
        owner,
    ))
}

/// The route write `spaces` make for `owner`: none for a declined write,
/// which consulted no route and takes no route lock, and none for an
/// unrouted one, which takes that lock shared but settles no minimum
/// ([`admit_route_revision_tx`]). A routed write that
/// names no space and carries no revision is one all the same, since it may
/// drop the Owner's vectors. The write's admission
/// ([`admit_route_revision_tx`]) and a write session's floor-write lock taken
/// before it ([`settle_route_without_waiting_tx`]) both ask here, so the two
/// never disagree on whether a write takes the Owner's floor-write lock.
///
/// # Errors
///
/// `Internal` when `spaces` were routed for an Owner other than `owner`.
pub(crate) fn route_write<'a>(
    owner: &OwnerId,
    spaces: &'a WriteSpaces,
) -> Result<Option<RouteWrite<'a>>, StorageError> {
    let Some(routed) = spaces.owner() else {
        return Ok(None);
    };
    if routed != owner {
        return Err(StorageError::Internal(format!(
            "embedding spaces routed for owner {routed} cannot be written for owner {owner}"
        )));
    }
    if spaces.is_unrouted() {
        return Ok(None);
    }
    Ok(Some((*owner, spaces.revision(), spaces.spaces())))
}

/// Admit a write that queues `spaces` for `owner` ([`route_write`]): take
/// `owner`'s route revision lock shared, then refuse when its minimum
/// revision does not admit the spaces' revision. An unrouted write takes the
/// lock and checks nothing; only a declined write takes no lock. A write
/// whose route names no space, unrouted or not, owes its Owner a catch-up
/// that `persist` records in the write's own transaction
/// (`Proxiima.Embeddings.catchUpOwed`), unless the engine has no router
/// ([`WriteSpaces::owes_catch_up`]).
///
/// # Errors
///
/// As [`route_write`]; [`StorageError::RouteRevisionStale`] when the minimum
/// does not admit the revision; `ConstraintViolation`, before the write
/// runs, when the stored minimum cannot hold it; storage errors from the
/// lock and the read.
pub(crate) async fn admit_route_revision_tx(
    conn: &mut PgConnection,
    owner: &OwnerId,
    spaces: &WriteSpaces,
) -> Result<RouteAdmission, StorageError> {
    let mut admission = match route_write(owner, spaces)? {
        Some(write) => admit_write_routes_tx(conn, &[write]).await?,
        None if spaces.is_unrouted() => {
            hold_route_revision_tx(conn, owner).await?;
            RouteAdmission::default()
        }
        None => return Ok(RouteAdmission::default()),
    };
    if spaces.owes_catch_up() {
        admission.catch_ups.push(*owner);
    }
    Ok(admission)
}

/// An Owner's embedding state written through a route read at a revision,
/// in the spaces that route names.
pub(crate) type RouteWrite<'a> = (OwnerId, Option<u64>, &'a [EmbeddingSpace]);

/// [`admit_route_revision_tx`] for embedding state written for each
/// `(owner, revision, spaces)`: an Owner written through a route read at
/// that revision, in those spaces.
///
/// A write admitted above an Owner's minimum raises the minimum to its
/// revision in the same transaction ([`settle_owner`]), so a purge
/// routed below the revision that waits for the lock refuses once the write
/// commits instead of deleting what it wrote. An admitted write that routes
/// a retired space drops it from the Owner's retired spaces in the same
/// transaction. Both are written by the answered [`RouteAdmission`]'s
/// `persist`, under the floor-write lock this takes exclusively for them. A
/// write at the minimum in no retired space writes nothing to the row, and
/// holds the floor-write lock shared until the transaction ends, so no write
/// above its revision commits a raise before it.
///
/// # Errors
///
/// As [`admit_route_revision_tx`].
pub(crate) async fn admit_write_routes_tx(
    conn: &mut PgConnection,
    writes: &[RouteWrite<'_>],
) -> Result<RouteAdmission, StorageError> {
    Ok(admit_write_routes_raw_tx(conn, writes).await?)
}

/// [`admit_write_routes_tx`] answering the database's errors raw.
///
/// # Errors
///
/// As [`admit_write_routes_tx`].
pub(crate) async fn admit_write_routes_raw_tx(
    conn: &mut PgConnection,
    writes: &[RouteWrite<'_>],
) -> Result<RouteAdmission, AdmissionError> {
    if writes.is_empty() {
        return Ok(RouteAdmission::default());
    }
    let owners: Vec<OwnerId> = writes.iter().map(|(owner, ..)| *owner).collect();
    lock(conn, &owners, false).await?;
    let mut rows = stored_rows(conn, &owners).await?;
    let admitted: Vec<(OwnerId, Option<u64>)> = writes
        .iter()
        .map(|(owner, revision, _)| (*owner, *revision))
        .collect();
    refuse_below_floors(conn, &rows, &admitted).await?;
    let admission = settle_admitted_routes(conn, writes, &mut rows).await?;
    refuse_below_floors(conn, &rows, &admitted).await?;
    Ok(admission)
}

/// Check that each `(owner, revision)` a vector read covers is admitted by
/// the Owner's minimum, under the Owner's route revision lock and then its
/// floor-write lock, both held shared until the transaction ends, and
/// answer each Owner's purge epoch read under the same locks. A read raises
/// nothing, and no write raises the minimum while it runs: a raise either
/// commits before the read reads the minimum, which then refuses, or waits
/// until the read ends.
///
/// # Errors
///
/// [`StorageError::RouteRevisionStale`] when a minimum does not admit the
/// revision; storage errors from the locks and the read.
pub(crate) async fn admit_read_routes_tx(
    conn: &mut PgConnection,
    reads: &[(OwnerId, Option<u64>)],
) -> Result<Vec<(OwnerId, u64)>, StorageError> {
    if reads.is_empty() {
        return Ok(Vec::new());
    }
    let mut owners: Vec<OwnerId> = reads.iter().map(|(owner, _)| *owner).collect();
    owners.sort_unstable();
    owners.dedup();
    // One message of statements, run in this order, however many Owners the
    // read covers. A search dropped while one of them waits takes the rest
    // before its transaction rolls back.
    let mut locks = proxiima_core::SqlText::new("");
    for prefix in [
        "SELECT pg_advisory_xact_lock_shared(\
         hashtextextended('proxiima-embedding-route-rev:' || '",
        "SELECT pg_advisory_xact_lock_shared(\
         hashtextextended('proxiima-embedding-route-floor:' || '",
    ] {
        for owner in &owners {
            locks
                .push(prefix)
                .push_uuid(owner.into_inner())
                .push("', 0));\n");
        }
    }
    sqlx::raw_sql(locks)
        .execute(&mut *conn)
        .await
        .map_err(AdmissionError::Sqlx)?;
    let rows = stored_rows(conn, &owners).await?;
    refuse_below_floors(conn, &rows, reads).await?;
    Ok(owners
        .into_iter()
        .map(|owner| {
            let epoch = rows.get(&owner).map_or(0, |row| row.purge_epoch);
            (owner, epoch)
        })
        .collect())
}

/// How a write takes an Owner's floor-write lock: a transaction that holds
/// no Owner's lock waits for it; one that holds any takes it without
/// waiting, since another transaction raising the minimum may hold it while
/// it waits on a lock this one holds.
#[derive(Clone, Copy)]
enum FloorLock {
    Wait,
    Try,
}

/// How a settle holds an Owner's floor-write lock: exclusively to raise the
/// minimum or route a retired space again, shared to keep the minimum where
/// it read it until the transaction ends.
#[derive(Clone, Copy)]
enum FloorHold {
    Shared,
    Exclusive,
}

/// Take `owner`'s floor-write lock as `hold`, waiting or not as `lock`.
async fn lock_floor(
    conn: &mut PgConnection,
    owner: &OwnerId,
    lock: FloorLock,
    hold: FloorHold,
) -> Result<(), AdmissionError> {
    let sql = match (lock, hold) {
        (FloorLock::Wait, FloorHold::Exclusive) => FLOOR_WRITE_LOCK_SQL,
        (FloorLock::Wait, FloorHold::Shared) => FLOOR_WRITE_LOCK_SHARED_SQL,
        (FloorLock::Try, FloorHold::Exclusive) => TRY_FLOOR_WRITE_LOCK_SQL,
        (FloorLock::Try, FloorHold::Shared) => TRY_FLOOR_WRITE_LOCK_SHARED_SQL,
    };
    match lock {
        FloorLock::Wait => {
            sqlx::query(sql)
                .bind(owner.into_inner())
                .execute(&mut *conn)
                .await
                .map_err(AdmissionError::Sqlx)?;
        }
        FloorLock::Try => {
            let taken = sqlx::query_scalar::<_, bool>(sql)
                .bind(owner.into_inner())
                .fetch_one(&mut *conn)
                .await
                .map_err(AdmissionError::Sqlx)?;
            if !taken {
                return Err(AdmissionError::Refused(StorageError::Retryable(format!(
                    "concurrent embedding route floor raise on owner {owner}; retry the unit of \
                     work"
                ))));
            }
        }
    }
    Ok(())
}

/// Settle, in ascending Owner order, each Owner `writes` are admitted for,
/// waiting on its floor-write lock ([`settle_owner`]). A transaction that
/// holds no other Owner's lock comes here; a write session that does took
/// the Owner's floor-write lock before, in the same mode, without waiting
/// ([`settle_route_without_waiting_tx`]), so the wait here is none.
async fn settle_admitted_routes(
    conn: &mut PgConnection,
    writes: &[RouteWrite<'_>],
    rows: &mut HashMap<OwnerId, RouteRow>,
) -> Result<RouteAdmission, AdmissionError> {
    let mut owners: Vec<OwnerId> = writes.iter().map(|(owner, ..)| *owner).collect();
    owners.sort_unstable();
    owners.dedup();
    let mut admission = RouteAdmission::default();
    for owner in owners {
        admission
            .owners
            .extend(settle_owner(conn, &owner, writes, rows, FloorLock::Wait).await?);
    }
    Ok(admission)
}

/// What an admitted write still owes its Owners' route rows: the raise of
/// each minimum and the retired spaces it routes again, kept back until the
/// write itself succeeded. The floor-write locks the admission took in the
/// mode these need are held until the transaction ends, so no other
/// transaction moves the rows in between, and `persist` takes no lock.
#[must_use = "a route admission writes its floor raise and the spaces it routes again only \
              through `persist`, once the write succeeded"]
#[derive(Debug, Default)]
pub(crate) struct RouteAdmission {
    owners: Vec<OwnerFloor>,
    /// Owners a write through a route naming no space queued no job for.
    catch_ups: Vec<OwnerId>,
}

/// One Owner's part of a [`RouteAdmission`].
#[derive(Debug)]
struct OwnerFloor {
    owner: OwnerId,
    raise: Option<StoredRevision>,
    routed: Vec<EmbeddingSpace>,
}

/// A route revision the stored `bigint` holds. [`Self::parse`] is the only
/// way to one, and an admission parses its writes' revision before the
/// write itself runs, so a raise it owes converts nothing once the write
/// succeeded.
#[derive(Debug, Clone, Copy)]
struct StoredRevision(i64);

impl StoredRevision {
    /// `revision` as the stored minimum holds it.
    ///
    /// # Errors
    ///
    /// `ConstraintViolation` when `revision` exceeds the stored `bigint`
    /// range.
    fn parse(revision: u64) -> Result<Self, StorageError> {
        i64::try_from(revision).map(Self).map_err(|_| {
            StorageError::ConstraintViolation(format!(
                "embedding route revision {revision} exceeds the stored bigint range"
            ))
        })
    }

    /// The revision, which [`Self::parse`] kept non-negative.
    const fn get(self) -> u64 {
        self.0.unsigned_abs()
    }
}

impl RouteAdmission {
    /// Write what the admitted write owes the route rows, after the write
    /// succeeded and before its transaction commits.
    ///
    /// # Errors
    ///
    /// Storage errors from the writes.
    pub(crate) async fn persist(self, conn: &mut PgConnection) -> Result<(), StorageError> {
        Ok(self.persist_raw(conn).await?)
    }

    /// [`Self::persist`] answering the database's errors raw.
    pub(crate) async fn persist_raw(self, conn: &mut PgConnection) -> Result<(), AdmissionError> {
        for floor in self.owners {
            if let Some(revision) = floor.raise {
                raise_floor_raw(conn, &floor.owner, revision).await?;
            }
            if !floor.routed.is_empty() {
                route_spaces_raw(conn, &floor.owner, &floor.routed).await?;
            }
        }
        for owner in self.catch_ups {
            record_catch_up_raw(conn, &owner).await?;
        }
        Ok(())
    }
}

/// Record one catch-up `owner` owes, in the write's own transaction: a row
/// of its own, so no two writes wait on each other for it. The drain
/// reconciles the Owner and clears the rows it read
/// ([`settle_embedding_catch_up`]), so a memory whose write commits after a
/// host's catch-up sweep finished is still queued.
async fn record_catch_up_raw(
    conn: &mut PgConnection,
    owner: &OwnerId,
) -> Result<(), AdmissionError> {
    sqlx::query("INSERT INTO proxiima_core.embedding_catch_ups (owner_id) VALUES ($1)")
        .bind(owner.into_inner())
        .execute(&mut *conn)
        .await
        .map_err(AdmissionError::Sqlx)?;
    Ok(())
}

/// The committed catch-ups of the Owners after the cursor's, through its
/// `until`, in id order, up to `limit` of them; without a cursor, from the
/// first Owner through the newest stored now
/// (`Proxiima.Embeddings.catchUpOwed`). Catch-up ids are time-ordered
/// `UUIDv7`s, so a write recorded after the traversal began mostly lands past
/// its `until`; one that lands below it, such as a write in flight when the
/// traversal began, is read if its Owner is still ahead of the cursor. The
/// traversal ends either way: it moves through Owners in increasing id order.
///
/// # Errors
///
/// `ConstraintViolation` for a limit below one; storage errors from the read.
pub(crate) async fn embedding_catch_ups(
    pool: &sqlx::PgPool,
    platform: &crate::PgPlatformScope,
    cursor: Option<proxiima_core::CatchUpCursor>,
    limit: i64,
) -> Result<proxiima_core::EmbeddingCatchUps, StorageError> {
    if limit < 1 {
        return Err(StorageError::ConstraintViolation(
            "embedding catch-up limit must be positive".into(),
        ));
    }
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    let result = sqlx::query_as::<_, (Option<uuid::Uuid>, uuid::Uuid, uuid::Uuid)>(
        "WITH bound AS (
             SELECT COALESCE($2::uuid,
                             (SELECT catch_up_id FROM proxiima_core.embedding_catch_ups
                               ORDER BY catch_up_id DESC LIMIT 1))
                        AS until
         )
         SELECT b.until, c.owner_id, c.catch_up_id
           FROM bound b
           JOIN proxiima_core.embedding_catch_ups c ON c.catch_up_id <= b.until
          WHERE $1::uuid IS NULL OR c.owner_id > $1
          ORDER BY c.owner_id, c.catch_up_id
          LIMIT $3",
    )
    .bind(cursor.map(|cursor| cursor.after.into_inner()))
    .bind(cursor.map(|cursor| cursor.until))
    .bind(limit)
    .fetch_all(tx.as_mut())
    .await
    .map_err(map_err);
    let rows = crate::owner_scope::finish_transaction(tx, result).await?;
    let until = rows
        .first()
        .and_then(|(until, ..)| *until)
        .or(cursor.map(|cursor| cursor.until));
    let mut catch_ups: Vec<proxiima_core::EmbeddingCatchUp> = Vec::new();
    for (_, owner, write) in rows {
        let owner = OwnerId::new(owner);
        match catch_ups.last_mut() {
            Some(last) if last.owner == owner => last.writes.push(write),
            _ => catch_ups.push(proxiima_core::EmbeddingCatchUp {
                owner,
                writes: vec![write],
            }),
        }
    }
    Ok(proxiima_core::EmbeddingCatchUps {
        owed: catch_ups,
        until,
    })
}

/// Clear the catch-ups `catch_up` read, and no other: a write recorded
/// since stays owed.
///
/// # Errors
///
/// Storage errors from the delete.
pub(crate) async fn settle_embedding_catch_up(
    pool: &sqlx::PgPool,
    platform: &crate::PgPlatformScope,
    catch_up: &proxiima_core::EmbeddingCatchUp,
) -> Result<(), StorageError> {
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    let result = sqlx::query(
        "DELETE FROM proxiima_core.embedding_catch_ups
          WHERE owner_id = $1 AND catch_up_id = ANY($2)",
    )
    .bind(catch_up.owner.into_inner())
    .bind(&catch_up.writes)
    .execute(tx.as_mut())
    .await
    .map(|_| ())
    .map_err(map_err);
    crate::owner_scope::finish_transaction(tx, result).await
}

/// Publish a newer route revision for each of `routes`' Owners in the
/// transaction on `conn`, which also writes them, or in one of its own on a
/// connection outside a transaction: take each Owner's route
/// revision lock exclusively, in ascending id order, and raise its durable
/// minimum to the revision (`Proxiima.Embeddings.nothing_written_after_a_publication`). A
/// host whose route state lives in this database calls it after its own
/// locks and before it commits. A purge or reconcile at an older revision
/// reads the minimum under the same lock in its one transaction, so the
/// publication either commits first, and that call writes nothing, or waits
/// until the call's transaction ended. A minimum already at or above a
/// revision stays.
///
/// # Errors
///
/// `ConstraintViolation`, before any lock, when a revision exceeds the
/// stored range; storage errors from the locks and the raise.
pub async fn publish_embedding_route_revisions(
    conn: &mut PgConnection,
    routes: &[(OwnerId, u64)],
) -> Result<(), StorageError> {
    let stored = routes
        .iter()
        .map(|(owner, revision)| Ok((*owner, StoredRevision::parse(*revision)?)))
        .collect::<Result<Vec<_>, StorageError>>()?;
    let mut highest = std::collections::BTreeMap::<uuid::Uuid, i64>::new();
    for (owner, revision) in stored {
        let entry = highest.entry(owner.into_inner()).or_insert(revision.0);
        *entry = (*entry).max(revision.0);
    }
    if highest.is_empty() {
        return Ok(());
    }
    // One message of statements, so a publication dropped once it was sent
    // still runs whole: it takes the Owners' locks in order, raises their
    // minimums in the platform scope, the minimum being platform routing
    // state, and gives the host's transaction its own scope back. Outside a
    // transaction, the message is one transaction of its own.
    let mut sql = proxiima_core::SqlText::new("");
    for owner in highest.keys() {
        sql.push(
            "SELECT pg_advisory_xact_lock(\
             hashtextextended('proxiima-embedding-route-rev:' || '",
        )
        .push_uuid(*owner)
        .push("', 0));\n");
    }
    sql.push(
        "SELECT set_config('proxiima.publication_scope', \
         COALESCE(current_setting('app.proxiima_scope', true), ''), true), \
         set_config('app.proxiima_scope', 'platform', true);\n\
         INSERT INTO proxiima_core.embedding_route_revisions (owner_id, min_revision) VALUES ",
    );
    for (n, (owner, revision)) in highest.iter().enumerate() {
        sql.push(if n == 0 { "('" } else { ", ('" })
            .push_uuid(*owner)
            .push("'::uuid, ")
            .push_i64(*revision)
            .push(")");
    }
    sql.push(
        " ON CONFLICT (owner_id) DO UPDATE SET min_revision = EXCLUDED.min_revision \
         WHERE embedding_route_revisions.min_revision IS NULL \
            OR embedding_route_revisions.min_revision < EXCLUDED.min_revision;\n\
         SELECT set_config('app.proxiima_scope', \
         current_setting('proxiima.publication_scope'), true);",
    );
    sqlx::raw_sql(sql).execute(conn).await.map_err(map_err)?;
    Ok(())
}

/// Hold `owner`'s route revision lock exclusively until the transaction
/// ends: an Owner's reconcile in one transaction takes it before any row, so
/// no other reconcile, writer or purge of the Owner locks a row while it
/// runs, whatever order its spaces lock memories in.
///
/// # Errors
///
/// Storage errors from the lock.
pub(crate) async fn hold_route_revision_exclusively_tx(
    conn: &mut PgConnection,
    owner: &OwnerId,
    open_writes: proxiima_core::OpenWrites,
) -> Result<(), StorageError> {
    match open_writes {
        proxiima_core::OpenWrites::Wait => Ok(lock(conn, std::slice::from_ref(owner), true).await?),
        proxiima_core::OpenWrites::Skip => {
            let taken = sqlx::query_scalar::<_, bool>(TRY_LOCK_EXCLUSIVE_SQL)
                .bind(owner.into_inner())
                .fetch_one(&mut *conn)
                .await
                .map_err(map_err)?;
            if taken {
                Ok(())
            } else {
                Err(StorageError::Retryable(format!(
                    "writes of owner {owner} hold its route revision lock"
                )))
            }
        }
    }
}

/// Settle `owner` for its `writes` under its floor-write lock taken once,
/// and record in `rows` the row as the write leaves it. A settle that raises
/// the minimum to the highest revision written for it, or drops from its
/// retired spaces the spaces of the writes its minimum admits, holds the
/// lock exclusively and answers what it owes the row; every other settle
/// holds it shared and owes nothing. A write at a revision the stored
/// minimum cannot hold is refused before the lock. Under the lock no other
/// write moves the minimum before the transaction ends, so a minimum a
/// concurrent write raised first is read there: it stays higher, the caller
/// refuses the write below it, and no space of such a write is routed again.
///
/// The minimum only rises and, under the route revision lock held shared,
/// the retired spaces only shrink, so a settle that read nothing to write
/// before the lock finds nothing to write under it either.
async fn settle_owner(
    conn: &mut PgConnection,
    owner: &OwnerId,
    writes: &[RouteWrite<'_>],
    rows: &mut HashMap<OwnerId, RouteRow>,
    lock: FloorLock,
) -> Result<Option<OwnerFloor>, AdmissionError> {
    let highest = highest_revision(owner, writes)
        .map(StoredRevision::parse)
        .transpose()
        .map_err(AdmissionError::Refused)?;
    let hold = if raise_above(rows, owner, highest).is_none()
        && routed_again(rows, owner, writes).is_empty()
    {
        FloorHold::Shared
    } else {
        FloorHold::Exclusive
    };
    lock_floor(conn, owner, lock, hold).await?;
    match stored_rows(conn, std::slice::from_ref(owner))
        .await?
        .remove(owner)
    {
        Some(row) => rows.insert(*owner, row),
        None => rows.remove(owner),
    };
    match hold {
        FloorHold::Shared => Ok(None),
        FloorHold::Exclusive => {
            let raise = raise_above(rows, owner, highest);
            if let Some(revision) = raise {
                rows.entry(*owner).or_default().min_revision = Some(revision.get());
            }
            Ok(Some(OwnerFloor {
                owner: *owner,
                raise,
                routed: routed_again(rows, owner, writes),
            }))
        }
    }
}

/// The highest revision `writes` route `owner` at.
fn highest_revision(owner: &OwnerId, writes: &[RouteWrite<'_>]) -> Option<u64> {
    writes
        .iter()
        .filter(|(written, ..)| written == owner)
        .filter_map(|(_, revision, _)| *revision)
        .max()
}

/// `highest` when it is above `owner`'s minimum in `rows`.
fn raise_above(
    rows: &HashMap<OwnerId, RouteRow>,
    owner: &OwnerId,
    highest: Option<StoredRevision>,
) -> Option<StoredRevision> {
    highest.filter(|revision| floor_of(rows, owner).is_none_or(|floor| floor < revision.get()))
}

/// The retired spaces of `owner` in `rows` that the writes its minimum
/// admits route again.
fn routed_again(
    rows: &HashMap<OwnerId, RouteRow>,
    owner: &OwnerId,
    writes: &[RouteWrite<'_>],
) -> Vec<EmbeddingSpace> {
    let Some(row) = rows.get(owner).filter(|row| !row.retired.is_empty()) else {
        return Vec::new();
    };
    let mut routed: Vec<EmbeddingSpace> = Vec::new();
    for (written, revision, spaces) in writes {
        if written != owner || !revision_meets_floor(*revision, row.min_revision) {
            continue;
        }
        for space in *spaces {
            if row.retires(space) && !routed.contains(space) {
                routed.push(space.clone());
            }
        }
    }
    routed
}

/// Take the floor-write lock of a write session's route `write`
/// ([`route_write`]) without waiting, in the mode the write's own admission
/// then takes it again, when the session already holds an Owner's locks,
/// the write's Owner's included, and whether or not the Owner's row exists
/// yet. It writes nothing: the write's admission answers what the write owes
/// the row, and the write persists it once it succeeded. A floor-write lock
/// another transaction holds in a conflicting mode, or waits for, answers
/// [`StorageError::Retryable`], which the session meets by rolling back: a
/// session that holds the lock shared from an earlier write and now raises
/// never waits to upgrade it beside another holder.
///
/// # Errors
///
/// `Retryable` when the floor-write lock is not free to take; storage
/// errors from the reads and the lock.
pub(crate) async fn settle_route_without_waiting_tx(
    conn: &mut PgConnection,
    write: RouteWrite<'_>,
) -> Result<(), StorageError> {
    let owner = write.0;
    let mut rows = stored_rows(conn, std::slice::from_ref(&owner)).await?;
    settle_owner(conn, &owner, &[write], &mut rows, FloorLock::Try).await?;
    Ok(())
}

/// Of `owners`, those whose minimum route revision admits `revision`, each
/// with its route revision lock taken shared until the transaction ends: a
/// pass over every Owner writes embedding state in `spaces` only for these,
/// and settles each as [`admit_write_routes_tx`] does, answering what the
/// pass owes their rows. Answers the database's errors raw.
///
/// # Errors
///
/// `ConstraintViolation` when the stored minimum cannot hold `revision`;
/// storage errors from the locks and the reads.
pub(crate) async fn admitted_owners_tx(
    conn: &mut PgConnection,
    owners: &[OwnerId],
    revision: Option<u64>,
    spaces: &[EmbeddingSpace],
) -> Result<(Vec<OwnerId>, RouteAdmission), AdmissionError> {
    if owners.is_empty() {
        return Ok((Vec::new(), RouteAdmission::default()));
    }
    lock(conn, owners, false).await?;
    let mut rows = stored_rows(conn, owners).await?;
    let admitted: Vec<RouteWrite<'_>> = owners
        .iter()
        .filter(|owner| revision_meets_floor(revision, floor_of(&rows, owner)))
        .map(|owner| (*owner, revision, spaces))
        .collect();
    let admission = settle_admitted_routes(conn, &admitted, &mut rows).await?;
    let owners = admitted
        .into_iter()
        .filter(|(owner, ..)| revision_meets_floor(revision, floor_of(&rows, owner)))
        .map(|(owner, ..)| owner)
        .collect();
    Ok((owners, admission))
}

/// Open a purge batch of `owner`: take its route revision lock exclusively,
/// then its owner fence shared, then refuse when its minimum does not admit
/// `revision` and otherwise raise the minimum to `revision`, all before the
/// batch deletes anything.
///
/// The batch deletes only under the fence: a whole-owner erase takes the
/// fence exclusively before it deletes the Owner's vectors, heads and jobs,
/// so a purge runs wholly before or wholly after it. The erase keeps the
/// row, so the minimum and the purge epoch never drop across it.
///
/// # Errors
///
/// [`StorageError::RouteRevisionStale`] when the minimum does not admit
/// `revision`; `ConstraintViolation`, before any lock, when the stored
/// minimum cannot hold it; storage errors from the locks, the read and the
/// raise.
pub(crate) async fn admit_purge_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: &OwnerId,
    revision: Option<u64>,
) -> Result<(), StorageError> {
    let stored = revision.map(StoredRevision::parse).transpose()?;
    lock(tx.as_mut(), std::slice::from_ref(owner), true).await?;
    crate::access::fences::lock_owner_fence_shared_tx(tx, owner).await?;
    let rows = stored_rows(tx.as_mut(), std::slice::from_ref(owner)).await?;
    refuse_below_floor(owner, revision, floor_of(&rows, owner))?;
    if let Some(revision) = stored {
        raise_floor(tx.as_mut(), owner, revision).await?;
    }
    Ok(())
}

/// Count up `owner`'s purge epoch in a purge batch that deleted vectors or
/// heads, under the exclusive route revision lock [`admit_purge_tx`] took:
/// a vector search cursor minted before the purge no longer resumes, even
/// once the Owner moves back to the purged space and embeds it anew.
///
/// # Errors
///
/// Storage errors from the write.
pub(crate) async fn advance_purge_epoch_tx(
    conn: &mut PgConnection,
    owner: &OwnerId,
) -> Result<(), StorageError> {
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_route_revisions (owner_id, purge_epoch)
         VALUES ($1, 1)
         ON CONFLICT (owner_id) DO UPDATE
            SET purge_epoch = embedding_route_revisions.purge_epoch + 1",
    )
    .bind(owner.into_inner())
    .execute(&mut *conn)
    .await
    .map_err(map_err)?;
    Ok(())
}

/// Drop the spaces `$2, $3` from `$1`'s retired spaces. A row that retires
/// none of them is left unwritten.
const ROUTE_SPACES_SQL: &str = "
UPDATE proxiima_core.embedding_route_revisions r
   SET retired_model_ids = kept.model_ids,
       retired_dims = kept.dims
  FROM (SELECT COALESCE(array_agg(o.model_id ORDER BY o.n), '{}') AS model_ids,
               COALESCE(array_agg(o.dim ORDER BY o.n), '{}') AS dims
          FROM proxiima_core.embedding_route_revisions rr
         CROSS JOIN LATERAL unnest(rr.retired_model_ids, rr.retired_dims)
               WITH ORDINALITY AS o(model_id, dim, n)
         WHERE rr.owner_id = $1
           AND NOT EXISTS (
               SELECT 1 FROM unnest($2::text[], $3::smallint[]) AS k(model_id, dim)
                WHERE k.model_id = o.model_id AND k.dim = o.dim)) kept
 WHERE r.owner_id = $1
   AND cardinality(r.retired_model_ids) <> cardinality(kept.model_ids)";

/// Set `$1`'s retired spaces to the spaces outside `$2, $3` that `$1` still
/// has a job or a head in. An Owner with no row and no such space gets no
/// row; a row whose spaces do not change is left unwritten.
const RETIRE_SPACES_SQL: &str = "
WITH live AS (
    SELECT j.model_id, j.dim FROM proxiima_core.embedding_jobs j WHERE j.owner_id = $1
    UNION
    SELECT h.model_id, h.dim FROM proxiima_core.embedding_heads h WHERE h.owner_id = $1
), retired AS (
    SELECT COALESCE(array_agg(l.model_id ORDER BY l.model_id COLLATE \"C\", l.dim), '{}') AS model_ids,
           COALESCE(array_agg(l.dim ORDER BY l.model_id COLLATE \"C\", l.dim), '{}') AS dims
      FROM live l
     WHERE NOT EXISTS (
           SELECT 1 FROM unnest($2::text[], $3::smallint[]) AS k(model_id, dim)
            WHERE k.model_id = l.model_id AND k.dim = l.dim))
INSERT INTO proxiima_core.embedding_route_revisions AS r
       (owner_id, retired_model_ids, retired_dims)
SELECT $1, retired.model_ids, retired.dims
  FROM retired
 WHERE cardinality(retired.model_ids) > 0
    OR EXISTS (SELECT 1 FROM proxiima_core.embedding_route_revisions rr WHERE rr.owner_id = $1)
    ON CONFLICT (owner_id) DO UPDATE
   SET retired_model_ids = EXCLUDED.retired_model_ids,
       retired_dims = EXCLUDED.retired_dims
 WHERE r.retired_model_ids IS DISTINCT FROM EXCLUDED.retired_model_ids
    OR r.retired_dims IS DISTINCT FROM EXCLUDED.retired_dims";

/// Route `routed` again for `owner`: drop them from its retired spaces.
/// Called under the exclusive route revision lock a fence holds, or under
/// the floor-write lock of a write its minimum admits.
async fn route_spaces_raw(
    conn: &mut PgConnection,
    owner: &OwnerId,
    routed: &[EmbeddingSpace],
) -> Result<(), AdmissionError> {
    let (models, dims) = super::spaces::space_columns(routed);
    sqlx::query(ROUTE_SPACES_SQL)
        .bind(owner.into_inner())
        .bind(&models)
        .bind(&dims)
        .execute(&mut *conn)
        .await
        .map_err(AdmissionError::Sqlx)?;
    Ok(())
}

/// A purge batch's record of the spaces its route `keep` retires: every
/// space outside `keep` that `owner` still has a job or a head in, a claim
/// the batch keeps and a head a later batch deletes included, and none once
/// the last batch deleted them. Called under the exclusive route revision
/// lock [`admit_purge_tx`] took, after the batch deleted its jobs and heads:
/// no writer, reconcile, publisher, forget, erase or evolution of the Owner
/// is between its writes, so a space with neither a job nor a head left has
/// no row an evolution reads, and dropping it is exact.
///
/// # Errors
///
/// Storage errors from the write.
pub(crate) async fn retire_spaces_tx(
    conn: &mut PgConnection,
    owner: &OwnerId,
    keep: &[EmbeddingSpace],
) -> Result<(), StorageError> {
    let (models, dims) = super::spaces::space_columns(keep);
    sqlx::query(RETIRE_SPACES_SQL)
        .bind(owner.into_inner())
        .bind(&models)
        .bind(&dims)
        .execute(&mut *conn)
        .await
        .map_err(map_err)?;
    Ok(())
}

/// Refuse each admitted `(owner, revision)` below its Owner's minimum, as
/// [`refuse_below_floor`]. An Owner an erase removed answers `owner_removed`
/// instead, so its caller ends rather than reading the route again: the one
/// place a write or read admission answers a removed owner. Removal is
/// permanent, so the read needs no lock, and it raises nothing, so a unit of
/// work that goes on past a refused admission still can
/// (`Proxiima.ErasureExport.removedOwnerOrder`).
async fn refuse_below_floors(
    conn: &mut PgConnection,
    rows: &HashMap<OwnerId, RouteRow>,
    admitted: &[(OwnerId, Option<u64>)],
) -> Result<(), AdmissionError> {
    for (owner, revision) in admitted {
        let Err(stale) = refuse_below_floor(owner, *revision, floor_of(rows, owner)) else {
            continue;
        };
        let removed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM proxiima_core.removed_owners WHERE owner_id = $1)",
        )
        .bind(owner.into_inner())
        .fetch_one(&mut *conn)
        .await
        .map_err(AdmissionError::Sqlx)?;
        return Err(AdmissionError::Refused(if removed {
            StorageError::Refused {
                rule: proxiima_core::StorageRule::OwnerRemoved,
                detail: format!("owner {owner} is removed"),
            }
        } else {
            stale
        }));
    }
    Ok(())
}

/// [`StorageError::RouteRevisionStale`] unless `floor`, `owner`'s minimum,
/// admits `revision`.
pub(crate) fn refuse_below_floor(
    owner: &OwnerId,
    revision: Option<u64>,
    floor: Option<u64>,
) -> Result<(), StorageError> {
    if revision_meets_floor(revision, floor) {
        return Ok(());
    }
    Err(StorageError::RouteRevisionStale(format!(
        "embedding route revision {revision:?} is below owner {owner}'s minimum route revision \
         {floor:?}"
    )))
}

/// One Owner's row: its minimum route revision, if one was set, how many
/// purge batches deleted its vectors or heads, and its retired spaces as
/// stored: model id and lane width.
#[derive(Debug, Clone, Default)]
struct RouteRow {
    min_revision: Option<u64>,
    purge_epoch: u64,
    retired: Vec<(String, i16)>,
}

impl RouteRow {
    fn retires(&self, space: &EmbeddingSpace) -> bool {
        let width = crate::pgvector::Lane::of(space.dim()).width;
        self.retired
            .iter()
            .any(|(model_id, dim)| model_id == space.model_id() && *dim == width)
    }
}

fn floor_of(rows: &HashMap<OwnerId, RouteRow>, owner: &OwnerId) -> Option<u64> {
    rows.get(owner).and_then(|row| row.min_revision)
}

async fn stored_rows(
    conn: &mut PgConnection,
    owners: &[OwnerId],
) -> Result<HashMap<OwnerId, RouteRow>, AdmissionError> {
    type Row = (
        bool,
        Option<uuid::Uuid>,
        Option<i64>,
        Option<i64>,
        Option<Vec<String>>,
        Option<Vec<i16>>,
    );
    let ids: Vec<uuid::Uuid> = owners.iter().map(|owner| owner.into_inner()).collect();
    // The isolation is read in the same statement as the rows: under a
    // snapshot isolation the read after a wait on the route revision lock
    // could predate the raise that lock waited for.
    let rows = sqlx::query_as::<_, Row>(
        "SELECT current_setting('transaction_isolation') = 'read committed',
                r.owner_id, r.min_revision, r.purge_epoch,
                r.retired_model_ids, r.retired_dims
           FROM (SELECT 1) AS one
           LEFT JOIN proxiima_core.embedding_route_revisions r
             ON r.owner_id = ANY($1::uuid[])",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await
    .map_err(AdmissionError::Sqlx)?;
    let mut stored = HashMap::with_capacity(rows.len());
    for (read_committed, owner, min_revision, purge_epoch, retired_models, retired_dims) in rows {
        if !read_committed {
            return Err(AdmissionError::Refused(StorageError::Internal(
                "embedding route revision floors are read only under READ COMMITTED".into(),
            )));
        }
        if let Some(owner) = owner {
            let min_revision = min_revision
                .map(|value| int_to_u64(value, "min_revision"))
                .transpose()
                .map_err(AdmissionError::Refused)?;
            let purge_epoch = int_to_u64(purge_epoch.unwrap_or(0), "purge_epoch")
                .map_err(AdmissionError::Refused)?;
            stored.insert(
                OwnerId::new(owner),
                RouteRow {
                    min_revision,
                    purge_epoch,
                    retired: retired_models
                        .unwrap_or_default()
                        .into_iter()
                        .zip(retired_dims.unwrap_or_default())
                        .collect(),
                },
            );
        }
    }
    Ok(stored)
}

async fn raise_floor(
    conn: &mut PgConnection,
    owner: &OwnerId,
    min_revision: StoredRevision,
) -> Result<u64, StorageError> {
    Ok(raise_floor_raw(conn, owner, min_revision).await?)
}

/// [`raise_floor`] answering the database's errors raw. A row already at or
/// above `min_revision` is left unwritten, so a writer that waited on the
/// floor-write lock behind a raise to its revision adds no row version;
/// the stored minimum is read back instead.
async fn raise_floor_raw(
    conn: &mut PgConnection,
    owner: &OwnerId,
    min_revision: StoredRevision,
) -> Result<u64, AdmissionError> {
    let raised = sqlx::query_scalar::<_, i64>(
        "INSERT INTO proxiima_core.embedding_route_revisions (owner_id, min_revision)
         VALUES ($1, $2)
         ON CONFLICT (owner_id) DO UPDATE
            SET min_revision = EXCLUDED.min_revision
          -- A row a purge without a revision wrote holds NULL and takes the
          -- raise.
          WHERE embedding_route_revisions.min_revision IS NULL
             OR embedding_route_revisions.min_revision < EXCLUDED.min_revision
         RETURNING min_revision",
    )
    .bind(owner.into_inner())
    .bind(min_revision.0)
    .fetch_optional(&mut *conn)
    .await
    .map_err(AdmissionError::Sqlx)?;
    match raised {
        Some(stored) => int_to_u64(stored, "min_revision").map_err(AdmissionError::Refused),
        None => floor_of(
            &stored_rows(conn, std::slice::from_ref(owner)).await?,
            owner,
        )
        .ok_or_else(|| {
            AdmissionError::Refused(StorageError::Internal(format!(
                "owner {owner}'s minimum route revision was neither raised nor kept"
            )))
        }),
    }
}

/// Raise `owner`'s route revision floor to `min_revision` under its
/// exclusive route revision lock, answering `min_revision`: the raise
/// commits only after every write transaction that holds the lock shared
/// has ended. The spaces `routed`, the spaces of the route read at
/// `min_revision`, are routed again: none of them stays retired.
///
/// Like a purge batch ([`admit_purge_tx`]), the raise takes the route
/// revision lock and then the owner fence shared before it reads or touches
/// the row, so it runs wholly before or wholly after a whole-owner erase,
/// which takes the fence exclusively and keeps the row.
///
/// # Errors
///
/// [`StorageError::RouteRevisionStale`], raising nothing, when the floor
/// read under the lock is already above `min_revision`: a fence routed
/// through a gateway lagging the floor, or one a concurrent fence or purge
/// overtook while it waited for the lock, answers no route older than the
/// floor. `ConstraintViolation`, before the transaction opens, when the
/// stored minimum cannot hold `min_revision`. Storage errors from the
/// locks, the read and the raise.
pub(crate) async fn advance_embedding_route_revision(
    pool: &sqlx::PgPool,
    platform: &crate::PgPlatformScope,
    owner: &OwnerId,
    min_revision: u64,
    routed: &[EmbeddingSpace],
) -> Result<u64, StorageError> {
    let stored = StoredRevision::parse(min_revision)?;
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    let result = async {
        lock(tx.as_mut(), std::slice::from_ref(owner), true).await?;
        crate::access::fences::lock_owner_fence_shared_tx(&mut tx, owner).await?;
        let rows = stored_rows(tx.as_mut(), std::slice::from_ref(owner)).await?;
        refuse_below_floor(owner, Some(min_revision), floor_of(&rows, owner))?;
        let raised = raise_floor(tx.as_mut(), owner, stored).await?;
        route_spaces_raw(tx.as_mut(), owner, routed).await?;
        Ok(raised)
    }
    .await;
    crate::owner_scope::finish_transaction(tx, result).await
}

/// The route revision floor of each of `owners` that has one, read on an
/// open platform connection so callers with bounded transaction settlement
/// can share one query and preserve raw database errors.
pub(super) async fn embedding_route_min_revisions_on_conn(
    conn: &mut PgConnection,
    owners: &[OwnerId],
) -> Result<HashMap<OwnerId, u64>, AdmissionError> {
    if owners.is_empty() {
        return Ok(HashMap::new());
    }
    stored_rows(conn, owners).await.map(|rows| {
        rows.into_iter()
            .filter_map(|(owner, row)| row.min_revision.map(|floor| (owner, floor)))
            .collect()
    })
}

/// The route revision floor of each of `owners` that has one.
pub(crate) async fn embedding_route_min_revisions(
    pool: &sqlx::PgPool,
    platform: &crate::PgPlatformScope,
    owners: &[OwnerId],
) -> Result<HashMap<OwnerId, u64>, StorageError> {
    if owners.is_empty() {
        return Ok(HashMap::new());
    }
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    let result = embedding_route_min_revisions_on_conn(tx.as_mut(), owners)
        .await
        .map_err(StorageError::from);
    crate::owner_scope::finish_transaction(tx, result).await
}
