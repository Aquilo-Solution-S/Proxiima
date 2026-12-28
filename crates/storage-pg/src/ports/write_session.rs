use std::sync::Arc;

use proxiima_core::storage_ports::{
    HostStateParticipantDescriptor, HostStateReply, HostStateRequest, HostStateWritePermit,
    OwnerWritePermit, SidecarSessionRead, WriteSession, WriteSessionFactory,
};
use proxiima_core::verbs::decision::{CorrectionJoin, ShareOutcome};
use proxiima_core::verbs::fact_ingest::{AuthorizedFactWrite, FactIngestOutcome};
use proxiima_core::verbs::goal_write::{
    CreateGoalAtomicRequest, GoalReplayOutcome, GoalReplayRequest, GoalWriteOutcome,
};
use proxiima_core::verbs::query::SidecarAtom;
use proxiima_core::{
    AuthorDerivedOutcome, AuthorDerivedRequest, ColdObjectStore, MembershipRow, MemoryId,
    StorageError, UserId,
};
use sqlx::{Acquire, Postgres, Transaction};

use crate::error::map_err;
use crate::pg_enums::PgMemoryKind;
use crate::sidecars::PgSidecarRegistryFrozen;
use crate::{PgStorage, verbs};

/// The live transaction of one admitted host-state callback.
///
/// Only the write session constructs this value, after checking the registered
/// participant and its tables. [`Self::authority_memberships`] reads the
/// authenticated subject stamped on that callback's permit; it takes no
/// caller-selected subject or owner scope. Host-owned SQL uses
/// [`Self::transaction`] and continues to stamp the permit's owner.
///
/// ```
/// use proxiima_storage_pg::PgHostStateSession;
/// fn inspect(session: &PgHostStateSession<'_, '_>) { let _ = session; }
/// ```
///
/// ```compile_fail
/// # use proxiima_core::storage_ports::HostStateWritePermit;
/// # use proxiima_storage_pg::PgHostStateSession;
/// # use sqlx::{Acquire, Postgres, Transaction};
/// # fn forge<'session, 'connection>(tx: &'session mut Transaction<'connection, Postgres>, permit: &'session HostStateWritePermit) {
/// PgHostStateSession { tx, permit };
/// # }
/// ```
#[derive(Debug)]
pub struct PgHostStateSession<'session, 'connection> {
    tx: &'session mut Transaction<'connection, Postgres>,
    permit: &'session HostStateWritePermit,
}

impl<'connection> PgHostStateSession<'_, 'connection> {
    /// Run host-state SQL against the callback's declared tables.
    ///
    /// The unit uses the owner-bound runtime role for caller writes and the
    /// platform role for host maintenance. The host's state adapter keeps
    /// this transaction out of spiices and tools.
    pub fn transaction(&mut self) -> &mut Transaction<'connection, Postgres> {
        self.tx
    }

    /// Read the authenticated subject's current memberships on this unit.
    ///
    /// The database holds the subject's membership projection fence until the
    /// unit commits or rolls back. This grants no membership writes or memory
    /// owner reach and requires a `READ COMMITTED` owner transaction.
    ///
    /// # Errors
    ///
    /// Refuses a permit without an authenticated owner scope, an expired scope,
    /// or a transaction that does not match the scope. Database and invalid-role
    /// errors are returned as storage faults.
    pub async fn authority_memberships(&mut self) -> Result<SubjectMemberships, StorageError> {
        let scope = self.permit.authority_read_scope().ok_or_else(|| {
            StorageError::ConstraintViolation(
                "host-state authority reads require an authenticated owner scope".into(),
            )
        })?;
        if scope.is_expired() {
            return Err(StorageError::ConstraintViolation(
                "host-state authority read scope has expired".into(),
            ));
        }
        let memberships = crate::owner_scope::subject_authority(self.tx, scope).await?;
        if scope.is_expired() {
            return Err(StorageError::ConstraintViolation(
                "host-state authority read scope has expired".into(),
            ));
        }
        Ok(SubjectMemberships {
            subject: scope.subject(),
            memberships,
        })
    }

    /// Whether the permit owner's Goal series `goal` may start work now, for
    /// a task this callback admits: its current head and that head's
    /// readiness, read on this unit's transaction as the `start` guard reads
    /// them (`Proxiima.Goals.startAdmitted`). The head is held until the unit
    /// commits or rolls back, so no edit, start or other change of the series
    /// commits between this read and the admission; a prerequisite read as
    /// Achieved stays Achieved. Work may start only when the head is Active
    /// or `InProgress` and its readiness admits a start. `None` when `goal`
    /// is not one of the owner's Goals this transaction shows.
    ///
    /// # Errors
    ///
    /// [`StorageError::Refused`] with
    /// [`proxiima_core::StorageRule::ReadCommittedRequired`] unless the unit
    /// is `READ COMMITTED`; [`StorageError::Retryable`] when the head moved
    /// before it was held; database errors.
    pub async fn goal_readiness(
        &mut self,
        goal: proxiima_core::GoalHandle,
    ) -> Result<Option<proxiima_core::GoalHeadReadiness>, StorageError> {
        verbs::goal_write::prerequisites::held_goal_readiness(self.tx, self.permit.owner(), goal)
            .await
    }
}

/// A read-only snapshot of one authenticated subject's memberships.
///
/// Returned only by [`PgHostStateSession::authority_memberships`]. The read
/// fence belongs to that unit of work and lasts until commit or rollback.
#[derive(Debug)]
pub struct SubjectMemberships {
    subject: UserId,
    memberships: Vec<MembershipRow>,
}

impl SubjectMemberships {
    /// The authenticated subject whose memberships were resolved.
    #[must_use]
    pub const fn subject(&self) -> UserId {
        self.subject
    }

    /// Every current group membership of [`Self::subject`].
    #[must_use]
    pub fn memberships(&self) -> &[MembershipRow] {
        &self.memberships
    }
}

struct PgWriteSession {
    store_number: u16,
    tx: Option<Transaction<'static, Postgres>>,
    sidecars: PgSidecarRegistryFrozen,
    surfaces: proxiima_core::owner_inverse::OwnerSurfaces,
    /// The spiice-declared lifecycle scopes, so this session can resolve a
    /// payload's `ScopeRef` into the fence key and liveness probe without
    /// reaching back through the storage handle mid-transaction.
    scopes: crate::access::scope_surfaces::ScopeSurfaces,
    cold: Arc<dyn ColdObjectStore>,
    host_state: Option<crate::RegisteredHostStateParticipant>,
    /// Set only on a session from `begin_series_erase`.
    series_erase: Option<SeriesEraseState>,
    /// The Owners whose route revision lock this session holds.
    route_revision_held: Vec<proxiima_core::OwnerId>,
    /// The fences, `owners` rows and routes this session's Fact admissions
    /// already hold, so a later Fact takes none of them again.
    fact_writes: verbs::fact_ingest::SessionWriteCache,
    /// Whether the session holds a lock: a Goal work unit holds the owner
    /// fences of its Goal's and sources' Owners from begin, and every write
    /// or advisory lock of the session takes one.
    holds_locks: bool,
    /// The Group roles this session's memory writes were admitted on, which
    /// `commit` reads again (`Proxiima.OwnerAuthority.recheckedAtCommit`).
    membership: Vec<crate::platform_scope::MembershipRole>,
    /// The head moves of this session's Goal writes, which `commit` hands
    /// to the goal-head port after its last guard.
    goal_head_moves: Vec<proxiima_core::storage_ports::GoalHeadMove>,
    /// Whether the session began as a Goal work unit, which read the
    /// caller's stored membership under the owner fence
    /// (`verbs::goal_write::authority::begin_goal_work`); a set in any
    /// other session reads it when it fences the owner.
    role_read: bool,
    uuid_generator: Arc<proxiima_core::MemoryUuidGenerator>,
}

impl PgWriteSession {
    fn goal_heads(&self) -> crate::ports::goal_heads::PgGoalHeadRegistration {
        self.host_state
            .as_ref()
            .map(|registered| registered.goal_heads.clone())
            .unwrap_or_default()
    }

    /// Keep what a memory write on `permit` needs of the caller's Group role
    /// when the session commits. A Goal work permit adds nothing: its unit
    /// read the membership when it began, under fences it holds through
    /// commit (`verbs::goal_write::authority::begin_goal_work`).
    fn keep_membership_needs(&mut self, permit: &OwnerWritePermit) -> Result<(), StorageError> {
        if permit.authority() == proxiima_core::storage_ports::WriteAuthority::GoalWork {
            return Ok(());
        }
        // An erase session runs in platform scope, where the owner-scope read
        // of a membership is not granted.
        let needs = match &self.series_erase {
            Some(state) => {
                crate::platform_scope::MembershipRole::for_permit(&state.platform, permit)?
            }
            None => crate::platform_scope::MembershipRole::for_owner_write(permit),
        };
        let Some(mut needs) = needs else {
            return Ok(());
        };
        for kept in &mut self.membership {
            match kept.join(needs) {
                None => return Ok(()),
                Some(other) => needs = other,
            }
        }
        self.membership.push(needs);
        Ok(())
    }

    fn tx_mut(&mut self) -> Result<&mut Transaction<'static, Postgres>, StorageError> {
        self.tx.as_mut().ok_or_else(|| {
            StorageError::Internal("write session transaction is no longer open".into())
        })
    }

    /// Take `owner`'s route revision lock before the session's first write
    /// of the Owner, so an embedding write later in the unit never takes it
    /// after a fence or key lock a model move's purge waits for
    /// (`verbs::fact_embeddings::hold_route_revision_tx`).
    ///
    /// Only a session that holds no lock yet waits for it. One that does
    /// takes it without waiting: a purge holding it exclusively may wait for
    /// an owner fence a transfer holds while that transfer waits for a fence
    /// this session holds. When the lock is taken elsewhere, the session
    /// rolls back, releasing its locks, and the write is
    /// [`StorageError::Retryable`].
    async fn hold_route_revision(
        &mut self,
        owner: proxiima_core::OwnerId,
    ) -> Result<(), StorageError> {
        if self.route_revision_held.contains(&owner) {
            return Ok(());
        }
        let holds_locks = self.holds_locks;
        let tx = self.tx_mut()?;
        if !holds_locks {
            verbs::fact_embeddings::hold_route_revision_tx(tx.as_mut(), &owner).await?;
        } else if !verbs::fact_embeddings::try_hold_route_revision_tx(tx.as_mut(), &owner).await? {
            return self
                .roll_back_for(StorageError::Retryable(format!(
                    "concurrent embedding route maintenance on owner {owner}; retry the unit of \
                     work"
                )))
                .await;
        }
        self.route_revision_held.push(owner);
        self.holds_locks = true;
        Ok(())
    }

    /// Admit `owner`'s write of `spaces` before anything else it locks. The
    /// write persists the admission once it succeeded
    /// ([`Self::persist_route`]): one routed above the Owner's minimum raises
    /// it, and one that routes a retired space again drops it.
    ///
    /// A session that holds no lock yet waits for the route's locks as a
    /// write in its own transaction does; one that does takes them without
    /// waiting (`verbs::fact_embeddings::admit_held_route_tx`) and rolls back
    /// when it cannot. A route identical to the last one the session
    /// persisted for the Owner is admitted already.
    async fn admit_route(
        &mut self,
        owner: proxiima_core::OwnerId,
        spaces: &proxiima_core::WriteSpaces,
    ) -> Result<verbs::fact_embeddings::RouteAdmission, StorageError> {
        if self.fact_writes.route_admitted(&owner, spaces) {
            return Ok(verbs::fact_embeddings::RouteAdmission::default());
        }
        self.fact_writes.forget_route(&owner);
        if !self.holds_locks && !spaces.is_declined() {
            let tx = self.tx_mut()?;
            let route =
                verbs::fact_embeddings::admit_route_revision_tx(tx.as_mut(), &owner, spaces).await;
            // Refused or not, the admission may have taken the lock.
            self.holds_locks = true;
            let route = route?;
            self.route_revision_held.push(owner);
            return Ok(route);
        }
        self.hold_route_revision(owner).await?;
        let tx = self.tx_mut()?;
        match verbs::fact_embeddings::admit_held_route_tx(tx.as_mut(), &owner, spaces).await {
            Err(err @ StorageError::Retryable(_)) => self.roll_back_for(err).await,
            admitted => admitted,
        }
    }

    /// Write what `route`, admitted for `owner`'s write of `spaces`, owes the
    /// Owner's route row, once the write succeeded.
    async fn persist_route(
        &mut self,
        owner: proxiima_core::OwnerId,
        spaces: &proxiima_core::WriteSpaces,
        route: verbs::fact_embeddings::RouteAdmission,
    ) -> Result<(), StorageError> {
        route.persist(self.tx_mut()?.as_mut()).await?;
        self.fact_writes.route_persisted(owner, spaces);
        Ok(())
    }

    /// Roll the session back, releasing its locks, and answer `err`.
    async fn roll_back_for<T>(&mut self, err: StorageError) -> Result<T, StorageError> {
        if let Some(tx) = self.tx.take() {
            tx.rollback().await.map_err(map_err)?;
        }
        Err(err)
    }
}

/// End the savepoint one write of a unit ran in: kept with its outcome, or
/// rolled back with its error, so a refused write leaves nothing in a unit
/// that goes on. A minted id another row holds is the unit's to run again.
async fn end_write<T>(
    attempt: Transaction<'_, Postgres>,
    outcome: Result<T, StorageError>,
) -> Result<T, StorageError> {
    match outcome {
        Ok(outcome) => {
            attempt.commit().await.map_err(map_err)?;
            Ok(outcome)
        }
        Err(err) => {
            let _ = attempt.rollback().await;
            Err(match err {
                StorageError::MemoryIdCollision => {
                    StorageError::Retryable("memory UUID collision; retry the unit of work".into())
                }
                err => err,
            })
        }
    }
}

/// What a series-erase session needs beyond an ordinary one: the boot's
/// erase context, the owner its fences were taken for, and — once the erase
/// ran — the cold debt `commit` settles.
struct SeriesEraseState {
    context: crate::PgHostStateEraseContext,
    owner: proxiima_core::OwnerId,
    pool: sqlx::PgPool,
    platform: crate::PgPlatformScope,
    /// The caller's Group role the erase was admitted on, which `commit`
    /// reads again before the transaction commits.
    membership: Option<crate::platform_scope::MembershipRole>,
    /// Where the erased vectors live; `commit` pays their debt first.
    vectors: crate::vector_index::StoreVectors,
    ran: bool,
    cold_purge: verbs::forget::ColdPurgePlan,
    erased_entities: Vec<uuid::Uuid>,
}

#[async_trait::async_trait]
impl WriteSessionFactory for PgStorage {
    fn host_state_descriptor(&self) -> Option<HostStateParticipantDescriptor> {
        self.host_state
            .as_ref()
            .map(|registered| registered.descriptor)
    }

    async fn begin(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
    ) -> Result<Box<dyn WriteSession>, StorageError> {
        let tx = crate::owner_scope::begin_owner_transaction(
            &self.pool,
            crate::owner_scope::require_owner_scope(owner_scope)?,
        )
        .await?;
        Ok(self.session_from_transaction(tx, false))
    }

    async fn begin_host_state(
        &self,
        permit: &HostStateWritePermit,
    ) -> Result<Box<dyn WriteSession>, StorageError> {
        let descriptor = self.host_state_descriptor().ok_or_else(|| {
            proxiima_core::StorageError::ConstraintViolation(
                "host-state participant is not registered".into(),
            )
        })?;
        if !matches!(
            permit.origin(),
            proxiima_core::storage_ports::HostStateWriteOrigin::Maintenance
        ) || permit.participant_id() != descriptor.participant_id()
            || permit.tables() != descriptor.tables()
        {
            return Err(proxiima_core::StorageError::ConstraintViolation(
                "host-state maintenance scope mismatch".into(),
            ));
        }
        let tx = self.platform_transaction().await?;
        Ok(self.session_from_transaction(tx, false))
    }

    async fn begin_goal_work(
        &self,
        permit: &OwnerWritePermit,
        goal: proxiima_core::GoalId,
    ) -> Result<Box<dyn WriteSession>, StorageError> {
        let owner = *permit.owner();
        let named = verbs::goal_write::authority::GoalWorkSources {
            goals: vec![goal],
            evidence: &[],
            memories: Vec::new(),
        };
        let scope = crate::owner_scope::require_owner_scope(permit.owner_scope())?;
        // Opening the unit writes no version; each write of it admits its own
        // route ([`PgWriteSession::admit_route`]).
        let (mut tx, _) = verbs::goal_write::authority::begin_goal_work(
            self,
            permit,
            &named,
            &proxiima_core::WriteSpaces::declined(),
        )
        .await?;
        // The named Goal was read under the caller's scope; it must be the
        // unit owner's, so a Goal of another owner is not found.
        let of_owner: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM proxiima_core.goal WHERE t = $1 AND owner_id = $2")
                .bind(goal.into_inner())
                .bind(owner.into_inner())
                .fetch_optional(&mut *tx)
                .await
                .map_err(crate::error::map_err)?;
        if of_owner.is_none() {
            return Err(StorageError::NotFound);
        }
        // The host-state dispatch and the declared Facts read whose Goal the
        // unit works from the transaction, under either scope.
        crate::owner_scope::bind_goal_work_owner(&mut tx, scope, owner).await?;
        let mut session = self.write_session(tx, true);
        session.role_read = true;
        Ok(Box::new(session))
    }

    async fn retired_fact_owners(
        &self,
        schema: &proxiima_core::SchemaId,
        after: Option<proxiima_core::OwnerId>,
    ) -> Result<Vec<proxiima_core::OwnerId>, StorageError> {
        let mut tx = self.platform_transaction().await?;
        let owners: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT owner_id FROM proxiima_core.memory_including_forgotten
              WHERE schema_id = $1 AND ($2::uuid IS NULL OR owner_id > $2)
              ORDER BY owner_id LIMIT $3",
        )
        .bind(schema.as_str())
        .bind(after.map(proxiima_core::OwnerId::into_inner))
        .bind(
            i64::try_from(proxiima_core::verbs::own_erase::MAX_ERASE_SERIES_PER_CALL)
                .map_err(|err| StorageError::Internal(err.to_string()))?,
        )
        .fetch_all(tx.as_mut())
        .await
        .map_err(crate::error::map_err)?;
        Ok(owners
            .into_iter()
            .map(proxiima_core::OwnerId::new)
            .collect())
    }

    async fn begin_series_erase(
        &self,
        permit: &OwnerWritePermit,
    ) -> Result<Box<dyn WriteSession>, StorageError> {
        if permit.authority() != proxiima_core::storage_ports::WriteAuthority::Administration {
            return Err(StorageError::ConstraintViolation(
                "a series erase requires an Admin-level owner permit".into(),
            ));
        }
        let context = self.host_state_erase_context()?;
        // Platform scope: the erase reaches captured publication records by
        // `t` across original owners, which owner RLS would filter out
        // silently. The owner still comes from the sealed permit.
        let (mut tx, membership) = self
            .owner_maintenance_transaction(permit)
            .await?
            .into_parts();
        // Bounded waits from the first lock on, as the owner erase does: a
        // lock this erase cannot get is a 55P03 in five seconds, which the
        // caller retries, not a five-minute stall behind a writer.
        sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(&mut *tx)
            .await
            .map_err(crate::error::map_err)?;
        // The erase's first locks, the route revision lock (which the session
        // then holds) and the owner fence exclusive among them: an ordinary
        // unit of this owner holds the fence shared from its first write,
        // and a transfer takes it exclusively before it moves a series, so
        // the footprint below is one ownership snapshot. A unit of another
        // owner is not held up.
        context
            .lock_before_physical_erase(&mut tx, permit.owner())
            .await?;
        Ok(Box::new(PgWriteSession {
            store_number: self.store_number,
            tx: Some(tx),
            sidecars: self.sidecars.clone(),
            surfaces: self.surfaces.clone(),
            scopes: self.scopes.clone(),
            cold: Arc::clone(&self.cold),
            host_state: self.host_state.clone(),
            series_erase: Some(SeriesEraseState {
                context,
                owner: *permit.owner(),
                pool: self.pool.clone(),
                platform: self.platform_scope.clone(),
                membership,
                vectors: self.vectors.clone(),
                ran: false,
                cold_purge: verbs::forget::ColdPurgePlan::default(),
                erased_entities: Vec::new(),
            }),
            route_revision_held: vec![*permit.owner()],
            fact_writes: verbs::fact_ingest::SessionWriteCache::default(),
            holds_locks: true,
            membership: Vec::new(),
            goal_head_moves: Vec::new(),
            // A maintenance transaction whose erase reads the caller's
            // membership itself (`SeriesEraseState::membership`).
            role_read: true,
            uuid_generator: Arc::clone(&self.uuid_generator),
        }))
    }
}

impl PgStorage {
    fn session_from_transaction(
        &self,
        tx: Transaction<'static, Postgres>,
        holds_locks: bool,
    ) -> Box<dyn WriteSession> {
        Box::new(self.write_session(tx, holds_locks))
    }

    fn write_session(
        &self,
        tx: Transaction<'static, Postgres>,
        holds_locks: bool,
    ) -> PgWriteSession {
        PgWriteSession {
            store_number: self.store_number,
            tx: Some(tx),
            sidecars: self.sidecars.clone(),
            surfaces: self.surfaces.clone(),
            scopes: self.scopes.clone(),
            cold: Arc::clone(&self.cold),
            host_state: self.host_state.clone(),
            series_erase: None,
            route_revision_held: Vec::new(),
            fact_writes: verbs::fact_ingest::SessionWriteCache::default(),
            holds_locks,
            membership: Vec::new(),
            goal_head_moves: Vec::new(),
            role_read: false,
            uuid_generator: Arc::clone(&self.uuid_generator),
        }
    }
}

#[async_trait::async_trait]
impl WriteSession for PgWriteSession {
    async fn advisory_xact_lock(&mut self, key: i64) -> Result<(), StorageError> {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(key)
            .execute(&mut **self.tx_mut()?)
            .await
            .map_err(crate::error::map_err)?;
        self.holds_locks = true;
        Ok(())
    }

    async fn advisory_xact_lock_shared(&mut self, key: i64) -> Result<(), StorageError> {
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
            .bind(key)
            .execute(&mut **self.tx_mut()?)
            .await
            .map_err(crate::error::map_err)?;
        self.holds_locks = true;
        Ok(())
    }

    async fn read_own_sidecar(
        &mut self,
        permit: &OwnerWritePermit,
        read: &SidecarSessionRead<'_>,
    ) -> Result<Vec<serde_json::Value>, StorageError> {
        let tx = self.tx.as_mut().ok_or_else(|| {
            StorageError::Internal("write session transaction is no longer open".into())
        })?;
        crate::sidecars::read_own_sidecar(tx, &self.sidecars, &self.surfaces, permit, read).await
    }

    async fn owned_series_head_memory_id(
        &mut self,
        permit: &OwnerWritePermit,
        schema_id: &proxiima_core::SchemaId,
        sidecar_table: &str,
        columns: &[(&str, SidecarAtom)],
    ) -> Result<Option<MemoryId>, StorageError> {
        // The declared memory-key column IS the registration test: only a
        // registered memory sidecar has one, and the lookup's join needs it.
        let Some(key_column) = self.sidecars.memory_key_column(sidecar_table) else {
            return Err(StorageError::ConstraintViolation(format!(
                "session series-head lookup names {sidecar_table}, which is not a registered \
                 memory sidecar table; register the payload with `pg_sidecar!` so the surface \
                 is declared"
            )));
        };
        let head = verbs::query::owned_head_memory_id(
            &mut **self.tx_mut()?,
            *permit.owner(),
            schema_id,
            sidecar_table,
            key_column,
            columns,
        )
        .await?;
        Ok(head.map(MemoryId::new))
    }

    async fn embedding_route_min_revision(
        &mut self,
        owner: &proxiima_core::OwnerId,
    ) -> Result<Option<u64>, StorageError> {
        if let Some(route) = self.fact_writes.settling_route(owner) {
            return Ok(route.revision());
        }
        verbs::fact_embeddings::route_min_revision_tx(self.tx_mut()?.as_mut(), owner).await
    }

    async fn ingest_authorized_fact(
        &mut self,
        authorized: &AuthorizedFactWrite,
        embedding_spaces: &proxiima_core::WriteSpaces,
    ) -> Result<FactIngestOutcome, StorageError> {
        let owner = *authorized.owner_write_permit().owner();
        self.keep_membership_needs(authorized.owner_write_permit())?;
        let sidecar_payloads = authorized.sidecar_payloads();
        let fact_sidecars = self.sidecars.writing(authorized.draft());
        let payloads = sidecar_payloads.to_vec();
        let tables = self.sidecars.tables_for_payloads(sidecar_payloads)?;
        let natural_key = verbs::fact_ingest::fact_natural_key(
            authorized.draft(),
            authorized.fact_sidecar_table(),
            authorized.fact_natural_key_columns(),
            authorized.fact_natural_key_values(),
            authorized.reobserves_displaced(),
            sidecar_payloads,
            &self.sidecars,
        )?;
        // The declared scopes come off the PAYLOADS, not off the caller: a
        // host writing a scoped payload straight through `Engine` reaches
        // this same line, and the fence it takes is the one the spiice's
        // erase holds.
        let scopes = self.scopes.targets_for_payloads(sidecar_payloads)?;
        let route = self.admit_route(owner, embedding_spaces).await?;
        let tx = self.tx.as_mut().ok_or_else(|| {
            StorageError::Internal("write session transaction is no longer open".into())
        })?;
        let mut attempt = tx.begin().await.map_err(map_err)?;
        let outcome = verbs::fact_ingest::ingest_authorized_fact_in_tx(
            &mut attempt,
            &mut self.fact_writes,
            &route,
            &self.sidecars,
            authorized,
            verbs::fact_ingest::FactAdmissionInput {
                embedding_spaces,
                store_number: self.store_number,
                natural_key: natural_key.as_ref(),
                sidecar_tables: &tables,
                scopes: &scopes,
                publication: authorized.publication(),
                uuid_generator: &self.uuid_generator,
            },
            move |tx, outcome| {
                Box::pin(async move {
                    for payload in &payloads {
                        fact_sidecars
                            .insert_memory_sidecar(tx, outcome.memory_id, payload)
                            .await?;
                    }
                    Ok(())
                })
            },
        )
        .await;
        let outcome = match end_write(attempt, outcome).await {
            Ok(outcome) => outcome,
            Err(err) => {
                self.fact_writes.forget_fences();
                return Err(err);
            }
        };
        self.persist_route(owner, embedding_spaces, route).await?;
        Ok(outcome)
    }

    async fn author_derived(
        &mut self,
        req: &AuthorDerivedRequest<'_>,
        permit: &OwnerWritePermit,
    ) -> Result<AuthorDerivedOutcome, StorageError> {
        self.keep_membership_needs(permit)?;
        let draft = verbs::derive_append::DerivedDraft::from_request(req, self.store_number);
        let sidecars = self.sidecars.writing_derived(&draft);
        let sidecar_payload = req.sidecar_payload.clone();
        let content_payload = sidecar_payload.clone();
        let tables = self
            .sidecars
            .tables_for_payloads(std::slice::from_ref(&sidecar_payload))?;
        let scopes = self
            .scopes
            .targets_for_payloads(std::slice::from_ref(&sidecar_payload))?;
        let owner = *permit.owner();
        let route = self.admit_route(owner, req.queued_spaces).await?;
        let mut attempt = self.tx_mut()?.begin().await.map_err(map_err)?;
        let route = verbs::derive_append::DerivedRouteAdmitted::from(route);
        let authored = async {
            let tx = &mut attempt;
            verbs::derive_append::validate_owner_derived_in_tx(tx, &route, &draft, req).await?;
            let outcome = verbs::derive_append::append_derived_with_content_payloads_in_tx(
                tx,
                &route,
                permit,
                &draft,
                verbs::derive_append::DerivedAdmissionInput {
                    origins: req.origins,
                    references: req.references,
                    sidecar_tables: &tables,
                    scopes: &scopes,
                    content: verbs::derive_append::ContentResolution {
                        content_id: None,
                        payloads: Some(std::slice::from_ref(&content_payload)),
                    },
                },
                move |tx, outcome| {
                    Box::pin(async move {
                        sidecars
                            .insert_memory_sidecar(tx, outcome.memory_id, &sidecar_payload)
                            .await
                    })
                },
            )
            .await?;
            let edge_count = verbs::derive_append::assert_derived_index_rows(
                tx,
                &draft,
                &outcome,
                req.origins,
                req.references,
            )
            .await?;
            let edge_count = edge_count.saturating_add(
                verbs::derive_append::record_external_edges(
                    tx,
                    &outcome,
                    req.external_origins,
                    req.external_references,
                )
                .await?,
            );
            Ok(AuthorDerivedOutcome {
                memory_id: outcome.memory_id,
                idempotent_replay: outcome.idempotent_replay,
                forgotten: outcome.forgotten,
                displaced: outcome.displaced,
                edge_count,
                embedding_deferred: !req.queued_spaces.is_empty() && !outcome.idempotent_replay,
            })
        }
        .await;
        let authored = end_write(attempt, authored).await?;
        self.persist_route(owner, req.queued_spaces, route.into())
            .await?;
        Ok(authored)
    }

    async fn replayed_request(
        &mut self,
        request: &proxiima_core::RequestKey,
        permit: &OwnerWritePermit,
    ) -> Result<Option<AuthorDerivedOutcome>, StorageError> {
        self.keep_membership_needs(permit)?;
        verbs::derive_append::stored_replay_in_tx(self.tx_mut()?, permit.owner(), request).await
    }

    /// Check the permit before probing replay on this session’s transaction.
    async fn resolve_goal_replay(
        &mut self,
        req: GoalReplayRequest<'_, '_>,
        permit: &OwnerWritePermit,
    ) -> Result<Option<GoalReplayOutcome>, StorageError> {
        super::validate_permit_owner(permit, &req.owner())?;
        verbs::goal_write::resolve_goal_command_replay_on(
            self.tx_mut()?.as_mut(),
            req,
            &proxiima_core::goal_collaboration::GoalEditPermit::Owner(permit),
        )
        .await
    }

    async fn create_goal(
        &mut self,
        req: &CreateGoalAtomicRequest<'_>,
        spaces: &proxiima_core::WriteSpaces,
        permit: &OwnerWritePermit,
    ) -> Result<GoalWriteOutcome, StorageError> {
        let owner = *permit.owner();
        let route = self.admit_route(owner, spaces).await?;
        let heads = self.goal_heads();
        let tx = self.tx.as_mut().ok_or_else(|| {
            StorageError::Internal("write session transaction is no longer open".into())
        })?;
        let mut attempt = tx.begin().await.map_err(map_err)?;
        let created = verbs::goal_write::create_goal_in_tx(
            &mut attempt,
            &self.sidecars,
            &heads,
            req,
            spaces,
            verbs::goal_write::CreatePermit {
                permit,
                role_read: self.role_read,
            },
            self.store_number,
        )
        .await;
        let (outcome, head) = end_write(attempt, created).await?;
        if !outcome.idempotent_replay {
            self.persist_route(owner, spaces, route).await?;
        }
        self.goal_head_moves.extend(head);
        Ok(outcome)
    }

    async fn apply_host_state(
        &mut self,
        permit: &HostStateWritePermit,
        request: HostStateRequest,
    ) -> Result<HostStateReply, StorageError> {
        if !permit.matches_request(&request) {
            return Err(StorageError::ConstraintViolation(
                "host-state request exceeds the participant or table scope stamped by the engine"
                    .into(),
            ));
        }
        let Some(registered) = self.host_state.clone() else {
            return Err(StorageError::ConstraintViolation(
                "no host-state participant is registered".into(),
            ));
        };
        let descriptor = registered.descriptor;
        if descriptor.participant_id() != request.participant_id() {
            return Err(StorageError::ConstraintViolation(format!(
                "host-state participant {} is not registered",
                request.participant_id().as_str()
            )));
        }
        for table in request.tables() {
            if !descriptor.tables().contains(table) {
                return Err(StorageError::ConstraintViolation(format!(
                    "host-state command names {}, which this participant does not declare",
                    table.as_str()
                )));
            }
        }
        self.hold_route_revision(*permit.owner()).await?;
        let tx = self.tx_mut()?;
        crate::access::fences::lock_owner_fence_shared_tx(tx, permit.owner()).await?;
        // The participant runs on the unit's own transaction.
        registered
            .participant
            .apply(&mut PgHostStateSession { tx, permit }, permit, request)
            .await
    }

    async fn forget_memory(
        &mut self,
        permit: &OwnerWritePermit,
        memory_id: MemoryId,
    ) -> Result<(), StorageError> {
        self.keep_membership_needs(permit)?;
        self.hold_route_revision(*permit.owner()).await?;
        let owner = permit.owner();
        let owner_id = owner.into_inner();
        let t = memory_id.into_inner();
        let tx = self.tx.as_mut().ok_or_else(|| {
            StorageError::Internal("write session transaction is no longer open".into())
        })?;
        // Ownership and kind precondition: a `t` the caller does not own, or
        // of a kind outside the permit, is NotFound rather than a forget on
        // someone else's row. It runs in owner scope, before the forget
        // enters the lifecycle scope, so it reads live rows only: forgetting
        // a forgotten memory is NotFound here.
        sqlx::query_scalar::<_, uuid::Uuid>(
            "SELECT handle FROM proxiima_core.live_memory
              WHERE t = $1 AND owner_id = $2 AND kind::text = ANY($3)",
        )
        .bind(t)
        .bind(owner_id)
        .bind(PgMemoryKind::labels(&verbs::forget::kinds_within(
            permit.authority().memory_limit(),
        )))
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_err)?
        .ok_or(StorageError::NotFound)?;
        verbs::forget::forget_memory(tx, &self.sidecars, &self.surfaces, t, owner_id).await
    }

    async fn erase_series(
        &mut self,
        permit: &OwnerWritePermit,
        request: &proxiima_core::verbs::own_erase::SeriesEraseRequest<'_>,
    ) -> Result<proxiima_core::verbs::own_erase::SeriesEraseOutcome, StorageError> {
        let Some(state) = self.series_erase.as_mut() else {
            return Err(StorageError::ConstraintViolation(
                "a series erase runs only on a session from begin_series_erase".into(),
            ));
        };
        if state.ran || *permit.owner() != state.owner {
            return Err(StorageError::ConstraintViolation(
                "a series-erase session erases once, for the owner it was opened for".into(),
            ));
        }
        state.ran = true;
        // The erase settles the Owner's rows itself; a later Fact admits its
        // route again.
        self.fact_writes.forget_routes();
        let lock_vector_keys =
            matches!(state.vectors, crate::vector_index::StoreVectors::Remote(_));
        let pool = state.pool.clone();
        let platform = state.platform.clone();
        let tx = self.tx.as_mut().ok_or_else(|| {
            StorageError::Internal("write session transaction is no longer open".into())
        })?;
        match verbs::series_erase::erase_series(
            tx,
            &self.sidecars,
            &state.context,
            permit.owner(),
            request,
            lock_vector_keys,
        )
        .await?
        {
            verbs::series_erase::SeriesEraseWork::InFlightIntents(intents) => {
                // Roll back and drop the session transaction first so intent
                // invalidation runs on a single connection with zero locks held,
                // then surface typed `StorageError::Retryable` -> `SeriesEraseError::Retryable`.
                let _ = self.tx.take();
                crate::vector_index::invalidate_publish_intents(&pool, &platform, &intents).await?;
                Err(StorageError::Retryable(
                    "vector index publish intent invalidated for series erase; retry".into(),
                ))
            }
            verbs::series_erase::SeriesEraseWork::Applied {
                outcome,
                cold_purge,
                erased_entities,
            } => {
                state.cold_purge = cold_purge;
                state.erased_entities = erased_entities;
                Ok(outcome)
            }
        }
    }

    async fn join_correction(
        &mut self,
        permit: &OwnerWritePermit,
        join: CorrectionJoin<'_>,
    ) -> Result<ShareOutcome, StorageError> {
        let group = match (&self.series_erase, permit.share_destination()) {
            (Some(state), Some(group)) if !state.ran && state.owner == *permit.owner() => group,
            _ => {
                return Err(StorageError::ConstraintViolation(
                    "a correction joins a group's decision on a session from begin_series_erase \
                     and a permit to share"
                        .into(),
                ));
            }
        };
        self.keep_membership_needs(permit)?;
        let sayer = *permit.owner();
        verbs::decision_sentences::join_correction(self.tx_mut()?, sayer, group, join).await
    }

    async fn commit(self: Box<Self>) -> Result<(), StorageError> {
        let session = *self;
        let heads = session.goal_heads();
        let mut tx = session.tx.ok_or_else(|| {
            StorageError::Internal("write session transaction is no longer open".into())
        })?;
        // The erase is done only once the index deleted the vectors (#519).
        if let Some(state) = &session.series_erase {
            match crate::vector_index::settle_entity_debt(
                tx.as_mut(),
                &state.vectors,
                &state.erased_entities,
            )
            .await
            {
                Ok(()) => {}
                Err(crate::vector_index::SettleDebtError::InFlightIntents(intents)) => {
                    let pool = state.pool.clone();
                    let platform = state.platform.clone();
                    drop(tx);
                    crate::vector_index::invalidate_publish_intents(&pool, &platform, &intents)
                        .await?;
                    return Err(StorageError::Retryable(
                        "vector index publish intent invalidated for series erase; retry".into(),
                    ));
                }
                Err(crate::vector_index::SettleDebtError::Storage(error)) => return Err(error),
            }
            if let Some(membership) = &state.membership {
                membership.admit(&mut tx).await?;
            }
        }
        session.fact_writes.conversations.prove(&mut tx).await?;
        for membership in &session.membership {
            membership.admit(&mut tx).await?;
        }
        // After the last guard: a unit that never commits never reaches the host.
        heads.record(&mut tx, session.goal_head_moves).await?;
        crate::write_wake::commit(tx).await?;
        // After commit and never before: a rollback after an object delete
        // would restore the upload row over destroyed bytes. A failed
        // purge leaves its `cold_purge_pending` row for the retry lane.
        if let Some(state) = session.series_erase {
            let outcome = verbs::forget::purge_cold_objects_after_commit_with_platform(
                &state.pool,
                &state.platform,
                session.cold.as_ref(),
                &state.cold_purge,
            )
            .await;
            if outcome.failed > 0 || outcome.pending {
                tracing::warn!(
                    attempted = outcome.attempted,
                    failed = outcome.failed,
                    "series erase committed; blob objects remain queued for \
                     maintain-storage --retry-cold-object-purges"
                );
            }
        }
        Ok(())
    }
}

// Counts what a session's Fact admissions call, from inside its own
// transaction, which only a module that can reach the session's transaction
// can read.
#[cfg(test)]
#[path = "write_session_fact_ingest_pg_tests.rs"]
mod fact_ingest_pg_tests;
