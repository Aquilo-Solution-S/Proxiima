//! Store-wide maintenance singletons held as a lease row, not a session lock.
//!
//! A maintenance pass (the object-purge drain and upload sweep, the embedding
//! maintenance commands) takes one live lease per family on the database.
//! Storage maintenance deletes objects with no database transaction open
//! (#482), so no transaction-scoped lock can span it. A session advisory lock
//! did, on a connection detached from the pool; behind a transaction-mode
//! pooler such a lock stays on a shared server connection and is granted again
//! to whichever client reuses it.
//!
//! The lease is a row of `proxiima_core.maintenance_lease` written in short
//! platform transactions: taken when missing or expired, renewed by its holder
//! while the pass runs, and deleted when the pass ends. A holder that dies
//! stops renewing, and its lease expires after [`MAINTENANCE_LEASE_TTL`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use proxiima_core::StorageError;
use uuid::Uuid;

use crate::PgPlatformScope;
use crate::error::map_err;

/// How long a lease outlives its last renewal.
pub(crate) const MAINTENANCE_LEASE_TTL: Duration = Duration::from_secs(proxiima_core::ledger!(
    Proxiima.Operations.maintenanceLeaseSeconds
));

const RENEW_EVERY: Duration = Duration::from_secs(proxiima_core::ledger!(
    Proxiima.Operations.maintenanceRenewSeconds
));

/// Maintenance families take independent leases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeaseName {
    Storage,
    Embedding,
}

impl LeaseName {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Storage => "storage",
            Self::Embedding => "embedding",
        }
    }
}

/// A held lease. Renewed in the background while held; released by
/// [`Self::release`] or, best effort, on drop. Expiry is the backstop.
pub(crate) struct MaintenanceLease {
    platform: PgPlatformScope,
    name: LeaseName,
    holder: Uuid,
    ttl: Duration,
    lost: Arc<AtomicBool>,
    renewer: Option<tokio::task::JoinHandle<()>>,
    released: bool,
}

impl MaintenanceLease {
    /// Take `name` if no live lease holds it.
    pub(crate) async fn try_acquire(
        platform: &PgPlatformScope,
        name: LeaseName,
    ) -> Result<Option<Self>, StorageError> {
        Self::try_acquire_with_timing(platform, name, MAINTENANCE_LEASE_TTL, RENEW_EVERY).await
    }

    async fn try_acquire_with_timing(
        platform: &PgPlatformScope,
        name: LeaseName,
        ttl: Duration,
        renew_every: Duration,
    ) -> Result<Option<Self>, StorageError> {
        let holder = Uuid::now_v7();
        let mut tx = platform.begin().await?;
        // Cap `lock_timeout` locally before probing the table so neither a
        // table-level lock (`ACCESS EXCLUSIVE`, `SHARE`), nor a concurrent
        // uncommitted `INSERT` stalls acquisition, while preserving any
        // tighter positive session `lock_timeout`.
        let _ = cap_lock_timeout_in_tx(tx.as_mut(), ACQUIRE_LOCK_TIMEOUT_MS).await?;
        // `Proxiima.Operations.acquireLease`
        // Probe and lock an existing row with `FOR UPDATE NOWAIT` so a
        // competing pass skips immediately (`Ok(None)`) whenever an active
        // maintenance transaction holds the lease row lock instead of waiting
        // behind a slow reconcile or orphan sweep. When an unlocked row is
        // expired, refresh `expires_at` under the acquired row lock so a
        // takeover never commits a stale timestamp.
        let existing = sqlx::query_scalar::<_, bool>(
            "SELECT expires_at < clock_timestamp()
               FROM proxiima_core.maintenance_lease
              WHERE name = $1
                FOR UPDATE NOWAIT",
        )
        .bind(name.as_str())
        .fetch_optional(&mut *tx)
        .await;
        let acquired = match existing {
            Ok(Some(true)) => {
                match sqlx::query(
                    "UPDATE proxiima_core.maintenance_lease
                        SET holder = $2,
                            expires_at = clock_timestamp() + make_interval(secs => $3)
                      WHERE name = $1",
                )
                .bind(name.as_str())
                .bind(holder)
                .bind(ttl.as_secs_f64())
                .execute(&mut *tx)
                .await
                {
                    Ok(done) => done.rows_affected() == 1,
                    Err(err) if is_lock_not_available(&err) => {
                        let _ = tx.rollback().await;
                        return Ok(None);
                    }
                    Err(err) => return Err(map_err(err)),
                }
            }
            Ok(Some(false)) => false,
            Ok(None) => {
                match sqlx::query_scalar::<_, Uuid>(
                    "INSERT INTO proxiima_core.maintenance_lease (name, holder, expires_at)
                          VALUES ($1, $2, clock_timestamp() + make_interval(secs => $3))
                     ON CONFLICT (name) DO NOTHING
                       RETURNING holder",
                )
                .bind(name.as_str())
                .bind(holder)
                .bind(ttl.as_secs_f64())
                .fetch_optional(&mut *tx)
                .await
                {
                    Ok(inserted) => inserted == Some(holder),
                    Err(err) if is_lock_not_available(&err) => {
                        let _ = tx.rollback().await;
                        return Ok(None);
                    }
                    Err(err) => return Err(map_err(err)),
                }
            }
            Err(err) if is_lock_not_available(&err) => {
                let _ = tx.rollback().await;
                return Ok(None);
            }
            Err(err) => return Err(map_err(err)),
        };
        if !acquired {
            let _ = tx.rollback().await;
            return Ok(None);
        }
        tx.commit().await.map_err(map_err)?;
        let lost = Arc::new(AtomicBool::new(false));
        let renewer = tokio::spawn(renew_until_lost(
            platform.clone(),
            name,
            holder,
            ttl,
            renew_every,
            lost.clone(),
        ));
        Ok(Some(Self {
            platform: platform.clone(),
            name,
            holder,
            ttl,
            lost,
            renewer: Some(renewer),
            released: false,
        }))
    }

    fn lost_error(&self) -> StorageError {
        StorageError::Unavailable(format!(
            "the {} maintenance lease expired and another pass may hold it",
            self.name.as_str()
        ))
    }

    /// Extend the lease now.
    ///
    /// # Errors
    ///
    /// [`StorageError::Unavailable`] when the lease is no longer this
    /// holder's: it expired and another process took it, or it was released.
    /// A pass that loses its lease stops at its next renewal check.
    pub(crate) async fn renew(&self) -> Result<(), StorageError> {
        if self.lost.load(Ordering::Acquire)
            || !renew(&self.platform, self.name, self.holder, self.ttl).await?
        {
            self.lost.store(true, Ordering::Release);
            return Err(self.lost_error());
        }
        Ok(())
    }

    /// Verify and extend the lease inside an open platform transaction so no
    /// other pass can take ownership while this write transaction is in flight.
    ///
    /// Bounds lock contention on the lease row via a temporary transaction-local
    /// `lock_timeout` cap (preserving any tighter caller setting and restoring
    /// the original setting before returning) so an external lock on the lease
    /// row or table cannot stall a maintenance pass indefinitely.
    ///
    /// # Errors
    ///
    /// [`StorageError::Unavailable`] when the lease expired, moved to another
    /// holder, or could not be locked within the lease-fence lock budget.
    pub(crate) async fn assert_held_in_tx(
        &self,
        conn: &mut sqlx::PgConnection,
    ) -> Result<(), StorageError> {
        if self.lost.load(Ordering::Acquire) {
            return Err(self.lost_error());
        }
        let previous_timeout = cap_lock_timeout_in_tx(&mut *conn, FENCE_LOCK_TIMEOUT_MS).await?;
        let held = match renew_on_connection_raw(&mut *conn, self.name, self.holder, self.ttl).await
        {
            Ok(held) => held,
            Err(err) if is_lock_not_available(&err) => {
                return Err(StorageError::Unavailable(format!(
                    "the {} maintenance lease could not be locked within {FENCE_LOCK_TIMEOUT_MS}ms",
                    self.name.as_str()
                )));
            }
            Err(err) => return Err(map_err(err)),
        };
        restore_lock_timeout_in_tx(&mut *conn, &previous_timeout).await?;
        if !held {
            self.lost.store(true, Ordering::Release);
            return Err(self.lost_error());
        }
        Ok(())
    }

    /// Refresh the expiry of a lease row already locked in `conn` by
    /// [`Self::assert_held_in_tx`] right before committing. Because the open
    /// transaction holds the row lock across a slow work step (blocking the
    /// background renewer), refreshing `expires_at` before releasing the lock
    /// prevents the transaction from committing an already-expired timestamp.
    ///
    /// # Errors
    ///
    /// [`StorageError::Unavailable`] if the row is no longer held by `self`.
    pub(crate) async fn extend_locked_in_tx(
        &self,
        conn: &mut sqlx::PgConnection,
    ) -> Result<(), StorageError> {
        let refreshed = sqlx::query(
            "UPDATE proxiima_core.maintenance_lease
                SET expires_at = clock_timestamp() + make_interval(secs => $3)
              WHERE name = $1 AND holder = $2",
        )
        .bind(self.name.as_str())
        .bind(self.holder)
        .bind(self.ttl.as_secs_f64())
        .execute(conn)
        .await
        .map_err(map_err)?
        .rows_affected()
            == 1;
        if !refreshed {
            self.lost.store(true, Ordering::Release);
            return Err(self.lost_error());
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn try_acquire_with_timing_for_tests(
        platform: &PgPlatformScope,
        name: LeaseName,
        ttl: Duration,
        renew_every: Duration,
    ) -> Result<Option<Self>, StorageError> {
        Self::try_acquire_with_timing(platform, name, ttl, renew_every).await
    }

    /// Delete the lease so the next pass need not wait for it to expire.
    pub(crate) async fn release(mut self) -> Result<(), StorageError> {
        self.released = true;
        if let Some(renewer) = self.renewer.take() {
            renewer.abort();
        }
        release(&self.platform, self.name, self.holder).await
    }
}

impl Drop for MaintenanceLease {
    fn drop(&mut self) {
        if let Some(renewer) = self.renewer.take() {
            renewer.abort();
        }
        if self.released {
            return;
        }
        // Best effort: an async delete cannot run in Drop. Without a runtime
        // (or if the delete fails) the lease simply expires.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let platform = self.platform.clone();
            let (name, holder) = (self.name, self.holder);
            runtime.spawn(async move {
                if let Err(error) = release(&platform, name, holder).await {
                    tracing::debug!(
                        lease = name.as_str(),
                        %error,
                        "maintenance lease release failed; it expires instead"
                    );
                }
            });
        }
    }
}

const ACQUIRE_LOCK_TIMEOUT_MS: i64 = 50;
const FENCE_LOCK_TIMEOUT_MS: i64 = 200;

fn is_lock_not_available(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("55P03"))
}

/// Cap `lock_timeout` locally for the current transaction at `cap_ms`,
/// preserving any tighter positive setting, and return the previous value so
/// callers that keep using the transaction can restore it.
async fn cap_lock_timeout_in_tx(
    conn: &mut sqlx::PgConnection,
    cap_ms: i64,
) -> Result<String, StorageError> {
    let (previous, _applied): (String, String) = sqlx::query_as(
        "SELECT current_setting('lock_timeout'),
                set_config(
                    'lock_timeout',
                    (CASE
                        WHEN s.setting::bigint <= 0 OR s.setting::bigint > $1 THEN $1::text
                        ELSE s.setting
                     END) || 'ms',
                    true
                )
           FROM pg_catalog.pg_settings s
          WHERE s.name = 'lock_timeout'",
    )
    .bind(cap_ms)
    .fetch_one(conn)
    .await
    .map_err(map_err)?;
    Ok(previous)
}

async fn restore_lock_timeout_in_tx(
    conn: &mut sqlx::PgConnection,
    previous: &str,
) -> Result<(), StorageError> {
    sqlx::query("SELECT set_config('lock_timeout', $1, true)")
        .bind(previous)
        .execute(conn)
        .await
        .map_err(map_err)?;
    Ok(())
}

async fn renew_on_connection_raw(
    conn: &mut sqlx::PgConnection,
    name: LeaseName,
    holder: Uuid,
    ttl: Duration,
) -> Result<bool, sqlx::Error> {
    // `Proxiima.Operations.renewLease`
    // Lock the lease row by identity before checking `expires_at`. Under
    // PostgreSQL READ COMMITTED, filtering on `expires_at >= clock_timestamp()`
    // inside `UPDATE` would skip a row whose last committed expiry has passed
    // without waiting for an in-flight reconcile transaction that still holds
    // the row lock and will refresh `expires_at` before committing.
    let locked: Option<i32> = sqlx::query_scalar(
        "SELECT 1
           FROM proxiima_core.maintenance_lease
          WHERE name = $1 AND holder = $2
            FOR UPDATE",
    )
    .bind(name.as_str())
    .bind(holder)
    .fetch_optional(&mut *conn)
    .await?;
    if locked.is_none() {
        return Ok(false);
    }
    let renewed = sqlx::query(
        "UPDATE proxiima_core.maintenance_lease
            SET expires_at = clock_timestamp() + make_interval(secs => $3)
          WHERE name = $1 AND holder = $2 AND expires_at >= clock_timestamp()",
    )
    .bind(name.as_str())
    .bind(holder)
    .bind(ttl.as_secs_f64())
    .execute(conn)
    .await?
    .rows_affected()
        == 1;
    Ok(renewed)
}

async fn renew_on_connection(
    conn: &mut sqlx::PgConnection,
    name: LeaseName,
    holder: Uuid,
    ttl: Duration,
) -> Result<bool, StorageError> {
    renew_on_connection_raw(conn, name, holder, ttl)
        .await
        .map_err(map_err)
}

async fn renew(
    platform: &PgPlatformScope,
    name: LeaseName,
    holder: Uuid,
    ttl: Duration,
) -> Result<bool, StorageError> {
    let mut tx = platform.begin().await?;
    let renewed = renew_on_connection(tx.as_mut(), name, holder, ttl).await?;
    tx.commit().await.map_err(map_err)?;
    Ok(renewed)
}

async fn release(
    platform: &PgPlatformScope,
    name: LeaseName,
    holder: Uuid,
) -> Result<(), StorageError> {
    let mut tx = platform.begin().await?;
    // `Proxiima.Operations.releaseLease`
    sqlx::query("DELETE FROM proxiima_core.maintenance_lease WHERE name = $1 AND holder = $2")
        .bind(name.as_str())
        .bind(holder)
        .execute(&mut *tx)
        .await
        .map_err(map_err)?;
    tx.commit().await.map_err(map_err)
}

/// Renew every `every` until a renewal finds the lease gone. A failed
/// renewal attempt (the database unreachable) is retried at the next tick;
/// if the lease expires meanwhile, the next renewal reports it lost.
async fn renew_until_lost(
    platform: PgPlatformScope,
    name: LeaseName,
    holder: Uuid,
    ttl: Duration,
    every: Duration,
    lost: Arc<AtomicBool>,
) {
    loop {
        tokio::time::sleep(every).await;
        match renew(&platform, name, holder, ttl).await {
            Ok(true) => {}
            Ok(false) => {
                lost.store(true, Ordering::Release);
                tracing::warn!(
                    lease = name.as_str(),
                    "maintenance lease expired before renewal; the pass stops at its next check"
                );
                return;
            }
            Err(error) => {
                tracing::warn!(lease = name.as_str(), %error, "maintenance lease renewal failed");
            }
        }
    }
}
