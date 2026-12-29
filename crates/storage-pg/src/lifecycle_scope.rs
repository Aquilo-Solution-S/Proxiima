//! Lifecycle scope is for forget, restore, erase, transfer, export and replay, and the type is crate-private so no host or spiice can construct it.
//!
//! Only this module sets lifecycle scope for a statement of this crate, and its callers finish it even on logical refusal. `proxiima_core.visible_entries` sets it for its own read alone.

use proxiima_core::{OwnerScope, SqlText, StorageError};
use sqlx::{PgConnection, PgPool};

use crate::error::map_err;
use crate::read_transaction::ReadTransaction;

const ENTER: &str = "SELECT set_config('app.proxiima_lifecycle', 'on', true)";

/// Proof that a transaction was opened in the lifecycle scope.
///
/// The scope ends only through [`Self::finish`], which every caller runs on
/// the success and the error path alike: a verb that fails after entering
/// (a lost race, a kind mismatch, an absent id) is not a SQL error, so the
/// transaction stays usable and would otherwise keep seeing forgotten rows.
#[derive(Debug)]
#[must_use = "end the lifecycle scope with `finish` on every path"]
pub(crate) struct PgLifecycleScope {
    _sealed: (),
}

impl PgLifecycleScope {
    /// Begin an owner transaction that also sees forgotten memories. The
    /// verbs enter the scope inside a transaction they already hold; only
    /// the scope's own tests open one this way.
    ///
    /// # Errors
    ///
    /// Everything [`crate::begin_owner_transaction`] refuses, and database
    /// errors setting the scope.
    #[cfg(test)]
    pub(crate) async fn begin(
        pool: &sqlx::PgPool,
        scope: &proxiima_core::OwnerScope,
    ) -> Result<(Self, sqlx::Transaction<'static, sqlx::Postgres>), StorageError> {
        let mut transaction = crate::owner_scope::begin_owner_transaction(pool, scope).await?;
        let lifecycle = Self::enter(&mut transaction).await?;
        Ok((lifecycle, transaction))
    }

    /// Widen a transaction already bound to owner scope. The setting is
    /// transaction-local: commit and rollback remove it.
    pub(crate) async fn enter(connection: &mut PgConnection) -> Result<Self, StorageError> {
        sqlx::query(ENTER)
            .execute(connection)
            .await
            .map_err(map_err)?;
        Ok(Self { _sealed: () })
    }

    /// [`Self::enter`], after waiting in the same call for the transaction's
    /// advisory lock `key`: the scoped statements see what its last holder
    /// committed.
    pub(crate) async fn enter_locked(
        connection: &mut PgConnection,
        key: i64,
    ) -> Result<Self, StorageError> {
        sqlx::query(
            "SELECT set_config('app.proxiima_lifecycle', 'on', true)
               FROM pg_advisory_xact_lock($1)",
        )
        .bind(key)
        .execute(connection)
        .await
        .map_err(map_err)?;
        Ok(Self { _sealed: () })
    }

    /// Narrow the transaction back to owner reads that hide forgotten
    /// memories, whatever `result` the scoped work produced, and return that
    /// result. The work's own error wins over a failure to narrow: after a
    /// SQL error the transaction is aborted and the reset cannot run, but no
    /// later statement can either.
    pub(crate) async fn finish<T>(
        self,
        connection: &mut PgConnection,
        result: Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let left = self.leave(connection).await;
        let value = result?;
        left?;
        Ok(value)
    }

    async fn leave(self, connection: &mut PgConnection) -> Result<(), StorageError> {
        sqlx::query("SELECT set_config('app.proxiima_lifecycle', 'off', true)")
            .execute(connection)
            .await
            .map_err(map_err)?;
        Ok(())
    }
}

/// A read in the lifecycle scope from its first statement until it is dropped.
/// A statement of it that wants live memories alone names `live_memory`.
pub(crate) struct LifecycleRead {
    read: ReadTransaction,
    lifecycle: PgLifecycleScope,
}

impl LifecycleRead {
    /// Begin a read under `scope`, in one round trip.
    ///
    /// # Errors
    ///
    /// As [`crate::owner_scope::begin_owner_read`].
    pub(crate) async fn begin(
        pool: &PgPool,
        scope: Option<&OwnerScope>,
    ) -> Result<Self, StorageError> {
        let scope = crate::owner_scope::require_owner_scope(scope)?;
        let mut enter = SqlText::new("; ");
        enter.push(ENTER);
        Ok(Self {
            read: crate::owner_scope::begin_owner_read_with(pool, scope, &enter).await?,
            lifecycle: PgLifecycleScope { _sealed: () },
        })
    }

    /// [`Self::begin`] for statements that must see one state of the store.
    ///
    /// # Errors
    ///
    /// As [`crate::owner_scope::begin_owner_read_snapshot`].
    pub(crate) async fn begin_snapshot(
        pool: &PgPool,
        scope: &OwnerScope,
    ) -> Result<Self, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read_snapshot(pool, Some(scope)).await?;
        let lifecycle = PgLifecycleScope::enter(&mut read).await?;
        Ok(Self { read, lifecycle })
    }

    /// The connection, and the proof a statement about forgotten memories
    /// asks for.
    pub(crate) fn parts(&mut self) -> (&mut PgConnection, &PgLifecycleScope) {
        (&mut self.read, &self.lifecycle)
    }
}

#[cfg(test)]
#[path = "lifecycle_scope_pg_tests.rs"]
mod tests;
