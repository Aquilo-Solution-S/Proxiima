//! Platform-scoped migration transaction that closes to its caller on any
//! refused step (`Proxiima.Migrations.transactionAfter`).

use proxiima_core::StorageError;
use proxiima_core::spiice::SchemaEvolution;
use sqlx::{PgConnection, Postgres, Transaction};

use crate::error::map_err;
use crate::ledger_name::{LedgerRow, MIGRATION_LOCK_KEY, prepare_ledger, read_ledger};
use crate::{MissingMigrationPolicy, PgSidecarRegistryFrozen, VectorStorage};

/// Platform-scoped migration transaction (`Proxiima.Migrations.transactionAfter`,
/// `Proxiima.Migrations.TransactionState`, `Proxiima.Migrations.StepAnswer`).
///
/// Only this module sees the underlying transaction. Every step consumes the
/// session and returns it only when the step ran; any refusal awaits
/// `ROLLBACK` before returning [`PgMigrationRefused`], so no later step or
/// commit can run on a refused transaction
/// (`Proxiima.Migrations.transaction_open_only_past_a_step_that_ran`).
pub struct PgMigrationSession<'c> {
    transaction: Transaction<'c, Postgres>,
}

impl std::fmt::Debug for PgMigrationSession<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgMigrationSession").finish_non_exhaustive()
    }
}

/// A refused step on [`PgMigrationSession`]: the session is consumed and its
/// rollback was awaited (`Proxiima.Migrations.transactionAfter`).
#[derive(Debug)]
#[must_use]
pub struct PgMigrationRefused<E> {
    error: E,
    rollback: Result<(), sqlx::Error>,
}

impl<E> PgMigrationRefused<E> {
    /// Extract the step's error, discarding the rollback result.
    pub fn into_error(self) -> E {
        self.error
    }

    /// Split into the step's error and the awaited rollback outcome.
    pub fn into_parts(self) -> (E, Result<(), sqlx::Error>) {
        (self.error, self.rollback)
    }

    /// Map the step's error while keeping the rollback outcome.
    pub fn map<F>(self, f: impl FnOnce(E) -> F) -> PgMigrationRefused<F> {
        PgMigrationRefused {
            error: f(self.error),
            rollback: self.rollback,
        }
    }
}

impl<'c> PgMigrationSession<'c> {
    /// Open the platform-scoped transaction enclosing a migration attempt.
    /// `SQLx`'s per-file transactions become savepoints; scope and DDL/data
    /// changes commit together.
    ///
    /// # Errors
    ///
    /// Refuses enforcing databases unless the migration connection has
    /// effective ownership of every application table and view and obeys
    /// `FORCE RLS` itself.
    pub async fn begin(connection: &'c mut PgConnection) -> Result<Self, StorageError> {
        let transaction =
            crate::platform_scope::begin_migration_transaction_raw(connection).await?;
        Ok(Self { transaction })
    }

    /// Commit the migration session.
    ///
    /// # Errors
    ///
    /// Propagates the database commit error.
    pub async fn commit(self) -> Result<(), sqlx::Error> {
        self.transaction.commit().await
    }

    /// Roll back the migration session intentionally.
    ///
    /// # Errors
    ///
    /// Propagates the database rollback error.
    pub async fn rollback(self) -> Result<(), sqlx::Error> {
        self.transaction.rollback().await
    }

    /// Close the session on a refusal the caller decided from values it
    /// already holds, awaiting `ROLLBACK` before returning.
    pub async fn refuse<E>(self, error: E) -> PgMigrationRefused<E> {
        PgMigrationRefused {
            error,
            rollback: self.transaction.rollback().await,
        }
    }

    // `Proxiima.Migrations.transactionAfter`,
    // `Proxiima.Migrations.transaction_open_only_past_a_step_that_ran`:
    // the one place an operation's answer decides the session's fate.
    async fn settled<T, E>(self, answer: Result<T, E>) -> Result<(Self, T), PgMigrationRefused<E>> {
        match answer {
            Ok(value) => Ok((self, value)),
            Err(error) => Err(self.refuse(error).await),
        }
    }

    /// Acquire the transaction-scoped migration advisory lock
    /// (`Proxiima.Migrations.lockKey`).
    ///
    /// # Errors
    ///
    /// Rolls back and returns the database error if acquiring the lock fails.
    pub async fn lock(mut self) -> Result<Self, PgMigrationRefused<sqlx::Error>> {
        let answer = sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(MIGRATION_LOCK_KEY)
            .execute(self.transaction.as_mut())
            .await
            .map(|_| ());
        self.settled(answer).await.map(|(session, ())| session)
    }

    /// Read the rows of `ledger`, ascending by version, inside this session.
    ///
    /// # Errors
    ///
    /// Rolls back and returns the database or ledger-spelling error on failure.
    pub async fn ledger_rows(
        mut self,
        ledger: &str,
        may_be_absent: bool,
    ) -> Result<(Self, Vec<LedgerRow>), PgMigrationRefused<sqlx::Error>> {
        let answer = read_ledger(self.transaction.as_mut(), ledger, may_be_absent).await;
        self.settled(answer).await
    }

    /// Prepare a migration ledger inside this session (as a savepoint).
    ///
    /// # Errors
    ///
    /// Rolls back and returns the database or schema-spelling error on failure.
    pub async fn prepare_ledger<S: AsRef<str> + Sync>(
        mut self,
        table_name: &str,
        create_schemas: &[S],
    ) -> Result<Self, PgMigrationRefused<sqlx::Error>> {
        let answer = prepare_ledger(self.transaction.as_mut(), table_name, create_schemas).await;
        self.settled(answer).await.map(|(session, ())| session)
    }

    /// Apply a `SQLx` migrator directly inside this session.
    ///
    /// # Errors
    ///
    /// Rolls back and returns the `SQLx` migration error on failure.
    pub async fn run_migrator(
        mut self,
        migrator: &sqlx::migrate::Migrator,
    ) -> Result<Self, PgMigrationRefused<sqlx::migrate::MigrateError>> {
        let answer = migrator
            .run_direct(None, self.transaction.as_mut(), false)
            .await;
        self.settled(answer).await.map(|(session, ())| session)
    }

    /// Check Follows markers, owner indexes and the owner-policy record inside
    /// this session without changing the database.
    ///
    /// # Errors
    ///
    /// Rolls back and returns the storage error when owner RLS state is
    /// missing, stale or invalid.
    pub async fn ensure_owner_rls(
        mut self,
        registry: &PgSidecarRegistryFrozen,
    ) -> Result<Self, PgMigrationRefused<StorageError>> {
        let answer = registry.ensure_owner_rls(self.transaction.as_mut()).await;
        self.settled(answer).await.map(|(session, ())| session)
    }

    /// Check core ledger compatibility inside this session under `policy`.
    ///
    /// # Errors
    ///
    /// Rolls back and returns the storage error for unsupported ledgers,
    /// untracked schemas, changed checksums or, under `Reject`, unknown
    /// current versions.
    pub async fn ensure_core_ledger_compatible(
        mut self,
        policy: MissingMigrationPolicy,
    ) -> Result<Self, PgMigrationRefused<StorageError>> {
        let answer = crate::ensure_core_ledger_compatible_on_connection_with_policy(
            self.transaction.as_mut(),
            policy,
        )
        .await;
        self.settled(answer).await.map(|(session, ())| session)
    }

    /// Run the core schema inside this session: classify the core ledger, adopt
    /// a store at the previous head into the baseline, apply the core migrations
    /// a store of this kind applies, then its definitions.
    ///
    /// [`Self::begin`] sets the platform scope and checks migration authority
    /// without acquiring the migration advisory lock; a direct caller that needs
    /// serialization rebinds [`Self::lock`] first, as the facade does.
    ///
    /// # Errors
    ///
    /// Rolls back and returns the storage error for incompatible ledgers,
    /// definitions or SQL failures.
    pub async fn run_core_migrations(
        mut self,
        policy: MissingMigrationPolicy,
        vectors: VectorStorage,
    ) -> Result<Self, PgMigrationRefused<StorageError>> {
        let answer = crate::run_core_migrations_in_tx(&mut self.transaction, policy, vectors).await;
        self.settled(answer).await.map(|(session, ())| session)
    }

    /// [`Self::run_core_migrations`] under the migration lock it takes itself.
    /// The session holds the lock until commit.
    ///
    /// This is test support: a deployment migrates through the facade's
    /// migrate step.
    ///
    /// ```compile_fail,E0308
    /// fn migrate(connection: &mut sqlx::PgConnection) {
    ///     let _ = proxiima_storage_pg::PgMigrationSession::run_core_schema(
    ///         connection,
    ///         proxiima_storage_pg::MissingMigrationPolicy::Reject,
    ///         proxiima_storage_pg::VectorStorage::Local,
    ///     );
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// Rolls back and returns the storage error for incompatible ledgers,
    /// definitions or SQL failures.
    #[cfg(any(test, feature = "testkit"))]
    pub async fn run_core_schema(
        self,
        policy: MissingMigrationPolicy,
        vectors: VectorStorage,
    ) -> Result<Self, PgMigrationRefused<StorageError>> {
        let session = self
            .lock()
            .await
            .map_err(|refused| refused.map(crate::error::boot_fault))?;
        session.run_core_migrations(policy, vectors).await
    }

    /// Execute one declared schema evolution step on this session.
    ///
    /// # Errors
    ///
    /// Rolls back and returns [`StorageError::Refused`] with
    /// [`proxiima_core::StorageRule::ReadCommittedRequired`] when the
    /// transaction is not `READ COMMITTED`, [`StorageError::Retryable`] when a
    /// source lock is held (so the caller may begin a fresh session after
    /// backoff), or another storage error when the typed migration cannot be
    /// applied.
    pub async fn run_schema_evolution(
        mut self,
        registry: &PgSidecarRegistryFrozen,
        declaration: &SchemaEvolution,
    ) -> Result<Self, PgMigrationRefused<StorageError>> {
        let answer = registry
            .run_schema_evolution_in_tx(&mut self.transaction, declaration)
            .await;
        self.settled(answer).await.map(|(session, ())| session)
    }

    /// Flush completed-step data constraints while retaining the authority
    /// permits and deferred mode needed by the next migration step.
    ///
    /// # Errors
    ///
    /// Rolls back and returns the storage error when a deferred data
    /// constraint cannot be validated or restored.
    pub async fn checkpoint_schema_evolution(
        mut self,
        registry: &PgSidecarRegistryFrozen,
    ) -> Result<Self, PgMigrationRefused<StorageError>> {
        let answer = registry
            .checkpoint_schema_evolution_in_tx(&mut self.transaction)
            .await;
        self.settled(answer).await.map(|(session, ())| session)
    }

    /// Verify the complete mapping closure before activating any target, then
    /// ask the attached goal-head port about every Goal head the evolutions
    /// moved and run the rows it answers on this session
    /// ([`PgSidecarRegistryFrozen::with_goal_heads`]).
    ///
    /// ```no_run
    /// use proxiima_storage_pg::{PgMigrationSession, PgSidecarRegistryFrozen};
    /// async fn finish(mut session: PgMigrationSession<'_>, registry: &PgSidecarRegistryFrozen) {
    ///     let Ok(session) = session.finish_schema_evolutions(registry).await else { return };
    ///     session.commit().await.expect("commit");
    /// }
    /// ```
    ///
    /// A refused step consumes the session, so ignoring the refusal and
    /// committing does not compile:
    ///
    /// ```compile_fail,E0382
    /// use proxiima_storage_pg::{PgMigrationSession, PgSidecarRegistryFrozen};
    /// async fn finish(mut session: PgMigrationSession<'_>, registry: &PgSidecarRegistryFrozen) {
    ///     let _ = session.finish_schema_evolutions(registry).await;
    ///     session.commit().await.expect("commit");
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// Rolls back and returns the storage error when the mapping closure or
    /// activation state is invalid,
    /// [`proxiima_core::StorageRule::GoalHeadRefused`] when the port refuses
    /// the moves, or the store's error when the port's rows cannot be inserted.
    pub async fn finish_schema_evolutions(
        mut self,
        registry: &PgSidecarRegistryFrozen,
    ) -> Result<Self, PgMigrationRefused<StorageError>> {
        let answer = registry
            .finish_schema_evolutions_in_tx(&mut self.transaction)
            .await;
        self.settled(answer).await.map(|(session, ())| session)
    }

    /// Synchronize sidecars whose owner follows memory in this session.
    ///
    /// # Errors
    ///
    /// Rolls back and returns the storage error on database failure.
    pub async fn sync_owner_follows(
        mut self,
        registry: &PgSidecarRegistryFrozen,
    ) -> Result<Self, PgMigrationRefused<StorageError>> {
        let answer = registry
            .sync_owner_follows_in_tx(&mut self.transaction)
            .await;
        self.settled(answer).await.map(|(session, ())| session)
    }

    /// Reinstall the generated owner policies of every recorded table in this
    /// session, as the last step of a migration run.
    ///
    /// # Errors
    ///
    /// Rolls back and returns the storage error on database failure.
    pub async fn reinstall_owner_rls(
        mut self,
        registry: &PgSidecarRegistryFrozen,
    ) -> Result<Self, PgMigrationRefused<StorageError>> {
        let answer = registry
            .reinstall_owner_rls_in_tx(&mut self.transaction)
            .await;
        self.settled(answer).await.map(|(session, ())| session)
    }

    /// Install generated spiice candidate functions in this session.
    ///
    /// # Errors
    ///
    /// Rolls back and returns the storage error on unexpected signatures or
    /// catalog/installation failures.
    pub async fn apply_search_definitions(
        mut self,
        registry: &PgSidecarRegistryFrozen,
    ) -> Result<Self, PgMigrationRefused<StorageError>> {
        let answer = registry
            .apply_search_definitions_in_tx(&mut self.transaction)
            .await;
        self.settled(answer).await.map(|(session, ())| session)
    }

    /// Read a procedure's source inside this session, for rollback tests.
    ///
    /// # Errors
    ///
    /// Rolls back and returns the database error on failure.
    #[cfg(any(test, feature = "testkit"))]
    pub async fn procedure_body_for_tests(
        mut self,
        signature: &str,
    ) -> Result<(Self, String), PgMigrationRefused<sqlx::Error>> {
        let answer =
            sqlx::query_scalar("SELECT p.prosrc FROM pg_proc p WHERE p.oid = to_regprocedure($1)")
                .bind(signature)
                .fetch_one(self.transaction.as_mut())
                .await;
        self.settled(answer).await
    }

    #[cfg(any(test, feature = "testkit"))]
    pub(crate) async fn ensure_core_schema_current_step(
        mut self,
        policy: MissingMigrationPolicy,
        vectors: VectorStorage,
    ) -> Result<Self, PgMigrationRefused<StorageError>> {
        let answer =
            crate::ensure_core_schema_current_in_tx(&mut self.transaction, policy, vectors).await;
        self.settled(answer).await.map(|(session, ())| session)
    }

    pub(crate) async fn initialize_store_number(
        mut self,
        store_number: u16,
    ) -> Result<Self, PgMigrationRefused<StorageError>> {
        let answer = async {
            // `Proxiima.Identity.storeNumberLifecycle`.
            sqlx::query(
                "INSERT INTO proxiima_core.store_identity (singleton, store_number) VALUES (true, $1) ON CONFLICT (singleton) DO NOTHING",
            )
            .bind(i32::from(store_number))
            .execute(self.transaction.as_mut())
            .await
            .map_err(map_err)?;
            let persisted = sqlx::query_scalar(
                "SELECT store_number FROM proxiima_core.store_identity WHERE singleton",
            )
            .fetch_optional(self.transaction.as_mut())
            .await
            .map_err(map_err)?;
            crate::validate_store_number(persisted, store_number)
        }
        .await;
        self.settled(answer).await.map(|(session, ())| session)
    }
}
