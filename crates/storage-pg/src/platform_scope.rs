//! Boot-bound authority for the explicit platform RLS policy.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use proxiima_core::StorageError;
use sqlx::{PgPool, Postgres, Transaction};

use crate::error::map_err;

/// Default bound on the export/erase fence wait, matching the erase body's
/// own wait for that fence.
pub(crate) const EXPORT_ERASE_FENCE_LOCK_TIMEOUT: Duration = Duration::from_secs(
    proxiima_core::ledger!(Proxiima.ErasureExport.fenceWaitSeconds),
);

/// A validated platform connection pool. Request handlers cannot promote an
/// owner witness into this capability: its constructor checks database identity
/// and ownership using the supplied platform credentials.
#[derive(Clone)]
pub struct PgPlatformScope {
    pool: PgPool,
    database_oid: i64,
    role_oid: i64,
    schemas: std::sync::Arc<[String]>,
    fence_lock_timeout_ms: Arc<AtomicU64>,
}

impl std::fmt::Debug for PgPlatformScope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PgPlatformScope")
            .field("database_oid", &self.database_oid)
            .field("role_oid", &self.role_oid)
            .field("schemas", &self.schemas)
            .finish_non_exhaustive()
    }
}

impl PgPlatformScope {
    /// Construct a lazy authority for facade composition tests that never
    /// execute a platform query.
    ///
    /// # Panics
    ///
    /// Panics only if the fixed test URL is rejected by `SQLx`'s URL parser.
    #[cfg(feature = "testkit")]
    #[must_use]
    pub fn for_tests() -> Self {
        Self {
            pool: PgPool::connect_lazy("postgres://invalid/proxiima")
                .expect("test platform pool URL is syntactically valid"),
            database_oid: 0,
            role_oid: 0,
            schemas: std::sync::Arc::from([String::from("proxiima_core")]),
            fence_lock_timeout_ms: Arc::new(AtomicU64::new(millis(
                EXPORT_ERASE_FENCE_LOCK_TIMEOUT,
            ))),
        }
    }

    /// Validate the platform pool after migrations, before admitting runtime
    /// traffic or starting maintenance. `schemas` comes from host composition.
    ///
    /// # Errors
    ///
    /// Refuses a session that does not run as the pool's login, one that can
    /// SET to a superuser or BYPASSRLS role, empty or missing schemas, and
    /// roles that do not own every table and view in the platform scope, and
    /// unsafe views, definers, materialized views or foreign tables.
    pub async fn new(pool: PgPool, schemas: &[&str]) -> Result<Self, StorageError> {
        if schemas.is_empty() || schemas.iter().any(|schema| schema.is_empty()) {
            return Err(refused("platform schema inventory is empty"));
        }
        // One held connection for every check: acquiring per statement
        // grows the pool during validation (see `assert_runtime_rls_on`).
        let mut conn = pool.acquire().await.map_err(map_err)?;
        crate::rls_guard::assert_session_is_login(
            &mut conn,
            &crate::rls_guard::PoolLogin::of(&pool),
        )
        .await?;
        // The session can SET to its login, its active role and every role
        // they reach by SET, so none of them may be privileged.
        let (database_oid, role_oid, privileged): (i64, i64, bool) = sqlx::query_as(
            "SELECT d.oid::bigint, r.oid::bigint,
                    EXISTS (SELECT 1 FROM pg_catalog.pg_roles AS target
                             WHERE (target.rolsuper OR target.rolbypassrls)
                               AND (pg_catalog.pg_has_role(session_user, target.oid, 'SET')
                                    OR pg_catalog.pg_has_role(current_user, target.oid, 'SET')))
                   FROM pg_catalog.pg_database d CROSS JOIN pg_catalog.pg_roles r
                  WHERE d.datname = current_database() AND r.rolname = current_user",
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(map_err)?;
        if privileged {
            return Err(refused(
                "platform data role must obey FORCE ROW LEVEL SECURITY",
            ));
        }
        crate::rls_guard::assert_platform_catalog(&mut conn, schemas, true).await?;
        drop(conn);
        Ok(Self {
            pool,
            database_oid,
            role_oid,
            schemas: schemas.iter().map(|schema| (*schema).to_owned()).collect(),
            fence_lock_timeout_ms: Arc::new(AtomicU64::new(millis(
                EXPORT_ERASE_FENCE_LOCK_TIMEOUT,
            ))),
        })
    }

    /// How long an export or bulk erase waits for the export/erase fence.
    pub(crate) fn fence_lock_timeout(&self) -> Duration {
        Duration::from_millis(self.fence_lock_timeout_ms.load(Ordering::Relaxed))
    }

    /// Bound the fence wait for a test that must observe the timeout without
    /// sitting out the shipped five seconds. Clones share the bound.
    #[cfg(any(test, feature = "testkit"))]
    pub fn set_fence_lock_timeout(&self, timeout: Duration) {
        self.fence_lock_timeout_ms
            .store(millis(timeout), Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) async fn with_single_connection_for_tests(&self) -> Self {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(2))
            .connect_with((*self.pool.connect_options()).clone())
            .await
            .expect("test single-connection platform pool");
        Self {
            pool,
            database_oid: self.database_oid,
            role_oid: self.role_oid,
            schemas: Arc::clone(&self.schemas),
            fence_lock_timeout_ms: Arc::clone(&self.fence_lock_timeout_ms),
        }
    }

    /// Union composed schemas with stored spiice surfaces for runtime
    /// checks, and the persisted store number, read in one platform
    /// transaction so a boot takes one platform connection for both.
    pub(crate) async fn boot_catalog(&self) -> Result<(Vec<String>, Option<i32>), StorageError> {
        let mut transaction = self.begin().await?;
        let mut schemas = self.schemas.to_vec();
        let registered: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT split_part(table_name, '.', 1)
               FROM proxiima_core.spiice_surface",
        )
        .fetch_all(&mut *transaction)
        .await
        .map_err(map_err)?;
        let store_number: Option<i32> = sqlx::query_scalar(
            "SELECT store_number FROM proxiima_core.store_identity WHERE singleton",
        )
        .fetch_optional(&mut *transaction)
        .await
        .map_err(map_err)?;
        transaction.commit().await.map_err(map_err)?;
        schemas.extend(registered);
        schemas.sort();
        schemas.dedup();
        Ok((schemas, store_number))
    }

    /// Acquire one idle connection from the validated platform pool without
    /// opening a transaction yet, so callers with strict cancellation budgets
    /// can interrupt acquisition cleanly and detach the connection if any
    /// subsequent transaction step becomes uncertain.
    pub(crate) async fn acquire_connection(
        &self,
    ) -> Result<sqlx::pool::PoolConnection<Postgres>, StorageError> {
        self.pool.acquire().await.map_err(map_err)
    }

    /// Begin host SQL under the platform role and its explicit policy.
    ///
    /// This transaction is for the host's own adapters, including tables owned
    /// by the platform role. The host keeps it out of spiices and tools. No
    /// implicit RLS bypass is used.
    ///
    /// # Errors
    ///
    /// Refuses a pooled connection whose database or effective role changed
    /// since construction, or whose role acquired superuser/BYPASSRLS.
    pub async fn begin(&self) -> Result<Transaction<'static, Postgres>, StorageError> {
        let mut transaction = self
            .pool
            .begin_with(BEGIN_READ_COMMITTED)
            .await
            .map_err(map_err)?;
        self.bind_transaction(&mut transaction).await?;
        Ok(transaction)
    }

    /// Borrow the host's transaction for protected authority reads and its
    /// declared membership edits, including before authenticating an owner.
    ///
    /// Declare all groups, people and registered-owner targets the operation
    /// needs before acquiring host revision/claim mutation locks. Existing
    /// tree, owner-kind and person-projection fences remain on this actual
    /// transaction through commit or rollback. Reads see earlier own writes.
    /// The caller owns transaction completion and whole-transaction retry.
    ///
    /// # Errors
    ///
    /// Refuses a database/effective role that differs from this boot-validated
    /// capability, fixed-snapshot isolation, unknown registered owners/groups,
    /// and group-registered person targets. A footprint changed while waiting
    /// returns [`StorageError::Retryable`]. Roll back the whole transaction on
    /// failure; no partially fenced session is returned.
    pub async fn authority_on<'session, 'connection>(
        &self,
        transaction: &'session mut Transaction<'connection, Postgres>,
        targets: crate::AuthorityTargets,
    ) -> Result<crate::PgAuthoritySession<'session, 'connection>, StorageError> {
        self.authority_on_subjects(transaction, targets, &[]).await
    }

    /// [`Self::authority_on`] with `subjects`: owners of either kind, registered
    /// or not, whose owner-kind keys are taken in the same sorted acquisition
    /// as the targets'. No kind is checked and no fact is read for them.
    pub(crate) async fn authority_on_subjects<'session, 'connection>(
        &self,
        transaction: &'session mut Transaction<'connection, Postgres>,
        targets: crate::AuthorityTargets,
        subjects: &[proxiima_core::OwnerId],
    ) -> Result<crate::PgAuthoritySession<'session, 'connection>, StorageError> {
        crate::PgAuthoritySession::new(self, transaction, targets, subjects).await
    }

    /// Begin the owner-export snapshot: a `REPEATABLE READ READ ONLY`
    /// platform transaction that holds the export/erase fence in SHARE mode.
    ///
    /// The fence is the transaction's first statement. A REPEATABLE READ
    /// snapshot is taken at the first statement that is not transaction
    /// control, and `LOCK TABLE` is the one lock that takes none, so the
    /// snapshot starts only after any erase holding the fence (ROW EXCLUSIVE)
    /// committed. A lock taken by a `SELECT`, such as an advisory lock
    /// function, would start the snapshot before its wait and read the state
    /// the erase replaced. Everything is transaction-scoped, so a rollback,
    /// a cancellation or a pooler's reuse of the server connection leaves no
    /// lock behind.
    ///
    /// The wait for the fence is bounded by a transaction-local
    /// `lock_timeout` of [`EXPORT_ERASE_FENCE_LOCK_TIMEOUT`], the bound an erase puts on its own wait for the
    /// fence. An export queued behind a longer erase returns
    /// [`StorageError::Retryable`] saying so instead of holding a pooled
    /// connection for the length of the erase. Once the fence is held,
    /// `SET LOCAL lock_timeout TO DEFAULT` gives the rest of the export the
    /// connection's default (the role, database or startup value), so only
    /// the fence wait is bounded. (`SET LOCAL`, like `LOCK TABLE`, takes no
    /// snapshot; reading the prior value would.)
    /// `Proxiima.ErasureExport.exportSnapshotOrder`.
    pub(crate) async fn begin_export_snapshot(
        &self,
    ) -> Result<Transaction<'static, Postgres>, StorageError> {
        let mut transaction = self.pool.begin().await.map_err(map_err)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *transaction)
            .await
            .map_err(map_err)?;
        let fence_wait = self.fence_lock_timeout();
        set_local_lock_timeout(transaction.as_mut(), fence_wait).await?;
        // `Proxiima.ErasureExport.compatibleFence`.
        sqlx::query("LOCK TABLE proxiima_core.export_erase_fence IN SHARE MODE")
            .execute(&mut *transaction)
            .await
            .map_err(|error| match &error {
                sqlx::Error::Database(db) if db.code().as_deref() == Some("55P03") => {
                    StorageError::Retryable(format!(
                        "owner export waited {} for the export/erase fence: an owner or \
                         source erase is running; retry the export after it commits",
                        fence_lock_timeout_phrase(fence_wait)
                    ))
                }
                _ => map_err(error),
            })?;
        sqlx::query("SET LOCAL lock_timeout TO DEFAULT")
            .execute(&mut *transaction)
            .await
            .map_err(map_err)?;
        self.bind_transaction(&mut transaction).await?;
        Ok(transaction)
    }

    pub(crate) async fn bind_transaction(
        &self,
        connection: &mut sqlx::PgConnection,
    ) -> Result<(), StorageError> {
        // One statement: the scope settings take effect only for this
        // transaction, and a refusal drops the transaction (the caller rolls
        // the whole transaction back on any error), so checking the identity
        // and setting the scope need not be two round trips.
        // The database, effective role and restricted role attributes must match platform admission.
        let valid: bool = sqlx::query_scalar(
            "SELECT d.oid::bigint = $1 AND r.oid::bigint = $2
                    AND NOT r.rolsuper AND NOT r.rolbypassrls,
                    set_config('app.proxiima_scope', 'platform', true),
                    set_config('app.owner', '{}', true),
                    set_config('app.read_abstraction', '{}', true),
                    set_config('app.read_perspective', '{}', true),
                    set_config('app.read_goal', '{}', true),
                    set_config('app.write_owner', '{}', true),
                    set_config('app.write_abstraction', '{}', true),
                    set_config('app.write_perspective', '{}', true),
                    set_config('app.work_goal', '{}', true),
                    set_config('app.manage_owner', '{}', true),
                    set_config('app.goal_subject', '', true)
               FROM pg_catalog.pg_database d CROSS JOIN pg_catalog.pg_roles r
              WHERE d.datname = current_database() AND r.rolname = current_user",
        )
        .bind(self.database_oid)
        .bind(self.role_oid)
        .fetch_one(&mut *connection)
        .await
        .map_err(map_err)?;
        if !valid {
            return Err(refused("platform database identity changed after boot"));
        }
        Ok(())
    }
}

/// Bound this transaction's `lock_timeout` (`SET LOCAL`).
///
/// Must be `SET LOCAL`, not `SELECT set_config(...)`. A `SELECT` is the first
/// snapshot-taking statement of a REPEATABLE READ export and would freeze the
/// view before `LOCK TABLE` waited for the fence.
pub(crate) async fn set_local_lock_timeout(
    connection: &mut sqlx::PgConnection,
    timeout: Duration,
) -> Result<(), StorageError> {
    let mut sql = proxiima_core::SqlText::new("SET LOCAL lock_timeout = '");
    sql.push_u64(millis(timeout)).push("ms'");
    sqlx::query(sql)
        .execute(&mut *connection)
        .await
        .map_err(map_err)?;
    Ok(())
}

fn refused(message: &str) -> StorageError {
    StorageError::ConstraintViolation(message.to_owned())
}

fn millis(timeout: Duration) -> u64 {
    u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
}

fn fence_lock_timeout_phrase(timeout: Duration) -> String {
    if timeout >= Duration::from_secs(1) && timeout.as_millis().is_multiple_of(1000) {
        format!("{} s", timeout.as_secs())
    } else {
        format!("{} ms", timeout.as_millis())
    }
}

/// How owner, platform and migration transactions begin, whatever the
/// session's `default_transaction_isolation`: a statement that waits on a lock
/// (a route revision lock, an owner fence) then reads what committed before it
/// got the lock, not a snapshot the scope binding took before it waited. The
/// owner export alone sets its own `REPEATABLE READ` snapshot.
pub(crate) const BEGIN_READ_COMMITTED: &str = "BEGIN ISOLATION LEVEL READ COMMITTED";

/// Begin a transaction under the boot-bound platform authority.
pub(crate) async fn begin_platform_transaction(
    _runtime_pool: &PgPool,
    platform: &PgPlatformScope,
) -> Result<Transaction<'static, Postgres>, StorageError> {
    platform.begin().await
}

/// Open the raw transaction enclosing one migration session or a raw-SQL test
/// fixture. `SQLx`'s per-file transactions become savepoints; scope and
/// DDL/data changes commit together.
///
/// # Errors
/// Refuses enforcing databases unless the migration connection has effective
/// ownership of every application table and view and obeys FORCE RLS itself.
pub(crate) async fn begin_migration_transaction_raw(
    connection: &mut sqlx::PgConnection,
) -> Result<Transaction<'_, Postgres>, StorageError> {
    use sqlx::Connection;
    let mut tx = connection
        .begin_with(BEGIN_READ_COMMITTED)
        .await
        .map_err(map_err)?;
    let (enforcing, safe, ownership_mismatch): (bool, bool, Option<String>) = sqlx::query_as(
        "SELECT EXISTS (
            SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
             WHERE starts_with(n.nspname, 'proxiima_')
               AND (c.relname='owner_rls_epoch'
                    OR (c.relkind IN ('r','p') AND (c.relrowsecurity OR c.relforcerowsecurity)))
         ), NOT r.rolsuper AND NOT r.rolbypassrls, (
            SELECT format('%I.%I', n.nspname, c.relname)
              FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
             WHERE starts_with(n.nspname, 'proxiima_')
               AND c.relkind IN ('r','p','v','m','f')
               AND NOT pg_has_role(current_user,c.relowner,'USAGE')
             ORDER BY n.nspname, c.relname LIMIT 1
         ) FROM pg_roles r WHERE r.rolname=current_user",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(map_err)?;
    if enforcing && !safe {
        return Err(refused(
            "migration role must own the schema and obey FORCE RLS",
        ));
    }
    if enforcing && let Some(relation) = ownership_mismatch {
        return Err(refused(&format!("migration role does not own {relation}")));
    }
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *tx)
        .await
        .map_err(map_err)?;
    Ok(tx)
}

/// Open the platform transaction of one owner lifecycle write on `permit`'s
/// owner, refused unless its sealed scope admits the write.
pub(crate) async fn begin_owner_lifecycle_transaction(
    pool: &PgPool,
    platform: &PgPlatformScope,
    permit: &proxiima_core::storage_ports::OwnerWritePermit,
) -> Result<RoleCheckedTransaction, StorageError> {
    let membership = MembershipRole::for_permit(platform, permit)?;
    Ok(RoleCheckedTransaction {
        tx: begin_platform_transaction(pool, platform).await?,
        membership,
    })
}

/// Open the owner-scope transaction of one memory write on `permit`, bound
/// to its sealed scope.
pub(crate) async fn begin_owner_write_transaction(
    pool: &PgPool,
    permit: &proxiima_core::storage_ports::OwnerWritePermit,
) -> Result<RoleCheckedTransaction, StorageError> {
    let scope = crate::owner_scope::require_owner_scope(permit.owner_scope())?;
    Ok(RoleCheckedTransaction {
        tx: crate::owner_scope::begin_owner_transaction(pool, scope).await?,
        membership: MembershipRole::for_owner_write(permit),
    })
}

/// The transaction of one write admitted on a permit. Its commit checks the
/// roles the caller holds then, not the ones sealed when it authenticated:
/// a Group role ([`MembershipRole`]) is read again under the membership
/// fences before the transaction commits.
pub(crate) struct RoleCheckedTransaction {
    tx: Transaction<'static, Postgres>,
    membership: Option<MembershipRole>,
}

impl RoleCheckedTransaction {
    /// Commit after the caller's current roles admit the write.
    ///
    /// # Errors
    ///
    /// `Forbidden` when the caller no longer holds a Group role that admits
    /// the write; nothing is committed. Database errors as on any commit.
    pub(crate) async fn commit(mut self) -> Result<(), StorageError> {
        if let Some(membership) = &self.membership {
            membership.admit(&mut self.tx).await?;
        }
        crate::write_wake::commit(self.tx).await
    }

    /// Roll back: the write changes nothing.
    ///
    /// # Errors
    ///
    /// Database errors of the rollback.
    pub(crate) async fn rollback(self) -> Result<(), StorageError> {
        self.tx.rollback().await.map_err(map_err)
    }

    /// The transaction and the Group role its commit must still admit, for
    /// a write session that commits the transaction itself.
    pub(crate) fn into_parts(self) -> (Transaction<'static, Postgres>, Option<MembershipRole>) {
        (self.tx, self.membership)
    }
}

impl std::ops::Deref for RoleCheckedTransaction {
    type Target = Transaction<'static, Postgres>;

    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}

impl std::ops::DerefMut for RoleCheckedTransaction {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.tx
    }
}

/// What one need of a write asks of the caller's role on an owner when the
/// write commits (`Proxiima.OwnerAuthority.recheckedAtCommit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoleNeed {
    /// What the permit's authority needs, of the sealed role met with the
    /// stored one.
    Write(proxiima_core::storage_ports::WriteAuthority),
    /// Administration and management of the Group a move takes the
    /// memories of.
    MoveGroup,
    /// Receiving consent on a transfer's destination: administration and
    /// management in the stored role. The sealed role, where the request
    /// carried one, was admitted for the same at the transfer gate
    /// (`Proxiima.OwnerAuthority.destinationRoute`).
    ReceiveTransfer,
    /// `Proxiima.OwnerAuthority.shareConsent` for the group of a share, in the
    /// stored role.
    ReceiveShare,
}

/// Where a transaction reads the caller's stored membership: the role it
/// runs as decides which fenced read it may call.
enum MembershipRead {
    /// A platform transaction, through the authority gateway
    /// ([`crate::ports::goal_collaboration::membership_roles`]).
    Platform(PgPlatformScope),
    /// An owner-scope transaction bound to the caller's scope
    /// ([`crate::owner_scope::subject_authority`]).
    OwnerScope,
}

/// The caller's roles a write was admitted on that are held through its
/// stored Group membership
/// ([`proxiima_core::storage_ports::OwnerWritePermit::held_through_membership`]),
/// with what each must still give when the write commits.
pub(crate) struct MembershipRole {
    read: MembershipRead,
    scope: proxiima_core::OwnerScope,
    needs: Vec<(proxiima_core::OwnerId, RoleNeed)>,
}

impl MembershipRole {
    /// The needs of a write on `permit`, none when no role it was admitted
    /// on is held through stored membership.
    fn of_permit(
        read: MembershipRead,
        permit: &proxiima_core::storage_ports::OwnerWritePermit,
    ) -> Option<Self> {
        let write = permit
            .held_through_membership()
            .then(|| (*permit.owner(), RoleNeed::Write(permit.authority())));
        let receive = permit
            .transfer_destination_held_through_membership()
            .map(|destination| (destination, RoleNeed::ReceiveTransfer));
        let share = permit
            .share_destination_held_through_membership()
            .map(|group| (group, RoleNeed::ReceiveShare));
        let needs: Vec<_> = write.into_iter().chain(receive).chain(share).collect();
        let scope = permit.owner_scope()?;
        (!needs.is_empty()).then(|| Self {
            read,
            scope: scope.clone(),
            needs,
        })
    }

    /// A lifecycle write's needs, read on its platform transaction; refused
    /// unless the sealed scope admits the write.
    pub(crate) fn for_permit(
        platform: &PgPlatformScope,
        permit: &proxiima_core::storage_ports::OwnerWritePermit,
    ) -> Result<Option<Self>, StorageError> {
        use proxiima_core::storage_ports::WriteAuthority;
        let scope = permit.owner_scope().ok_or_else(|| {
            refused("authenticated OwnerScope is required for owner lifecycle maintenance")
        })?;
        let admitted = match permit.authority() {
            WriteAuthority::Memory(kind) => scope.may_write(permit.owner(), kind),
            WriteAuthority::Administration => scope.administers(permit.owner()),
            WriteAuthority::GoalWork => false,
        };
        if !admitted {
            return Err(refused(
                "lifecycle owner is outside authenticated authority",
            ));
        }
        Ok(Self::of_permit(
            MembershipRead::Platform(platform.clone()),
            permit,
        ))
    }

    /// A memory write's needs, read on its owner-scope transaction.
    pub(crate) fn for_owner_write(
        permit: &proxiima_core::storage_ports::OwnerWritePermit,
    ) -> Option<Self> {
        Self::of_permit(MembershipRead::OwnerScope, permit)
    }

    pub(crate) fn for_group_move(
        platform: &PgPlatformScope,
        movement: &proxiima_core::PreparedGroupMove<'_>,
    ) -> Result<Self, StorageError> {
        let scope = movement
            .stored_group_scope()
            .ok_or_else(|| StorageError::Forbidden("requires a current Group role".into()))?;
        Ok(Self {
            read: MembershipRead::Platform(platform.clone()),
            scope: scope.clone(),
            needs: vec![(movement.group(), RoleNeed::MoveGroup)],
        })
    }

    /// This role, admitted on a group move's group permit, asked for the
    /// administration and management a group move needs.
    pub(crate) fn moving_group(mut self) -> Self {
        use proxiima_core::storage_ports::WriteAuthority;
        for (_, need) in &mut self.needs {
            if *need == RoleNeed::Write(WriteAuthority::Administration) {
                *need = RoleNeed::MoveGroup;
            }
        }
        self
    }

    /// Add `other`'s needs when it reads the same scope on an owner-scope
    /// transaction; answer it back otherwise.
    pub(crate) fn join(&mut self, other: Self) -> Option<Self> {
        if !matches!(
            (&self.read, &other.read),
            (MembershipRead::OwnerScope, MembershipRead::OwnerScope)
        ) || other.scope != self.scope
        {
            return Some(other);
        }
        for need in other.needs {
            if !self.needs.contains(&need) {
                self.needs.push(need);
            }
        }
        None
    }

    /// Read the caller's stored membership again on `tx`, holding the
    /// membership fences through its commit, and refuse the write unless
    /// every need is still given. Call it after every other lock the write
    /// takes on its owners, before the commit's holder locks.
    ///
    /// # Errors
    ///
    /// `Forbidden` when a current role does not admit the write;
    /// `Retryable` when a membership change moved the footprint.
    pub(crate) async fn admit(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> Result<(), StorageError> {
        let stored = match &self.read {
            MembershipRead::Platform(platform) => {
                let mut owners: Vec<_> = self.needs.iter().map(|(owner, _)| *owner).collect();
                owners.sort_unstable();
                owners.dedup();
                crate::ports::goal_collaboration::membership_roles(
                    platform,
                    tx,
                    &self.scope,
                    &owners,
                    &[],
                )
                .await?
            }
            MembershipRead::OwnerScope => {
                let rows = crate::owner_scope::subject_authority(tx, &self.scope).await?;
                proxiima_core::OwnerRoles::for_subject(
                    self.scope.subject(),
                    rows.into_iter()
                        .map(|row| (proxiima_core::OwnerId::from(row.group), row.role)),
                )
                .map_err(|error| StorageError::ConstraintViolation(error.to_string()))?
            }
        };
        self.judge(&stored)
    }

    /// Refuse unless the caller's `stored` roles still give every need.
    fn judge(&self, stored: &proxiima_core::OwnerRoles) -> Result<(), StorageError> {
        use proxiima_core::storage_ports::WriteAuthority;
        let current =
            |owner| crate::ports::goal_collaboration::current_role(&self.scope, stored, owner);
        let admitted = self.needs.iter().all(|&(owner, need)| match need {
            RoleNeed::Write(authority) => current(owner).is_some_and(|role| match authority {
                WriteAuthority::Memory(kind) => role.may_write(kind),
                WriteAuthority::Administration => role.administers(),
                WriteAuthority::GoalWork => role.works_goals(),
            }),
            RoleNeed::MoveGroup => {
                current(owner).is_some_and(|role| role.administers() && role.manages())
            }
            RoleNeed::ReceiveTransfer => stored
                .role_for(&owner)
                .is_some_and(|role| role.administers() && role.manages()),
            RoleNeed::ReceiveShare => stored.role_for(&owner).is_some_and(|role| {
                role.may_share_into(proxiima_core::verbs::decision::SpaceKind::Group)
            }),
        });
        if admitted {
            Ok(())
        } else {
            Err(StorageError::Forbidden(
                "the caller's current role on the owner does not admit this write".into(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    /// The 5 s bound covers the fence wait only: the export's reads run under
    /// the connection's own `lock_timeout`, and the snapshot is still
    /// `REPEATABLE READ READ ONLY`.
    #[tokio::test]
    async fn the_export_bound_ends_with_the_fence_wait() {
        let (pg, database) = crate::test_fixtures::fresh_pg("export_lock_timeout_reset").await;
        let platform = pg.platform_scope_for_host();
        let mut plain = platform.begin().await.expect("platform transaction");
        let default: String = sqlx::query_scalar("SHOW lock_timeout")
            .fetch_one(&mut *plain)
            .await
            .expect("default lock_timeout");
        plain.rollback().await.expect("rollback");

        let mut export = platform
            .begin_export_snapshot()
            .await
            .expect("export snapshot");
        let (lock_timeout, isolation, read_only): (String, String, String) = sqlx::query_as(
            "SELECT current_setting('lock_timeout'),
                    current_setting('transaction_isolation'),
                    current_setting('transaction_read_only')",
        )
        .fetch_one(&mut *export)
        .await
        .expect("export settings");
        export.rollback().await.expect("rollback");

        assert_ne!(
            lock_timeout, "5s",
            "the fence bound does not outlive the fence wait"
        );
        assert_eq!(lock_timeout, default);
        assert_eq!(isolation, "repeatable read");
        assert_eq!(read_only, "on");
        drop(pg);
        proxiima_pg_testkit::drop_db(&database)
            .await
            .expect("drop task database");
    }
}
