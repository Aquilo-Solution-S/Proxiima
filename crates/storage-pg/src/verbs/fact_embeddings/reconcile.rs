use proxiima_core::{OwnerId, StorageError};
use sqlx::PgPool;

use crate::error::map_err;
use crate::sidecars::int_to_u64;

use super::ensure_nonnegative_limit;

pub use proxiima_core::{
    EmbeddingReconcileOptions, EmbeddingReconcileOutcome, EmbeddingReconcileScope,
};

const RECONCILE_PAGE: i64 = proxiima_core::ledger!(Proxiima.Embeddings.reconcilePageSize);

/// Owners one stale-claim reclaim transaction of a pass over every Owner
/// locks and resets: the route revision locks it takes stay within the lock
/// table however many Owners hold stale claims.
const RECLAIM_OWNER_PAGE: i64 = proxiima_core::ledger!(Proxiima.Embeddings.reconcileOwnerPageSize);

/// `Proxiima.Embeddings.candidateMetadata` and `Proxiima.Embeddings.reconcileJob`.
/// One page of the reconcile scan: the next `$9` live memories after `$8` in
/// key order, of the owners and age asked for. Of those, the heads that
/// lack coverage or a job in the space are the candidates, and the first `$2`
/// of them are enqueued, the heads with no embedding in the space first.
/// Their memory rows are locked apart from that choice, in ascending id
/// order: locked in the missing-first order, two reconciles of one Owner in
/// two spaces, each missing the head the other covers, would lock the same
/// two rows in opposite orders. Each page row probes its head and its
/// embedding head by key. Returns what was enqueued, how many memories the page
/// held and the last of them. Owner and age filters run before the page limit.
/// `$10`, when set, names the only Owners whose candidates are enqueued: the
/// Owners of a pass over every Owner that [`PAGE_OWNERS_SQL`] found and
/// whose minimum route revision admits the pass.
const RECONCILE_EMBEDDINGS_SQL: &str = "
WITH page AS MATERIALIZED (
     SELECT m.t, m.handle, m.owner_id
       FROM proxiima_core.live_memory m
      WHERE ($8::uuid IS NULL OR m.t > $8)
        AND ($7::uuid[] IS NULL OR m.owner_id = ANY($7::uuid[]))
        AND ($3::text <> 'since'
             OR proxiima_core.memory_created_at(m.t) >= $4)
      ORDER BY m.t ASC
      LIMIT $9
 ),
 scoped AS MATERIALIZED (
     SELECT p.t AS memory_id,
            p.owner_id,
            h2.embedding_version AS head_version
       FROM page p
      CROSS JOIN LATERAL (
            SELECT mh.schema_id
              FROM proxiima_core.memory_head mh
             WHERE mh.handle = p.handle AND mh.t = p.t
             LIMIT 1
       ) mh
       LEFT JOIN LATERAL (
            SELECT eh.embedding_version
              FROM proxiima_core.embedding_heads eh
             WHERE eh.entity_id = p.t
               AND eh.model_id = $1
               AND eh.dim = $6
             LIMIT 1
       ) h2 ON true
      WHERE mh.schema_id <> ALL($5::text[])
 ),
 eligible AS MATERIALIZED (
     SELECT s.*
       FROM scoped s
      WHERE (
            CASE WHEN $3::text = 'missing_only'
            THEN s.head_version IS NULL
            ELSE true
            END
        )
        AND ($10::uuid[] IS NULL OR s.owner_id = ANY($10::uuid[]))
        AND NOT EXISTS (
            SELECT 1
              FROM proxiima_core.embedding_jobs j
             WHERE j.owner_id = s.owner_id
               AND j.entity_id = s.memory_id
               AND j.model_id = $1
               AND j.dim = $6
               AND j.status IN ('pending', 'processing', 'failed_permanent')
        )
 ),
 chosen AS MATERIALIZED (
     SELECT e.*
       FROM eligible e
      ORDER BY (e.head_version IS NULL) DESC, e.memory_id ASC
      LIMIT $2
 ),
 limited AS MATERIALIZED (
     SELECT c.*
       FROM chosen c
       JOIN proxiima_core.memory m
         ON m.t = c.memory_id
        AND m.owner_id = c.owner_id
        AND m.forgotten_at IS NULL
      ORDER BY m.t ASC
      FOR UPDATE OF m
 ),
 inserted AS (
     INSERT INTO proxiima_core.embedding_jobs
         (entity_id, model_id, dim, owner_id)
     SELECT memory_id, $1, $6, owner_id
       FROM limited
     ON CONFLICT (owner_id, entity_id, model_id, dim)
         DO UPDATE SET status = 'pending',
                       claimed_at = NULL,
                       claim_token = NULL,
                       last_error = NULL,
                       retry_position = NULL
         WHERE embedding_jobs.status = 'failed'
     RETURNING 1
 )
 SELECT
     (SELECT count(*)::bigint FROM limited) AS scanned,
     (SELECT count(*)::bigint FROM inserted) AS enqueued,
     (SELECT count(*)::bigint FROM page) AS examined,
     (SELECT t FROM page ORDER BY t DESC LIMIT 1) AS last_examined";

/// The Owners of the page [`RECONCILE_EMBEDDINGS_SQL`] reads over every
/// Owner, with its `$3, $4, $8, $9` bound here as `$1, $2, $3, $4`, in id
/// order.
const PAGE_OWNERS_SQL: &str = "
SELECT DISTINCT p.owner_id
  FROM (
     SELECT m.owner_id
       FROM proxiima_core.live_memory m
      WHERE ($3::uuid IS NULL OR m.t > $3)
        AND ($1::text <> 'since'
             OR proxiima_core.memory_created_at(m.t) >= $2)
      ORDER BY m.t ASC
      LIMIT $4
  ) p
 ORDER BY p.owner_id";

/// The first `$3` Owners after `$2` holding a stale claim, in id order.
const STALE_CLAIM_OWNERS_SQL: &str = "
SELECT DISTINCT owner_id
  FROM proxiima_core.embedding_jobs
 WHERE status = 'processing'
   AND claimed_at < now() - make_interval(secs => ($1::bigint)::double precision)
   AND ($2::uuid IS NULL OR owner_id > $2)
 ORDER BY owner_id
 LIMIT $3";

/// `Proxiima.Embeddings.settleClaim` for the Owners `$2`, in every space: a
/// pass over every Owner reclaims the claims of the Owners whose minimum
/// route revision admits it.
const RECLAIM_ADMITTED_STALE_EMBEDDING_JOBS_SQL: &str = "UPDATE proxiima_core.embedding_jobs
            SET status = 'pending',
                claimed_at = NULL,
                claim_token = NULL
          WHERE status = 'processing'
            AND claimed_at < now() - make_interval(secs => ($1::bigint)::double precision)
            AND owner_id = ANY($2::uuid[])";

/// `Proxiima.Embeddings.settleClaim` for the Owners `$2` in the space
/// `($3, $4)` a reconcile fills: the abandoned claims that reconcile can
/// reach, and no other Owner's job.
const RECLAIM_OWNERS_STALE_EMBEDDING_JOBS_SQL: &str = "UPDATE proxiima_core.embedding_jobs
            SET status = 'pending',
                claimed_at = NULL,
                claim_token = NULL
          WHERE status = 'processing'
            AND claimed_at < now() - make_interval(secs => ($1::bigint)::double precision)
            AND owner_id = ANY($2::uuid[])
            AND model_id = $3
            AND dim = $4";

/// The reconcile page statement, for EXPLAIN-based plan guards.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn reconcile_embeddings_sql_for_tests() -> &'static str {
    RECONCILE_EMBEDDINGS_SQL
}

/// Global reconciliation for embeddable memories.
///
/// Scans metadata-eligible live Memory heads for the selected Owners and
/// embedding space. The drain resolves text. A row that already holds a
/// `failed` job (retryable cause, per `fail_embedding_job`) is requeued —
/// status back to `pending` at its admission position, `last_error`
/// cleared — so reconcile is the
/// operator/startup reset that lifts a Fact out of the retry dead-end.
/// `failed_permanent` jobs (`fail_embedding_job_permanently`) are NOT
/// requeued: the provider will always reject the same input again.
/// Live `pending`/`processing` jobs are left untouched, except that the pass
/// first reclaims claims older than the host's configured stale-claim timeout
/// — a `processing` row whose drainer died is the one backlog no enqueue can
/// reach, because the job's unique key is already taken. A pass over named
/// Owners reclaims only their claims in its space; a pass over every Owner
/// reclaims every stale claim of the Owners whose minimum route revision
/// admits the pass's revision, a bounded page of Owners per transaction, and
/// enqueues only for them, so an Owner a model move fenced gets no job in a
/// space it retired.
///
/// # Errors
///
/// Returns `ConstraintViolation` for negative limits, otherwise maps SQL
/// failures through the shared mapper.
#[cfg(test)]
pub async fn reconcile_embeddings(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    options: EmbeddingReconcileOptions<'_>,
    stale_claim_timeout_seconds: i64,
) -> Result<EmbeddingReconcileOutcome, StorageError> {
    reconcile_embeddings_with_platform(pool, platform, options, stale_claim_timeout_seconds).await
}

/// [`reconcile_embeddings`] reclaiming the stale claims of a pass over
/// every Owner `reclaim_owner_page` Owners per transaction.
#[cfg(test)]
pub(super) async fn reconcile_embeddings_with_reclaim_page_for_tests(
    platform: &crate::PgPlatformScope,
    options: EmbeddingReconcileOptions<'_>,
    stale_claim_timeout_seconds: i64,
    reclaim_owner_page: i64,
) -> Result<proxiima_core::ReconcileUntilOutcome, StorageError> {
    Box::pin(reconcile_embeddings_paged(
        platform,
        options,
        stale_claim_timeout_seconds,
        None,
        None,
        reclaim_owner_page,
    ))
    .await
}

pub(crate) async fn reconcile_embeddings_with_platform(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    options: EmbeddingReconcileOptions<'_>,
    stale_claim_timeout_seconds: i64,
) -> Result<EmbeddingReconcileOutcome, StorageError> {
    match Box::pin(reconcile_embeddings_inner(
        pool,
        platform,
        options,
        stale_claim_timeout_seconds,
        None,
        None,
    ))
    .await?
    {
        proxiima_core::ReconcileUntilOutcome::Settled(outcome)
        | proxiima_core::ReconcileUntilOutcome::Stopped(outcome) => Ok(outcome),
        proxiima_core::ReconcileUntilOutcome::Unsettled(_) => Err(StorageError::Unavailable(
            "reconcile transaction outcome remained unconfirmed".into(),
        )),
    }
}

pub(crate) async fn reconcile_embeddings_with_platform_until(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    options: EmbeddingReconcileOptions<'_>,
    stale_claim_timeout_seconds: i64,
    stop: &proxiima_core::storage_ports::ReconcileStop,
) -> Result<proxiima_core::ReconcileUntilOutcome, StorageError> {
    Box::pin(reconcile_embeddings_inner(
        pool,
        platform,
        options,
        stale_claim_timeout_seconds,
        None,
        Some(stop),
    ))
    .await
}

pub(crate) async fn reconcile_embeddings_with_lease(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    options: EmbeddingReconcileOptions<'_>,
    stale_claim_timeout_seconds: i64,
    lease: &crate::maintenance_lease::MaintenanceLease,
) -> Result<EmbeddingReconcileOutcome, StorageError> {
    match Box::pin(reconcile_embeddings_inner(
        pool,
        platform,
        options,
        stale_claim_timeout_seconds,
        Some(lease),
        None,
    ))
    .await?
    {
        proxiima_core::ReconcileUntilOutcome::Settled(outcome)
        | proxiima_core::ReconcileUntilOutcome::Stopped(outcome) => Ok(outcome),
        proxiima_core::ReconcileUntilOutcome::Unsettled(_) => Err(StorageError::Unavailable(
            "reconcile transaction outcome remained unconfirmed".into(),
        )),
    }
}

#[derive(Clone, Copy, Default)]
struct DeadlineTimeoutCap {
    tx_deadline: Option<tokio::time::Instant>,
}

impl DeadlineTimeoutCap {
    /// True only when the raw `sqlx::Error` is PostgreSQL's dedicated
    /// `transaction_timeout` SQLSTATE (`25P04`) and our deadline actually
    /// armed that timer — never an explicit backend cancellation (`57014`),
    /// an uncapped lock refusal (`55P03`), or a tighter session timeout.
    fn is_deadline_timeout(self, err: &sqlx::Error) -> bool {
        let sqlx::Error::Database(db) = err else {
            return false;
        };
        let Some(tx_deadline) = self.tx_deadline else {
            return false;
        };
        db.code().as_deref() == Some("25P04")
            && tokio::time::Instant::now() + std::time::Duration::from_millis(25) >= tx_deadline
    }
}

enum ReconcileStepError {
    Sqlx(sqlx::Error),
    Storage(StorageError),
}

enum ReconcileSettlement<T> {
    Committed(T),
    DeadlineExpired,
    /// A started transaction was disconnected before PostgreSQL confirmed
    /// settlement (mid-statement client deadline, unconfirmed `ROLLBACK`, or
    /// deadline/transport error after `COMMIT`), so PostgreSQL may still hold
    /// transaction locks.
    Unsettled,
}

/// Cap transaction-local `transaction_timeout` to `cap_ms` without widening
/// any tighter server or session timeout already in force.
///
/// Proxiima's PostgreSQL baseline requires PostgreSQL 18 (`uuidv7()`), so
/// `transaction_timeout` is always available. Arming `transaction_timeout`
/// covers statements, lock waits, and pre-commit work up until PostgreSQL
/// disables `transaction_timeout` before recording the durable commit, leaves
/// any tighter session `lock_timeout` or `statement_timeout` intact, and
/// aborts with the dedicated, locale-independent SQLSTATE `25P04`. Once
/// `COMMIT` enters the durable commit path, the client deadline bounds only
/// the wait for PostgreSQL's reply; if that reply does not arrive before the
/// deadline (or rollback/backend exit cannot be confirmed), reconciliation
/// discards the connection and reports an unsettled outcome.
///
/// Because PostgreSQL 17/18 leaves an already-active transaction timer running
/// when its setting changes from one positive value to another, shortening a
/// longer session `transaction_timeout` disarms to `0` first and then rearms
/// `cap_ms` in one statement.
async fn apply_transaction_deadline_timeouts(
    conn: &mut sqlx::PgConnection,
    cap_ms: i64,
    tx_deadline: tokio::time::Instant,
) -> Result<DeadlineTimeoutCap, sqlx::Error> {
    let cur_tx: i64 = sqlx::query_scalar(
        "SELECT setting::bigint FROM pg_settings WHERE name = 'transaction_timeout'",
    )
    .fetch_one(&mut *conn)
    .await?;

    if cur_tx > 0 && cur_tx <= cap_ms {
        // Preserve any equally tight or tighter transaction timer armed at
        // BEGIN. Only treat an exact tie as our deadline cap.
        return Ok(DeadlineTimeoutCap {
            tx_deadline: (cur_tx == cap_ms).then_some(tx_deadline),
        });
    }
    if cur_tx > cap_ms {
        // PostgreSQL 17/18 leaves an active TRANSACTION_TIMEOUT timer running
        // on a positive -> positive change; disarm before rearming.
        sqlx::query(
            "SELECT set_config('transaction_timeout', '0', true), \
                    set_config('transaction_timeout', $1, true)",
        )
        .bind(format!("{cap_ms}ms"))
        .execute(&mut *conn)
        .await?;
    } else {
        sqlx::query("SELECT set_config('transaction_timeout', $1, true)")
            .bind(format!("{cap_ms}ms"))
            .execute(&mut *conn)
            .await?;
    }
    Ok(DeadlineTimeoutCap {
        tx_deadline: Some(tx_deadline),
    })
}

/// Grace window for bounded cleanup (`ROLLBACK` or settling a healthy read
/// after explicit stop) when no tighter wall-clock deadline is attached; when
/// a deadline IS attached, cleanup is strictly capped at that deadline and
/// never overruns it.
const ROLLBACK_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Cleanup reserve carved out inside an attached wall-clock deadline when
/// arming PostgreSQL's `transaction_timeout` so server-side `25P04` delivery
/// or client `ROLLBACK` finishes strictly before the caller's absolute
/// deadline (`Proxiima.Embeddings.startupReconcileSeconds`).
const CLEANUP_RESERVE: std::time::Duration = std::time::Duration::from_millis(250);

fn reserved_tx_budget(remaining: std::time::Duration) -> std::time::Duration {
    let reserve = remaining.min(CLEANUP_RESERVE).min(remaining / 4);
    remaining
        .saturating_sub(reserve)
        .max(std::time::Duration::from_millis(1))
}

#[derive(Clone, Copy)]
struct BackendId {
    pid: i32,
    backend_start: time::OffsetDateTime,
    postmaster_start: time::OffsetDateTime,
    system_identifier: i64,
    timeline_id: i32,
}

/// One explicit platform transaction owned by its raw `PoolConnection`.
///
/// Borrowing `&mut PgConnection` for every statement (`BEGIN`, platform scope
/// binding, `transaction_timeout` arming, reconcile work, `COMMIT`, and
/// `ROLLBACK`) instead of moving the connection into a `sqlx::Transaction`
/// guarantees that whenever a wall-clock deadline expires or transaction state
/// becomes uncertain, [`Self::discard`] (and [`Drop`]) calls
/// [`sqlx::pool::PoolConnection::detach`] to synchronously release the pool
/// permit and close the socket without entering `SQLx`'s background
/// `return_to_pool` cleanup.
struct ReconcileTx {
    conn: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
    backend: Option<BackendId>,
}

impl ReconcileTx {
    const fn new(conn: sqlx::pool::PoolConnection<sqlx::Postgres>) -> Self {
        Self {
            conn: Some(conn),
            backend: None,
        }
    }

    fn set_backend(&mut self, backend: BackendId) {
        self.backend = Some(backend);
    }

    const fn backend_id(&self) -> Option<BackendId> {
        self.backend
    }

    fn conn_mut(&mut self) -> &mut sqlx::PgConnection {
        self.conn
            .as_mut()
            .expect("reconcile connection is active until settled")
    }

    /// Return the connection cleanly to the pool after a confirmed `COMMIT` or
    /// `ROLLBACK`.
    fn return_clean(mut self) {
        drop(self.conn.take());
    }

    /// Detach and drop the connection synchronously so the pool permit is
    /// released immediately and PostgreSQL closes/aborts any uncertain session.
    fn discard(mut self) {
        if let Some(conn) = self.conn.take() {
            drop(conn.detach());
        }
    }

    /// Attempt a bounded `ROLLBACK` strictly within `deadline` (and at most
    /// [`ROLLBACK_GRACE`] when no tighter deadline is set), returning the clean
    /// connection to the pool on confirmed completion and synchronously
    /// detaching/closing on failure or expiry. Returns `true` iff PostgreSQL
    /// explicitly confirmed `ROLLBACK`.
    async fn rollback_or_discard(mut self, deadline: Option<tokio::time::Instant>) -> bool {
        let now = tokio::time::Instant::now();
        let cap = match deadline {
            Some(deadline) => {
                if now >= deadline {
                    self.discard();
                    return false;
                }
                Some(deadline.min(now + ROLLBACK_GRACE))
            }
            None => Some(now + ROLLBACK_GRACE),
        };
        let rolled_back = match self.conn.as_mut() {
            Some(conn) => matches!(
                await_deadline(cap, sqlx::raw_sql("ROLLBACK").execute(&mut **conn)).await,
                Some(Ok(_))
            ),
            None => return true,
        };
        if rolled_back {
            self.return_clean();
        } else {
            self.discard();
        }
        rolled_back
    }
}

impl Drop for ReconcileTx {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            drop(conn.detach());
        }
    }
}

async fn await_deadline<T>(
    deadline: Option<tokio::time::Instant>,
    fut: impl std::future::Future<Output = T>,
) -> Option<T> {
    match deadline {
        Some(deadline) => tokio::select! {
            biased;
            res = fut => Some(res),
            () = tokio::time::sleep_until(deadline) => None,
        },
        None => Some(fut.await),
    }
}

/// Await an already-dispatched database step (`BEGIN`, scope binding, timeout
/// arming, or read-only owner paging) under `stop` and `deadline`:
/// - Never overruns `deadline`: if `stop.deadline_expired()`, returns `None`
///   immediately.
/// - On explicit `stop` (quiesce/shutdown) before `deadline` (or with
///   `deadline = None`), allows the in-flight statement up to
///   `min(deadline, now + ROLLBACK_GRACE)` so a healthy server finishes the
///   step and confirms `ROLLBACK` (keeping the worker resumable) while a
///   stalled socket still detaches promptly and reports `Unsettled`.
async fn await_bounded_on_stop<T>(
    stop: Option<&proxiima_core::storage_ports::ReconcileStop>,
    deadline: Option<tokio::time::Instant>,
    fut: impl std::future::Future<Output = T>,
) -> Option<T> {
    let Some(stop) = stop else {
        return Some(fut.await);
    };
    tokio::pin!(fut);
    let first = tokio::select! {
        biased;
        () = stop.wait() => None,
        res = &mut fut => Some(res),
    };
    match first {
        Some(res) => Some(res),
        None if stop.deadline_expired() => None,
        None => {
            let grace = tokio::time::Instant::now() + ROLLBACK_GRACE;
            let cleanup_deadline = deadline.map_or(Some(grace), |d| Some(d.min(grace)));
            await_deadline(cleanup_deadline, &mut fut).await
        }
    }
}

fn is_pg_session_terminated(err: &sqlx::Error) -> bool {
    let sqlx::Error::Database(db) = err else {
        return false;
    };
    db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
        .is_some_and(|pg| {
            matches!(
                pg.severity(),
                sqlx::postgres::PgSeverity::Fatal | sqlx::postgres::PgSeverity::Panic
            )
        })
}

/// Confirm via `pg_stat_activity` strictly within `deadline` (or at most
/// [`ROLLBACK_GRACE`] when no tighter deadline is attached) that PostgreSQL
/// finished `proc_exit` (`ShutdownPostgres` -> `AbortOutOfAnyTransaction` ->
/// `LockReleaseAll` -> `pgstat_beshutdown_hook`) for `backend`.
///
/// PostgreSQL 18 flushes `FATAL`/`PANIC` `ErrorResponse` frames (including
/// `25P04` `transaction_timeout`) before `proc_exit` aborts the open
/// transaction and releases locks. Callers must call [`ReconcileTx::discard`]
/// first so a single-slot pool has a slot available for the probe, and must
/// report `Unsettled` whenever confirmation does not succeed within the bound.
async fn confirm_backend_exited(
    platform: &crate::PgPlatformScope,
    backend: Option<BackendId>,
    deadline: Option<tokio::time::Instant>,
) -> bool {
    let Some(backend) = backend else {
        return false;
    };
    let now = tokio::time::Instant::now();
    let cap = match deadline {
        Some(deadline) => {
            if now >= deadline {
                return false;
            }
            deadline.min(now + ROLLBACK_GRACE)
        }
        None => now + ROLLBACK_GRACE,
    };
    let Some(Ok(mut conn)) = await_deadline(Some(cap), platform.acquire_connection()).await else {
        return false;
    };
    loop {
        // Verify the probe reached the exact PostgreSQL postmaster instance and
        // timeline that opened the transaction (`pg_postmaster_start_time()`,
        // `pg_control_system().system_identifier`, and
        // `pg_control_checkpoint().timeline_id`). After a failover or pool
        // reroute onto another PostgreSQL instance, `pg_stat_activity` on the
        // new instance never contains the old backend, so probing without
        // instance proof would falsely confirm settlement while instance A may
        // still hold transaction locks.
        let check = sqlx::query_as::<_, (bool, bool)>(
            "SELECT (
                 pg_postmaster_start_time() = $3
                 AND cs.system_identifier = $4
                 AND cc.timeline_id = $5
             ) AS same_instance,
             EXISTS(
                 SELECT 1
                   FROM pg_stat_activity
                  WHERE pid = $1
                    AND backend_start = $2
             ) AS backend_alive
               FROM pg_control_system() cs
              CROSS JOIN pg_control_checkpoint() cc",
        )
        .bind(backend.pid)
        .bind(backend.backend_start)
        .bind(backend.postmaster_start)
        .bind(backend.system_identifier)
        .bind(backend.timeline_id)
        .fetch_one(&mut *conn);
        match await_deadline(Some(cap), check).await {
            Some(Ok((false, _))) => return false,
            Some(Ok((true, false))) => return true,
            Some(Ok((true, true))) => {
                let now = tokio::time::Instant::now();
                if now >= cap {
                    return false;
                }
                let wake = (now + std::time::Duration::from_millis(5)).min(cap);
                tokio::time::sleep_until(wake).await;
            }
            Some(Err(_)) | None => {
                drop(conn.detach());
                return false;
            }
        }
    }
}

/// Settle one reconcile transaction against `stop` and `cap`:
///
/// - On deadline expiry or bounded stop expiry during the statement (`None`):
///   discard the connection synchronously via [`ReconcileTx::discard`] and
///   return [`ReconcileSettlement::Unsettled`] because PostgreSQL has not
///   confirmed abort.
/// - On a step error (`Some(Err(..))`): for PostgreSQL `FATAL`/`PANIC`
///   responses (including `25P04` `transaction_timeout`), PostgreSQL 18 flushes
///   the error frame before `proc_exit` aborts the transaction and releases
///   locks; discard the connection and confirm backend exit via
///   [`confirm_backend_exited`] strictly within `deadline` before reporting
///   `DeadlineExpired` or propagating `Err`, otherwise report `Unsettled`. For
///   non-fatal errors, confirm `ROLLBACK` via [`ReconcileTx::rollback_or_discard`]
///   or report `Unsettled`.
/// - On step success (`Some(Ok(value))`): roll back if `stop.deadline_expired()`,
///   otherwise await `COMMIT` bounded by `stop` and `deadline`. Any unconfirmed
///   `COMMIT` (deadline, stop grace expiry, `FATAL`, or transport error)
///   discards the connection and returns [`ReconcileSettlement::Unsettled`].
async fn settle_reconcile_tx<T>(
    platform: &crate::PgPlatformScope,
    tx: ReconcileTx,
    result: Option<Result<T, ReconcileStepError>>,
    stop: Option<&proxiima_core::storage_ports::ReconcileStop>,
    cap: DeadlineTimeoutCap,
    wake_enqueued: impl FnOnce(&T) -> bool,
) -> Result<ReconcileSettlement<T>, StorageError> {
    let deadline = stop.and_then(proxiima_core::storage_ports::ReconcileStop::deadline);
    match result {
        None => {
            tx.discard();
            tracing::warn!(
                "reconcile statement hit stop/deadline before PostgreSQL confirmed abort; \
                 discarded connection and reporting unsettled transaction"
            );
            Ok(ReconcileSettlement::Unsettled)
        }
        Some(Err(step_err)) => match step_err {
            ReconcileStepError::Sqlx(err) if cap.is_deadline_timeout(&err) => {
                let backend = tx.backend_id();
                tx.discard();
                if confirm_backend_exited(platform, backend, deadline).await {
                    Ok(ReconcileSettlement::DeadlineExpired)
                } else {
                    tracing::warn!(
                        error = %err,
                        "reconcile deadline timeout received before PostgreSQL backend exit was \
                         confirmed; reporting unsettled transaction"
                    );
                    Ok(ReconcileSettlement::Unsettled)
                }
            }
            ReconcileStepError::Sqlx(err) if is_pg_session_terminated(&err) => {
                let backend = tx.backend_id();
                tx.discard();
                if stop.is_none() || confirm_backend_exited(platform, backend, deadline).await {
                    Err(map_err(err))
                } else {
                    tracing::warn!(
                        error = %err,
                        "reconcile fatal PostgreSQL error received before backend exit was \
                         confirmed; reporting unsettled transaction"
                    );
                    Ok(ReconcileSettlement::Unsettled)
                }
            }
            step_err => {
                let err = match step_err {
                    ReconcileStepError::Sqlx(err) => map_err(err),
                    ReconcileStepError::Storage(err) => err,
                };
                if tx.rollback_or_discard(deadline).await {
                    Err(err)
                } else {
                    tracing::warn!(
                        error = %err,
                        "reconcile rollback after step error was not confirmed by PostgreSQL; \
                         discarded connection and reporting unsettled transaction"
                    );
                    Ok(ReconcileSettlement::Unsettled)
                }
            }
        },
        Some(Ok(value)) => commit_reconcile_tx(platform, tx, value, stop, cap, wake_enqueued).await,
    }
}

async fn commit_reconcile_tx<T>(
    platform: &crate::PgPlatformScope,
    mut tx: ReconcileTx,
    value: T,
    stop: Option<&proxiima_core::storage_ports::ReconcileStop>,
    cap: DeadlineTimeoutCap,
    wake_enqueued: impl FnOnce(&T) -> bool,
) -> Result<ReconcileSettlement<T>, StorageError> {
    let deadline = stop.and_then(proxiima_core::storage_ports::ReconcileStop::deadline);
    if stop.is_some_and(proxiima_core::storage_ports::ReconcileStop::deadline_expired) {
        return if tx.rollback_or_discard(deadline).await {
            Ok(ReconcileSettlement::DeadlineExpired)
        } else {
            tracing::warn!(
                "reconcile rollback after deadline was not confirmed by PostgreSQL; \
                 reporting unsettled transaction"
            );
            Ok(ReconcileSettlement::Unsettled)
        };
    }
    let wake = wake_enqueued(&value);
    let commit_res = {
        let conn = tx.conn_mut();
        let commit_fut = async move {
            let query = sqlx::raw_sql("COMMIT").execute(conn);
            if wake {
                proxiima_core::write_wake::commit_and_wake(query).await
            } else {
                query.await
            }
        };
        await_bounded_on_stop(stop, deadline, commit_fut).await
    };
    match commit_res {
        Some(Ok(_)) => {
            tx.return_clean();
            Ok(ReconcileSettlement::Committed(value))
        }
        Some(Err(err)) => {
            if cap.is_deadline_timeout(&err) {
                let backend = tx.backend_id();
                tx.discard();
                if Box::pin(confirm_backend_exited(platform, backend, deadline)).await {
                    Ok(ReconcileSettlement::DeadlineExpired)
                } else {
                    tracing::warn!(
                        error = %err,
                        "reconcile commit deadline timeout received before PostgreSQL backend exit \
                         was confirmed; reporting unsettled transaction"
                    );
                    Ok(ReconcileSettlement::Unsettled)
                }
            } else if is_pg_session_terminated(&err)
                || !matches!(
                    &err,
                    sqlx::Error::Database(db)
                        if !db.code().is_some_and(|code| code.starts_with("08"))
                )
            {
                tx.discard();
                tracing::warn!(
                    error = %err,
                    "reconcile commit outcome ambiguous after fatal/transport error; \
                     discarded connection and reporting unsettled transaction"
                );
                Ok(ReconcileSettlement::Unsettled)
            } else if tx.rollback_or_discard(deadline).await {
                Err(map_err(err))
            } else {
                tracing::warn!(
                    error = %err,
                    "reconcile commit error settlement was not confirmed by PostgreSQL; \
                     discarded connection and reporting unsettled transaction"
                );
                Ok(ReconcileSettlement::Unsettled)
            }
        }
        None => {
            tx.discard();
            tracing::warn!(
                "reconcile commit outcome unconfirmed at stop/deadline; \
                 discarded connection and reporting unsettled transaction"
            );
            Ok(ReconcileSettlement::Unsettled)
        }
    }
}

enum BeginTxOutcome {
    Started(ReconcileTx, DeadlineTimeoutCap),
    /// Stopped or expired before `BEGIN` was sent, or after a confirmed
    /// `ROLLBACK`.
    Stopped,
    /// Disconnected during transaction setup or after an unconfirmed `ROLLBACK`.
    Unsettled,
}

async fn rollback_on_setup_stop(
    tx: ReconcileTx,
    deadline: Option<tokio::time::Instant>,
) -> BeginTxOutcome {
    if tx.rollback_or_discard(deadline).await {
        BeginTxOutcome::Stopped
    } else {
        BeginTxOutcome::Unsettled
    }
}

async fn handle_begin_tx_error(
    tx: ReconcileTx,
    err: sqlx::Error,
    stop_active: bool,
    deadline: Option<tokio::time::Instant>,
) -> Result<BeginTxOutcome, StorageError> {
    if stop_active
        && (is_pg_session_terminated(&err)
            || !matches!(
                &err,
                sqlx::Error::Database(db)
                    if !db.code().is_some_and(|code| code.starts_with("08"))
            ))
    {
        tx.discard();
        tracing::warn!(
            error = %err,
            "reconcile BEGIN outcome ambiguous after fatal/transport error; \
             discarded connection and reporting unsettled transaction"
        );
        return Ok(BeginTxOutcome::Unsettled);
    }
    if stop_active {
        return if tx.rollback_or_discard(deadline).await {
            Err(map_err(err))
        } else {
            Ok(BeginTxOutcome::Unsettled)
        };
    }
    tx.discard();
    Err(map_err(err))
}

/// Open one explicit platform transaction while remaining interruptible by
/// `stop` (and any attached wall-clock deadline) during pool acquisition,
/// `BEGIN`, platform scope binding, and `transaction_timeout` arming,
/// propagating [`BeginTxOutcome::Unsettled`] whenever setup or cleanup is cut
/// short without PostgreSQL confirming rollback.
async fn begin_platform_tx_until(
    platform: &crate::PgPlatformScope,
    stop: Option<&proxiima_core::storage_ports::ReconcileStop>,
) -> Result<BeginTxOutcome, StorageError> {
    let deadline = stop.and_then(proxiima_core::storage_ports::ReconcileStop::deadline);
    if stop.is_some_and(|s| s.is_stopped() || s.deadline_expired()) {
        return Ok(BeginTxOutcome::Stopped);
    }
    let conn = if let Some(stop) = stop {
        tokio::select! {
            biased;
            () = stop.wait() => return Ok(BeginTxOutcome::Stopped),
            conn = platform.acquire_connection() => conn?,
        }
    } else {
        platform.acquire_connection().await?
    };
    if stop.is_some_and(|s| s.is_stopped() || s.deadline_expired()) {
        drop(conn);
        return Ok(BeginTxOutcome::Stopped);
    }

    let mut tx = ReconcileTx::new(conn);
    match await_bounded_on_stop(
        stop,
        deadline,
        sqlx::raw_sql(crate::platform_scope::BEGIN_READ_COMMITTED).execute(tx.conn_mut()),
    )
    .await
    {
        Some(Ok(_)) => {}
        Some(Err(err)) => return handle_begin_tx_error(tx, err, stop.is_some(), deadline).await,
        None => {
            tx.discard();
            return Ok(BeginTxOutcome::Unsettled);
        }
    }
    if stop.is_some_and(|s| s.is_stopped() || s.deadline_expired()) {
        return Ok(rollback_on_setup_stop(tx, deadline).await);
    }
    match await_bounded_on_stop(stop, deadline, platform.bind_transaction(tx.conn_mut())).await {
        Some(Ok(())) => {}
        Some(Err(err)) => {
            return if tx.rollback_or_discard(deadline).await {
                Err(err)
            } else {
                Ok(BeginTxOutcome::Unsettled)
            };
        }
        None => {
            tx.discard();
            return Ok(BeginTxOutcome::Unsettled);
        }
    }
    if stop.is_some_and(|s| s.is_stopped() || s.deadline_expired()) {
        return Ok(rollback_on_setup_stop(tx, deadline).await);
    }
    if stop.is_some() {
        match await_bounded_on_stop(stop, deadline, fetch_backend_id(tx.conn_mut())).await {
            Some(Ok(Some(backend))) => tx.set_backend(backend),
            Some(Ok(None)) => {}
            Some(Err(err)) => {
                return if tx.rollback_or_discard(deadline).await {
                    Err(map_err(err))
                } else {
                    Ok(BeginTxOutcome::Unsettled)
                };
            }
            None => {
                tx.discard();
                return Ok(BeginTxOutcome::Unsettled);
            }
        }
        if stop.is_some_and(|s| s.is_stopped() || s.deadline_expired()) {
            return Ok(rollback_on_setup_stop(tx, deadline).await);
        }
    }
    arm_deadline_timeout_in_tx(platform, tx, stop, deadline).await
}

async fn fetch_backend_id(conn: &mut sqlx::PgConnection) -> Result<Option<BackendId>, sqlx::Error> {
    let row = sqlx::query_as::<_, (i32, time::OffsetDateTime, time::OffsetDateTime, i64, i32)>(
        "SELECT pg_backend_pid(),
                a.backend_start,
                pg_postmaster_start_time(),
                cs.system_identifier,
                cc.timeline_id
           FROM pg_stat_activity a
          CROSS JOIN pg_control_system() cs
          CROSS JOIN pg_control_checkpoint() cc
          WHERE a.pid = pg_backend_pid()
            AND a.backend_start IS NOT NULL",
    )
    .fetch_optional(conn)
    .await?;
    Ok(row.map(
        |(pid, backend_start, postmaster_start, system_identifier, timeline_id)| BackendId {
            pid,
            backend_start,
            postmaster_start,
            system_identifier,
            timeline_id,
        },
    ))
}

async fn arm_deadline_timeout_in_tx(
    platform: &crate::PgPlatformScope,
    mut tx: ReconcileTx,
    stop: Option<&proxiima_core::storage_ports::ReconcileStop>,
    deadline: Option<tokio::time::Instant>,
) -> Result<BeginTxOutcome, StorageError> {
    let Some(remaining) = stop.and_then(proxiima_core::storage_ports::ReconcileStop::remaining)
    else {
        return Ok(BeginTxOutcome::Started(tx, DeadlineTimeoutCap::default()));
    };
    if remaining.is_zero() {
        return Ok(rollback_on_setup_stop(tx, deadline).await);
    }
    let tx_budget = reserved_tx_budget(remaining);
    let tx_deadline = tokio::time::Instant::now() + tx_budget;
    let cap_ms = i64::try_from(tx_budget.as_nanos().div_ceil(1_000_000))
        .unwrap_or(i64::MAX)
        .max(1);
    let cap = match await_bounded_on_stop(
        stop,
        deadline,
        apply_transaction_deadline_timeouts(tx.conn_mut(), cap_ms, tx_deadline),
    )
    .await
    {
        Some(Ok(cap)) => cap,
        Some(Err(err)) if is_pg_session_terminated(&err) => {
            let backend = tx.backend_id();
            tx.discard();
            return if confirm_backend_exited(platform, backend, deadline).await {
                Err(map_err(err))
            } else {
                Ok(BeginTxOutcome::Unsettled)
            };
        }
        Some(Err(err)) => {
            return if tx.rollback_or_discard(deadline).await {
                Err(map_err(err))
            } else {
                Ok(BeginTxOutcome::Unsettled)
            };
        }
        None => {
            tx.discard();
            return Ok(BeginTxOutcome::Unsettled);
        }
    };
    if stop.is_some_and(|s| s.is_stopped() || s.deadline_expired()) {
        return Ok(rollback_on_setup_stop(tx, deadline).await);
    }
    Ok(BeginTxOutcome::Started(tx, cap))
}

async fn extend_lease_step<T>(
    conn: &mut sqlx::PgConnection,
    lease: Option<&crate::maintenance_lease::MaintenanceLease>,
    step: Option<Result<T, ReconcileStepError>>,
) -> Option<Result<T, ReconcileStepError>> {
    match (step, lease) {
        (Some(Ok(value)), Some(lease)) => match lease.extend_locked_in_tx(conn).await {
            Ok(()) => Some(Ok(value)),
            Err(err) => Some(Err(ReconcileStepError::Storage(err))),
        },
        (other, _) => other,
    }
}

async fn reconcile_embeddings_inner(
    _pool: &PgPool,
    platform: &crate::PgPlatformScope,
    options: EmbeddingReconcileOptions<'_>,
    stale_claim_timeout_seconds: i64,
    lease: Option<&crate::maintenance_lease::MaintenanceLease>,
    stop: Option<&proxiima_core::storage_ports::ReconcileStop>,
) -> Result<proxiima_core::ReconcileUntilOutcome, StorageError> {
    reconcile_embeddings_paged(
        platform,
        options,
        stale_claim_timeout_seconds,
        lease,
        stop,
        RECLAIM_OWNER_PAGE,
    )
    .await
}

async fn reconcile_embeddings_paged(
    platform: &crate::PgPlatformScope,
    options: EmbeddingReconcileOptions<'_>,
    stale_claim_timeout_seconds: i64,
    lease: Option<&crate::maintenance_lease::MaintenanceLease>,
    stop: Option<&proxiima_core::storage_ports::ReconcileStop>,
    reclaim_owner_page: i64,
) -> Result<proxiima_core::ReconcileUntilOutcome, StorageError> {
    let mut budget = resolve_reconcile_limit(options.limit)?;
    let mut total = EmbeddingReconcileOutcome::default();
    if budget == 0 {
        return Ok(proxiima_core::ReconcileUntilOutcome::Settled(total));
    }
    let deadline = stop.and_then(proxiima_core::storage_ports::ReconcileStop::deadline);
    match reclaim_stale_claim_pages(
        platform,
        options,
        stale_claim_timeout_seconds,
        lease,
        stop,
        reclaim_owner_page,
    )
    .await?
    {
        ReclaimPhase::Done => {}
        ReclaimPhase::Stopped => {
            return Ok(proxiima_core::ReconcileUntilOutcome::Stopped(total));
        }
        ReclaimPhase::Unsettled => {
            return Ok(proxiima_core::ReconcileUntilOutcome::Unsettled(total));
        }
    }

    // One page per transaction bounds the result cardinality and downstream head probes.
    let mut after = None;
    loop {
        let (mut tx, cap) = match begin_platform_tx_until(platform, stop).await? {
            BeginTxOutcome::Started(tx, cap) => (tx, cap),
            BeginTxOutcome::Stopped => {
                return Ok(proxiima_core::ReconcileUntilOutcome::Stopped(total));
            }
            BeginTxOutcome::Unsettled => {
                return Ok(proxiima_core::ReconcileUntilOutcome::Unsettled(total));
            }
        };
        if let Some(lease) = lease
            && let Err(err) = lease.assert_held_in_tx(tx.conn_mut()).await
        {
            tx.rollback_or_discard(deadline).await;
            return Err(err);
        }
        let page = await_bounded_on_stop(
            stop,
            deadline,
            reconcile_page(tx.conn_mut(), options, budget, after),
        )
        .await;
        let page = extend_lease_step(tx.conn_mut(), lease, page).await;
        let page =
            match settle_reconcile_tx(platform, tx, page, stop, cap, |page| page.enqueued > 0)
                .await?
            {
                ReconcileSettlement::Committed(page) => page,
                ReconcileSettlement::DeadlineExpired => {
                    return Ok(proxiima_core::ReconcileUntilOutcome::Stopped(total));
                }
                ReconcileSettlement::Unsettled => {
                    return Ok(proxiima_core::ReconcileUntilOutcome::Unsettled(total));
                }
            };
        total.scanned += page.scanned;
        total.enqueued += page.enqueued;
        total.skipped += page.scanned.saturating_sub(page.enqueued);
        budget = budget.saturating_sub(i64::try_from(page.scanned).unwrap_or(i64::MAX));
        match page.next {
            Some(next) if budget > 0 => after = Some(next),
            _ => return Ok(proxiima_core::ReconcileUntilOutcome::Settled(total)),
        }
    }
}

/// `owner`'s reconcile in every space of `options`, in one transaction that
/// commits whole or enqueues nothing.
///
/// It takes the Owner's route revision lock exclusively before any row, or
/// under [`proxiima_core::OpenWrites::Skip`] answers `Retryable` while a
/// write holds it, so
/// no other reconcile, writer or purge of the Owner locks a row while it
/// runs, and refuses with [`StorageError::RouteRevisionStale`], writing
/// nothing, when the durable minimum does not admit the route's revision: a
/// host's publication of a newer revision raised it under the same lock
/// (`Proxiima.Embeddings.nothing_written_after_a_publication`). With no limit or no space it
/// only checks. Otherwise it admits the route as a write does, then, while
/// the limit lasts, reclaims the Owner's stale claims in each space it
/// reaches and enqueues its candidates there, page after page, the spaces in
/// order sharing the limit. Under [`EmbeddingReconcileScope::IncludeStale`]
/// the heads missing from any space take the limit first, so a bounded pass
/// never refreshes covered `current` heads while `next` lacks one.
///
/// # Errors
///
/// `ConstraintViolation` for a missing or negative limit; the refusal
/// above; otherwise maps SQL failures through the shared mapper.
pub(crate) async fn reconcile_owner_embeddings(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    options: proxiima_core::OwnerReconcileOptions<'_>,
    stale_claim_timeout_seconds: i64,
) -> Result<EmbeddingReconcileOutcome, StorageError> {
    let mut budget = resolve_reconcile_limit(options.limit)?;
    let owner = options.owner;
    let owners = std::slice::from_ref(owner);
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    let result = async {
        super::route_revision::hold_route_revision_exclusively_tx(
            tx.as_mut(),
            owner,
            options.open_writes,
        )
        .await?;
        // The owner fence after the route revision lock, as in a purge, and
        // before the floor check and the admission: a removed owner is
        // refused here, whatever revision the call names.
        crate::access::fences::lock_owner_fence_shared_tx(&mut tx, owner).await?;
        let mut total = EmbeddingReconcileOutcome::default();
        if budget == 0 || options.spaces.is_empty() {
            let floor = super::route_revision::route_min_revision_tx(tx.as_mut(), owner).await?;
            super::route_revision::refuse_below_floor(owner, options.route_revision, floor)?;
            return Ok(total);
        }
        let admission = super::route_revision::admit_write_routes_tx(
            tx.as_mut(),
            &[(*owner, options.route_revision, options.spaces)],
        )
        .await?;
        let space_options = |space, scope, limit| EmbeddingReconcileOptions {
            space,
            owners: Some(owners),
            scope,
            limit: Some(limit),
            route_revision: options.route_revision,
            non_embeddable_schemas: options.non_embeddable_schemas,
        };
        let passes = match options.scope {
            EmbeddingReconcileScope::IncludeStale => vec![
                EmbeddingReconcileScope::MissingOnly,
                EmbeddingReconcileScope::IncludeStale,
            ],
            scope => vec![scope],
        };
        let mut reclaimed = Vec::new();
        for pass in passes {
            for space in options.spaces {
                if budget > 0 && !reclaimed.contains(&space) {
                    reclaim_stale_claims(
                        tx.as_mut(),
                        space_options(space, pass, budget),
                        stale_claim_timeout_seconds,
                        None,
                        RECLAIM_OWNER_PAGE,
                    )
                    .await
                    .map_err(step_storage_error)?;
                    reclaimed.push(space);
                }
                let mut after = None;
                while budget > 0 {
                    let page = reconcile_page(
                        tx.as_mut(),
                        space_options(space, pass, budget),
                        budget,
                        after,
                    )
                    .await
                    .map_err(step_storage_error)?;
                    total.scanned += page.scanned;
                    total.enqueued += page.enqueued;
                    total.skipped += page.scanned.saturating_sub(page.enqueued);
                    budget = budget.saturating_sub(i64::try_from(page.scanned).unwrap_or(i64::MAX));
                    match page.next {
                        Some(next) => after = Some(next),
                        None => break,
                    }
                }
            }
        }
        admission.persist(tx.as_mut()).await?;
        Ok(total)
    }
    .await;
    crate::write_wake::finish_enqueuing(tx, result, |total| total.enqueued > 0).await
}

fn step_storage_error(err: ReconcileStepError) -> StorageError {
    match err {
        ReconcileStepError::Sqlx(err) => map_err(err),
        ReconcileStepError::Storage(err) => err,
    }
}

/// How the stale-claim reclaim that opens a reconcile pass ended.
enum ReclaimPhase {
    Done,
    Stopped,
    Unsettled,
}

/// Reclaim the stale claims `options` reaches, one page of Owners per
/// transaction (`reclaim_owner_page` of them in a pass over every Owner),
/// committing each page before the next takes its route revision locks.
async fn reclaim_stale_claim_pages(
    platform: &crate::PgPlatformScope,
    options: EmbeddingReconcileOptions<'_>,
    stale_claim_timeout_seconds: i64,
    lease: Option<&crate::maintenance_lease::MaintenanceLease>,
    stop: Option<&proxiima_core::storage_ports::ReconcileStop>,
    reclaim_owner_page: i64,
) -> Result<ReclaimPhase, StorageError> {
    let deadline = stop.and_then(proxiima_core::storage_ports::ReconcileStop::deadline);
    let mut reclaimed = 0_u64;
    let mut after_owner = None;
    loop {
        let (mut tx, cap) = match begin_platform_tx_until(platform, stop).await? {
            BeginTxOutcome::Started(tx, cap) => (tx, cap),
            BeginTxOutcome::Stopped => return Ok(ReclaimPhase::Stopped),
            BeginTxOutcome::Unsettled => return Ok(ReclaimPhase::Unsettled),
        };
        if let Some(lease) = lease
            && let Err(err) = lease.assert_held_in_tx(tx.conn_mut()).await
        {
            tx.rollback_or_discard(deadline).await;
            return Err(err);
        }
        let page = await_bounded_on_stop(
            stop,
            deadline,
            reclaim_stale_claims(
                tx.conn_mut(),
                options,
                stale_claim_timeout_seconds,
                after_owner,
                reclaim_owner_page,
            ),
        )
        .await;
        let page = extend_lease_step(tx.conn_mut(), lease, page).await;
        match settle_reconcile_tx(platform, tx, page, stop, cap, |_| false).await? {
            ReconcileSettlement::Committed(page) => {
                reclaimed += page.reclaimed;
                match page.next {
                    Some(next) => after_owner = Some(next),
                    None => break,
                }
            }
            ReconcileSettlement::DeadlineExpired => return Ok(ReclaimPhase::Stopped),
            ReconcileSettlement::Unsettled => return Ok(ReclaimPhase::Unsettled),
        }
    }
    if reclaimed > 0 {
        tracing::warn!(
            reclaimed,
            stale_after_seconds = stale_claim_timeout_seconds,
            "reclaimed abandoned processing embedding jobs"
        );
    }
    Ok(ReclaimPhase::Done)
}

/// What one stale-claim reclaim transaction did.
struct ReclaimPage {
    reclaimed: u64,
    /// The last Owner of a full page over every Owner, after which more may
    /// hold stale claims.
    next: Option<uuid::Uuid>,
}

/// Reclaim the stale claims of the Owners and space `options` reconciles: of
/// the named Owners at once, or, over every Owner, of the first `page`
/// Owners after `after` that hold one.
async fn reclaim_stale_claims(
    conn: &mut sqlx::PgConnection,
    options: EmbeddingReconcileOptions<'_>,
    older_than_seconds: i64,
    after: Option<uuid::Uuid>,
    page: i64,
) -> Result<ReclaimPage, ReconcileStepError> {
    if older_than_seconds < 1 {
        return Err(ReconcileStepError::Storage(
            StorageError::ConstraintViolation(
                "stale processing reclaim window must be positive".into(),
            ),
        ));
    }
    let Some(owners) = options.owners else {
        let stale: Vec<uuid::Uuid> = sqlx::query_scalar(STALE_CLAIM_OWNERS_SQL)
            .bind(older_than_seconds)
            .bind(after)
            .bind(page)
            .fetch_all(&mut *conn)
            .await
            .map_err(ReconcileStepError::Sqlx)?;
        let next = if i64::try_from(stale.len()).unwrap_or(i64::MAX) < page {
            None
        } else {
            stale.last().copied()
        };
        let (admitted, route) = admitted_owners(&mut *conn, &stale, options).await?;
        let result = sqlx::query(RECLAIM_ADMITTED_STALE_EMBEDDING_JOBS_SQL)
            .bind(older_than_seconds)
            .bind(admitted)
            .execute(&mut *conn)
            .await
            .map_err(ReconcileStepError::Sqlx)?;
        route.persist_raw(conn).await?;
        return Ok(ReclaimPage {
            reclaimed: result.rows_affected(),
            next,
        });
    };
    // The named Owners' route revision locks and minimums before the reclaim
    // touches a claim, as the enqueue that follows checks them: a pass whose
    // route a model move left behind resets nothing.
    let route = admit_named_owners(&mut *conn, owners, options).await?;
    let owner_ids: Vec<uuid::Uuid> = owners.iter().copied().map(OwnerId::into_inner).collect();
    let result = sqlx::query(RECLAIM_OWNERS_STALE_EMBEDDING_JOBS_SQL)
        .bind(older_than_seconds)
        .bind(owner_ids)
        .bind(options.space.model_id())
        .bind(crate::pgvector::Lane::of(options.space.dim()).width)
        .execute(&mut *conn)
        .await
        .map_err(ReconcileStepError::Sqlx)?;
    route.persist_raw(conn).await?;
    Ok(ReclaimPage {
        reclaimed: result.rows_affected(),
        next: None,
    })
}

/// Of `owners`, under their route revision locks held shared, the ones
/// whose minimum route revision admits the pass's, each settled for a write
/// in the pass's space, and what the pass owes their rows once it wrote.
async fn admitted_owners(
    conn: &mut sqlx::PgConnection,
    owners: &[uuid::Uuid],
    options: EmbeddingReconcileOptions<'_>,
) -> Result<(Vec<uuid::Uuid>, super::route_revision::RouteAdmission), ReconcileStepError> {
    let owners: Vec<OwnerId> = owners.iter().copied().map(OwnerId::new).collect();
    let (admitted, route) = super::route_revision::admitted_owners_tx(
        conn,
        &owners,
        options.route_revision,
        std::slice::from_ref(options.space),
    )
    .await?;
    Ok((
        admitted.into_iter().map(OwnerId::into_inner).collect(),
        route,
    ))
}

/// Take the route revision locks of the Owners a pass names, shared, and
/// refuse when one's minimum does not admit the pass's revision, as a write
/// in the pass's space.
async fn admit_named_owners(
    conn: &mut sqlx::PgConnection,
    owners: &[OwnerId],
    options: EmbeddingReconcileOptions<'_>,
) -> Result<super::route_revision::RouteAdmission, ReconcileStepError> {
    let spaces = std::slice::from_ref(options.space);
    let writes: Vec<super::route_revision::RouteWrite<'_>> = owners
        .iter()
        .map(|owner| (*owner, options.route_revision, spaces))
        .collect();
    Ok(super::route_revision::admit_write_routes_raw_tx(conn, &writes).await?)
}

/// A route admission's database error stays raw, so the settlement sees a
/// `FATAL` lock wait's SQLSTATE and severity.
impl From<super::route_revision::AdmissionError> for ReconcileStepError {
    fn from(err: super::route_revision::AdmissionError) -> Self {
        match err {
            super::route_revision::AdmissionError::Sqlx(err) => Self::Sqlx(err),
            super::route_revision::AdmissionError::Refused(err) => Self::Storage(err),
        }
    }
}

/// What one page of the scan did.
struct ReconcilePage {
    scanned: u64,
    enqueued: u64,
    /// The last head the page read, when the page was full and more may
    /// follow it.
    next: Option<uuid::Uuid>,
}

async fn reconcile_page(
    pool: &mut sqlx::PgConnection,
    options: EmbeddingReconcileOptions<'_>,
    limit: i64,
    after: Option<uuid::Uuid>,
) -> Result<ReconcilePage, ReconcileStepError> {
    let (scope, since) = match options.scope {
        EmbeddingReconcileScope::MissingOnly => ("missing_only", None),
        EmbeddingReconcileScope::IncludeStale => ("include_stale", None),
        EmbeddingReconcileScope::Since(since) => ("since", Some(since)),
    };

    // Route revision locks, after the lease and before the enqueue touches
    // a row: a pass whose route a model move left behind queues nothing for
    // the Owners it names, and a pass over every Owner queues nothing for an
    // Owner whose minimum it does not meet.
    let (enqueue_owners, route) = if let Some(owners) = options.owners {
        (None, admit_named_owners(&mut *pool, owners, options).await?)
    } else {
        let page_owners: Vec<uuid::Uuid> = sqlx::query_scalar(PAGE_OWNERS_SQL)
            .bind(scope)
            .bind(since)
            .bind(after)
            .bind(RECONCILE_PAGE)
            .fetch_all(&mut *pool)
            .await
            .map_err(ReconcileStepError::Sqlx)?;
        let (admitted, route) = admitted_owners(&mut *pool, &page_owners, options).await?;
        (Some(admitted), route)
    };
    let owner_ids: Option<Vec<uuid::Uuid>> = options
        .owners
        .map(|owners| owners.iter().copied().map(OwnerId::into_inner).collect());
    let row: (i64, i64, i64, Option<uuid::Uuid>) = sqlx::query_as(RECONCILE_EMBEDDINGS_SQL)
        .bind(options.space.model_id())
        .bind(limit)
        .bind(scope)
        .bind(since)
        .bind(options.non_embeddable_schemas)
        .bind(crate::pgvector::Lane::of(options.space.dim()).width)
        .bind(owner_ids)
        .bind(after)
        .bind(RECONCILE_PAGE)
        .bind(enqueue_owners)
        .fetch_one(&mut *pool)
        .await
        .map_err(ReconcileStepError::Sqlx)?;
    route.persist_raw(&mut *pool).await?;

    Ok(ReconcilePage {
        scanned: int_to_u64(row.0, "scanned").map_err(ReconcileStepError::Storage)?,
        enqueued: int_to_u64(row.1, "enqueued").map_err(ReconcileStepError::Storage)?,
        next: if int_to_u64(row.2, "examined").map_err(ReconcileStepError::Storage)?
            == u64::try_from(RECONCILE_PAGE).unwrap_or(u64::MAX)
        {
            row.3
        } else {
            None
        },
    })
}

#[cfg(test)]
pub(super) async fn settle_reconcile_tx_for_tests(
    platform: &crate::PgPlatformScope,
    stop: &proxiima_core::storage_ports::ReconcileStop,
) -> Result<bool, StorageError> {
    let conn = platform.acquire_connection().await?;
    let mut tx = ReconcileTx::new(conn);
    sqlx::raw_sql(crate::platform_scope::BEGIN_READ_COMMITTED)
        .execute(tx.conn_mut())
        .await
        .map_err(map_err)?;
    platform.bind_transaction(tx.conn_mut()).await?;
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_jobs (entity_id, model_id, dim, owner_id)
         SELECT t, 'test-model', 768, owner_id FROM proxiima_core.live_memory LIMIT 1",
    )
    .execute(tx.conn_mut())
    .await
    .map_err(map_err)?;
    Ok(matches!(
        settle_reconcile_tx(
            platform,
            tx,
            Some(Ok(())),
            Some(stop),
            DeadlineTimeoutCap::default(),
            |()| false
        )
        .await?,
        ReconcileSettlement::Committed(())
    ))
}

#[cfg(test)]
pub(super) async fn confirm_backend_exited_for_tests(
    platform: &crate::PgPlatformScope,
    pid: i32,
    backend_start: time::OffsetDateTime,
    postmaster_start: time::OffsetDateTime,
    system_identifier: i64,
    timeline_id: i32,
    deadline: Option<tokio::time::Instant>,
) -> bool {
    confirm_backend_exited(
        platform,
        Some(BackendId {
            pid,
            backend_start,
            postmaster_start,
            system_identifier,
            timeline_id,
        }),
        deadline,
    )
    .await
}

#[cfg(test)]
pub(super) async fn apply_transaction_deadline_timeouts_for_tests(
    conn: &mut sqlx::PgConnection,
    cap_ms: i64,
) -> Result<bool, sqlx::Error> {
    let tx_deadline = tokio::time::Instant::now()
        + std::time::Duration::from_millis(u64::try_from(cap_ms.max(1)).unwrap_or(1));
    apply_transaction_deadline_timeouts(conn, cap_ms, tx_deadline)
        .await
        .map(|cap| cap.tx_deadline.is_some())
}

const EMBEDDING_OWNER_PAGE_SQL: &str = "
SELECT owner_id
  FROM proxiima_core.owners
 WHERE ($1::uuid IS NULL OR owner_id > $1)
 ORDER BY owner_id ASC
 LIMIT $2";

/// Up to `limit` Owners after `after`, in `owner_id` order.
///
/// The engine pages every Owner through its embedding router before
/// reconciling, so this reads the Owner registry, not the memory table: an
/// Owner with nothing to embed routes once and reconciles nothing.
///
/// # Errors
///
/// Returns `ConstraintViolation` for negative limits, otherwise maps SQL
/// failures through the shared mapper.
pub(crate) async fn embedding_owner_page(
    pool: &PgPool,
    platform: &crate::PgPlatformScope,
    after: Option<OwnerId>,
    limit: i64,
) -> Result<Vec<OwnerId>, StorageError> {
    let limit = ensure_nonnegative_limit(limit)?;
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut tx = crate::platform_scope::begin_platform_transaction(pool, platform).await?;
    let result = sqlx::query_scalar::<_, uuid::Uuid>(EMBEDDING_OWNER_PAGE_SQL)
        .bind(after.map(OwnerId::into_inner))
        .bind(limit)
        .fetch_all(tx.as_mut())
        .await
        .map_err(map_err)
        .map(|rows| rows.into_iter().map(OwnerId::new).collect());
    crate::owner_scope::finish_transaction(tx, result).await
}

/// [`embedding_owner_page`] under the same deadline- and stop-aware
/// [`ReconcileTx`] lifecycle as startup reconciliation, synchronously detaching
/// the connection if `stop` fires or the deadline expires and reporting
/// [`proxiima_core::OwnerPageUntilOutcome::Unsettled`] whenever PostgreSQL did
/// not confirm abort or rollback of the owner-page transaction.
pub(crate) async fn embedding_owner_page_until(
    _pool: &PgPool,
    platform: &crate::PgPlatformScope,
    after: Option<OwnerId>,
    limit: i64,
    stop: &proxiima_core::storage_ports::ReconcileStop,
) -> Result<proxiima_core::OwnerPageUntilOutcome, StorageError> {
    let limit = ensure_nonnegative_limit(limit)?;
    if limit == 0 {
        return Ok(proxiima_core::OwnerPageUntilOutcome::Settled(Vec::new()));
    }
    if stop.is_stopped() || stop.deadline_expired() {
        return Ok(proxiima_core::OwnerPageUntilOutcome::Stopped);
    }
    let (tx, cap) = match Box::pin(begin_platform_tx_until(platform, Some(stop))).await? {
        BeginTxOutcome::Started(tx, cap) => (tx, cap),
        BeginTxOutcome::Stopped => {
            return Ok(proxiima_core::OwnerPageUntilOutcome::Stopped);
        }
        BeginTxOutcome::Unsettled => {
            return Ok(proxiima_core::OwnerPageUntilOutcome::Unsettled);
        }
    };
    read_owner_page_until(platform, tx, cap, after, limit, stop).await
}

/// Outcome of one stop- and deadline-aware read-only platform transaction.
enum BoundedReadOutcome<T> {
    Settled(T),
    Stopped,
    Unsettled,
}

async fn finish_readonly_reconcile_until<T>(
    platform: &crate::PgPlatformScope,
    tx: ReconcileTx,
    cap: DeadlineTimeoutCap,
    stop: &proxiima_core::storage_ports::ReconcileStop,
    label: &str,
    read_res: Option<Result<T, super::route_revision::AdmissionError>>,
) -> Result<BoundedReadOutcome<T>, StorageError> {
    let deadline = stop.deadline();
    // Read-only maintenance reads never need a write COMMIT: ROLLBACK returns
    // the clean connection to the pool; any unconfirmed abort or rollback
    // reports `Unsettled` so startup reconciliation does not acknowledge
    // quiescence while PostgreSQL may still hold transaction locks.
    match read_res {
        None => {
            tx.discard();
            tracing::warn!(
                "{label} query interrupted before PostgreSQL confirmed abort; \
                 discarded connection and reporting unsettled transaction"
            );
            Ok(BoundedReadOutcome::Unsettled)
        }
        Some(Ok(value)) => {
            if tx.rollback_or_discard(deadline).await {
                if stop.is_stopped() || stop.deadline_expired() {
                    Ok(BoundedReadOutcome::Stopped)
                } else {
                    Ok(BoundedReadOutcome::Settled(value))
                }
            } else {
                tracing::warn!(
                    "{label} rollback was not confirmed by PostgreSQL; \
                     discarded connection and reporting unsettled transaction"
                );
                Ok(BoundedReadOutcome::Unsettled)
            }
        }
        Some(Err(super::route_revision::AdmissionError::Sqlx(err)))
            if cap.is_deadline_timeout(&err) =>
        {
            let backend = tx.backend_id();
            tx.discard();
            if confirm_backend_exited(platform, backend, deadline).await {
                Ok(BoundedReadOutcome::Stopped)
            } else {
                tracing::warn!(
                    error = %err,
                    "{label} deadline timeout received before PostgreSQL backend exit was \
                     confirmed; reporting unsettled transaction"
                );
                Ok(BoundedReadOutcome::Unsettled)
            }
        }
        Some(Err(super::route_revision::AdmissionError::Sqlx(err)))
            if is_pg_session_terminated(&err) =>
        {
            let backend = tx.backend_id();
            tx.discard();
            if confirm_backend_exited(platform, backend, deadline).await {
                Err(map_err(err))
            } else {
                tracing::warn!(
                    error = %err,
                    "{label} fatal PostgreSQL error received before backend exit was \
                     confirmed; reporting unsettled transaction"
                );
                Ok(BoundedReadOutcome::Unsettled)
            }
        }
        Some(Err(err)) => {
            if tx.rollback_or_discard(deadline).await {
                Err(StorageError::from(err))
            } else {
                tracing::warn!(
                    error = %StorageError::from(err),
                    "{label} rollback after error was not confirmed by PostgreSQL; \
                     discarded connection and reporting unsettled transaction"
                );
                Ok(BoundedReadOutcome::Unsettled)
            }
        }
    }
}

async fn read_owner_page_until(
    platform: &crate::PgPlatformScope,
    mut tx: ReconcileTx,
    cap: DeadlineTimeoutCap,
    after: Option<OwnerId>,
    limit: i64,
    stop: &proxiima_core::storage_ports::ReconcileStop,
) -> Result<proxiima_core::OwnerPageUntilOutcome, StorageError> {
    let deadline = stop.deadline();
    let read_res = await_bounded_on_stop(
        Some(stop),
        deadline,
        sqlx::query_scalar::<_, uuid::Uuid>(EMBEDDING_OWNER_PAGE_SQL)
            .bind(after.map(OwnerId::into_inner))
            .bind(limit)
            .fetch_all(tx.conn_mut()),
    )
    .await
    .map(|res| {
        res.map(|rows| rows.into_iter().map(OwnerId::new).collect::<Vec<_>>())
            .map_err(super::route_revision::AdmissionError::Sqlx)
    });
    match finish_readonly_reconcile_until(platform, tx, cap, stop, "owner-page", read_res).await? {
        BoundedReadOutcome::Settled(rows) => {
            Ok(proxiima_core::OwnerPageUntilOutcome::Settled(rows))
        }
        BoundedReadOutcome::Stopped => Ok(proxiima_core::OwnerPageUntilOutcome::Stopped),
        BoundedReadOutcome::Unsettled => Ok(proxiima_core::OwnerPageUntilOutcome::Unsettled),
    }
}

/// [`super::embedding_route_min_revisions`] under the same stop- and
/// deadline-aware [`ReconcileTx`] lifecycle as [`embedding_owner_page_until`].
pub(crate) async fn embedding_route_min_revisions_until(
    _pool: &PgPool,
    platform: &crate::PgPlatformScope,
    owners: &[OwnerId],
    stop: &proxiima_core::storage_ports::ReconcileStop,
) -> Result<proxiima_core::RouteFloorsUntilOutcome, StorageError> {
    if owners.is_empty() {
        return Ok(proxiima_core::RouteFloorsUntilOutcome::Settled(
            std::collections::HashMap::new(),
        ));
    }
    if stop.is_stopped() || stop.deadline_expired() {
        return Ok(proxiima_core::RouteFloorsUntilOutcome::Stopped);
    }
    let (mut tx, cap) = match Box::pin(begin_platform_tx_until(platform, Some(stop))).await? {
        BeginTxOutcome::Started(tx, cap) => (tx, cap),
        BeginTxOutcome::Stopped => {
            return Ok(proxiima_core::RouteFloorsUntilOutcome::Stopped);
        }
        BeginTxOutcome::Unsettled => {
            return Ok(proxiima_core::RouteFloorsUntilOutcome::Unsettled);
        }
    };
    let read_res = await_bounded_on_stop(
        Some(stop),
        stop.deadline(),
        super::route_revision::embedding_route_min_revisions_on_conn(tx.conn_mut(), owners),
    )
    .await;
    match finish_readonly_reconcile_until(platform, tx, cap, stop, "route-floor", read_res).await? {
        BoundedReadOutcome::Settled(floors) => {
            Ok(proxiima_core::RouteFloorsUntilOutcome::Settled(floors))
        }
        BoundedReadOutcome::Stopped => Ok(proxiima_core::RouteFloorsUntilOutcome::Stopped),
        BoundedReadOutcome::Unsettled => Ok(proxiima_core::RouteFloorsUntilOutcome::Unsettled),
    }
}

#[cfg(test)]
pub(super) async fn owner_page_with_pg_timeout_for_tests(
    platform: &crate::PgPlatformScope,
) -> Result<proxiima_core::OwnerPageUntilOutcome, StorageError> {
    let (_stop_tx, stop) = proxiima_core::storage_ports::ReconcileStop::channel();
    let BeginTxOutcome::Started(mut tx, _) = begin_platform_tx_until(platform, Some(&stop)).await?
    else {
        panic!("owner-page transaction must start");
    };
    let pg_budget_ms = 200_u32;
    let tx_deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(u64::from(pg_budget_ms));
    let cap =
        apply_transaction_deadline_timeouts(tx.conn_mut(), i64::from(pg_budget_ms), tx_deadline)
            .await
            .map_err(map_err)?;
    read_owner_page_until(platform, tx, cap, None, 100, &stop).await
}

fn resolve_reconcile_limit(limit: Option<i64>) -> Result<i64, StorageError> {
    match limit {
        Some(limit) => ensure_nonnegative_limit(limit),
        None => Err(StorageError::ConstraintViolation(
            "reconcile limit is required".into(),
        )),
    }
}
