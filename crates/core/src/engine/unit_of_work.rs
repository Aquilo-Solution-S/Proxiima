//! Backend-owned [`UnitOfWork`]: one transaction, several Engine writes.

use super::Engine;
use super::embeddings::WriteRouteGuard;
use super::memory_authoring::PreparedDerived;
use super::naming::{self, Naming};
use crate::MemoryKind;
use crate::authz::ToolEffect;
use crate::authz::{AuthzContext, SystemAuthority, SystemAuthorityBinding};
use crate::count_u64;
use crate::error::ProtocolError;
use crate::storage_ports::{
    GoalWorkCommand, HostStateCommand, HostStateOutcome, HostStateParticipantDescriptor,
    HostStateReplyKind, HostStateRequest, HostStateWriteOrigin, HostStateWritePermit,
    SidecarSessionRead, WriteSession,
};
use crate::verbs::fact_ingest::{CitationSpec, FactIngestOutcome, FactWriteCommand};
use crate::verbs::goal_write::{
    CreateGoalAtomicRequest, GoalCreateRequest, GoalDraft, GoalReplayRequest, GoalWriteOutcome,
};
use crate::verbs::own_erase::{
    EraseCause, EraseMode, MAX_ERASE_SERIES_PER_CALL, MAX_ERASE_VERSIONS_PER_CALL,
    SeriesEraseError, SeriesEraseOutcome, SeriesEraseReceipt, SeriesEraseRefusal,
    SeriesEraseRefusalKind, SeriesEraseReport, SeriesEraseRequest, SeriesEraseSelection,
    SeriesSelection,
};
use crate::verbs::query::SidecarAtom;
use crate::{
    DerivedMemoryOutcome, EntityKind, FactPayload, GoalPayload, MemoryId, OwnerId, SchemaId,
    SidecarPayload, UtteranceV1,
};

/// Outcome of one conversation turn write on a [`UnitOfWork`]
/// (`Proxiima.Erased.answers`).
#[derive(Debug)]
pub(crate) enum UtteranceIngestOutcome {
    Stored(FactIngestOutcome),
    Erased,
}

/// One typed observation addressed to an explicit destination owner.
/// Natural-key handle reuse includes earlier writes in the same transaction.
/// Key atoms use the registered SQL column types, so UUID-shaped text stays text.
/// Facts declare reference pins, never derivation origins.
#[derive(Clone)]
pub struct FactWrite<'a, P: FactPayload> {
    owner: OwnerId,
    source_id: &'a str,
    payload: &'a P,
    observed_at: Option<time::OffsetDateTime>,
    citation: Option<CitationSpec>,
    handle: Option<crate::SeriesHandle>,
    required_head: Option<MemoryId>,
    lexical_language: Option<String>,
    refs: Vec<MemoryId>,
    reobserve_displaced: bool,
    request: Option<crate::verbs::idempotency::RequestKey>,
}

impl<P: FactPayload> FactWrite<'_, P> {
    /// What this write names beside the Fact it creates
    /// ([`naming::fact_draft`] for the typed builder). `natural_key` when
    /// its schema declares one.
    fn naming(&self, natural_key: bool) -> Naming {
        let Self {
            owner: _,
            source_id: _,
            payload: _,
            observed_at: _,
            citation,
            handle,
            required_head,
            lexical_language: _,
            refs,
            reobserve_displaced: _,
            // Judged in the writer's key space.
            request: _,
        } = self;
        Naming::of(
            natural_key
                || citation.is_some()
                || handle.is_some()
                || required_head.is_some()
                || !refs.is_empty(),
        )
    }
}

impl<P: FactPayload> std::fmt::Debug for FactWrite<'_, P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FactWrite")
            .field("source_id", &self.source_id)
            .field("schema_id", &P::SCHEMA_ID)
            .field("has_citation", &self.citation.is_some())
            .field("owner", &self.owner)
            .field("refs", &self.refs.len())
            .finish_non_exhaustive()
    }
}

impl<'a, P: FactPayload> FactWrite<'a, P> {
    /// Typed sidecar Fact from `source_id`. It occurred when it is written
    /// unless [`Self::observed_at`] says otherwise.
    ///
    /// The lexical language starts as
    /// [`crate::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT`]:
    /// a write built here has NAMED the deployment's configuration, which
    /// is a choice, where a draft carrying no language has made none.
    /// A schema whose contract declares `LanguagePolicy::PerRow` accepts
    /// the first and refuses the second, so this builder cannot produce
    /// the refusable state — [`Self::lexical_language`] overrides it.
    #[must_use]
    pub fn new(owner: OwnerId, source_id: &'a str, payload: &'a P) -> Self {
        Self {
            owner,
            source_id,
            payload,
            observed_at: None,
            citation: None,
            handle: None,
            required_head: None,
            lexical_language: Some(
                crate::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT.to_owned(),
            ),
            refs: Vec::new(),
            reobserve_displaced: false,
            request: None,
        }
    }

    /// When the observation occurred: stored as the Fact's `occurred_at`,
    /// which the engine bounds to at most [`crate::OCCURRED_AT_FUTURE_BOUND`]
    /// in the future.
    #[must_use]
    pub const fn observed_at(mut self, observed_at: time::OffsetDateTime) -> Self {
        self.observed_at = Some(observed_at);
        self
    }

    /// Opaque cited-object hint (`AuthorizedCitation::None`).
    #[must_use]
    pub fn citation(mut self, citation: CitationSpec) -> Self {
        self.citation = Some(citation);
        self
    }

    /// Reuse this series handle. Unset ⇒ NK lookup, then mint.
    #[must_use]
    pub const fn handle(mut self, handle: crate::SeriesHandle) -> Self {
        self.handle = Some(handle);
        self
    }

    /// Refuse the write unless `required_head` heads this Fact's series.
    #[must_use]
    pub(crate) const fn requiring_head(mut self, required_head: Option<MemoryId>) -> Self {
        self.required_head = required_head;
        self
    }

    /// Attach a tool `idempotency_key` request for the shared ledger.
    #[must_use]
    pub fn request_key(mut self, request: crate::verbs::idempotency::RequestKey) -> Self {
        self.request = Some(request);
        self
    }

    /// Stamp a resolved lexical language on the memory row.
    #[must_use]
    pub fn lexical_language(mut self, lexical_language: impl Into<String>) -> Self {
        self.lexical_language = Some(lexical_language.into());
        self
    }

    /// Observation-neutral reference pins (write-act, visit).
    #[must_use]
    pub fn refs(mut self, refs: impl IntoIterator<Item = MemoryId>) -> Self {
        self.refs.extend(refs);
        self
    }

    /// Admit this payload again when its receipt key replays to a Fact that
    /// no longer heads its natural-key series: the source is back in a state
    /// it already reported, and the head has to say so.
    ///
    /// For a writer reporting CURRENT state. A writer replaying history keeps
    /// the default, so re-reading old observations replays them instead of
    /// moving the head back. A retry still replays: the re-admission claims
    /// its own replay key (docs/concepts.md). No effect without a
    /// natural key.
    #[must_use]
    pub const fn reobserve_if_displaced(mut self) -> Self {
        self.reobserve_displaced = true;
        self
    }
}

/// A [`FactWrite`] that owns its source id and payload, so the write can
/// move onto a task the caller does not own ([`Engine::ingest_fact_detached`]).
struct OwnedFactWrite<P: FactPayload> {
    owner: OwnerId,
    source_id: String,
    payload: P,
    observed_at: Option<time::OffsetDateTime>,
    citation: Option<CitationSpec>,
    handle: Option<crate::SeriesHandle>,
    required_head: Option<MemoryId>,
    lexical_language: Option<String>,
    refs: Vec<MemoryId>,
    reobserve_displaced: bool,
    request: Option<crate::verbs::idempotency::RequestKey>,
}

impl<P: FactPayload + Clone> FactWrite<'_, P> {
    fn to_owned_write(&self) -> OwnedFactWrite<P> {
        OwnedFactWrite {
            owner: self.owner,
            source_id: self.source_id.to_owned(),
            payload: self.payload.clone(),
            observed_at: self.observed_at,
            citation: self.citation.clone(),
            handle: self.handle,
            required_head: self.required_head,
            lexical_language: self.lexical_language.clone(),
            refs: self.refs.clone(),
            reobserve_displaced: self.reobserve_displaced,
            request: self.request.clone(),
        }
    }
}

impl<P: FactPayload> OwnedFactWrite<P> {
    fn as_write(&self) -> FactWrite<'_, P> {
        FactWrite {
            owner: self.owner,
            source_id: &self.source_id,
            payload: &self.payload,
            observed_at: self.observed_at,
            citation: self.citation.clone(),
            handle: self.handle,
            required_head: self.required_head,
            lexical_language: self.lexical_language.clone(),
            refs: self.refs.clone(),
            reobserve_displaced: self.reobserve_displaced,
            request: self.request.clone(),
        }
    }
}

/// One transaction the Engine can attach several authorized writes to.
/// Drop without [`Self::commit`] rolls the transaction back. Do not hold
/// the unit open across broker or provider network I/O.
///
/// [`Engine::unit_of_work`] defers opening a transaction until the first
/// operation that needs the write session. Natural-key selection and
/// embedding-job enqueue run in that transaction.
///
/// Host-state commands ([`Self::apply_host_state`]) run on the same
/// transaction as Fact writes. A participant error poisons the unit: later writes
/// fail and [`Self::commit`] refuses so a partial host operation cannot land.
/// So does a write whose future is dropped while storage runs it: what it
/// left in the transaction is unknown, and the unit can only roll back.
pub struct UnitOfWork<'a> {
    engine: &'a Engine,
    authorization: UnitAuthorization<'a>,
    session: Option<Box<dyn WriteSession>>,
    /// Set while a storage mutation is awaited ([`MutationLatch`]), and
    /// kept when a host-state participant returns a storage error or the
    /// mutation's future is dropped mid-await. Commit is then refused and
    /// drop rolls the unit back.
    poisoned: bool,
    /// Memory `t`s written in this transaction. Later writes may cite them
    /// before commit; `authorize_entry_read` only sees committed rows.
    written: Vec<MemoryId>,
    /// Session-visible `(t, kind)` pairs. A declaration must still agree
    /// with the kind of a row written earlier in this transaction.
    written_kinds: Vec<(MemoryId, EntityKind)>,
    /// Session-visible exact Goal versions written in this unit and their owners.
    written_goals: Vec<(crate::GoalId, OwnerId)>,
    /// `(t, kind)` of writes in this unit that replayed a forgotten memory
    /// (#488 review r3/r4). They are not session-visible: a later item may
    /// name such a slot only as part of its own replay. A derived item that
    /// names one is prepared with these kinds and must come back from
    /// storage as a replay; storage refuses any new write that pins a
    /// forgotten memory, and that refusal names the slot as not found. Goal
    /// writes never see these slots.
    replayed_forgotten: Vec<(MemoryId, EntityKind)>,
    /// Resolved destinations, for owner-constrained pending Goal motivations.
    written_owners: Vec<(MemoryId, OwnerId)>,
    /// The owner [`Self::erase_own_series`] ran for. Its session is the
    /// erase's, not a cognitive one: the unit then accepts only
    /// [`Self::commit`] and, on a system unit, that owner's host-state
    /// commands ([`Self::apply_host_state`]).
    erased: Option<OwnerId>,
    /// One per write queued in this transaction, released after the
    /// session commits or rolls back (`Engine::write_route`).
    write_route_guards: Vec<WriteRouteGuard>,
}

enum UnitAuthorization<'a> {
    Ordinary(&'a AuthzContext),
    HostState {
        owner: OwnerId,
        descriptor: HostStateParticipantDescriptor,
    },
    /// Host-held system authority, for [`UnitOfWork::erase_own_series`]
    /// only: a retention schedule has no user and no tool.
    System(&'a SystemAuthority),
    /// One Goal of one owner, worked under the Goal work rule
    /// ([`GoalWorkUnitOfWork`]).
    GoalWork {
        authz: &'a AuthzContext,
        owner: OwnerId,
        goal: crate::GoalId,
    },
}

/// Uncloneable capability minted for one booted engine's actual, frozen
/// host-state participant registration.
pub struct HostStateMaintenanceAuthority {
    system_binding: SystemAuthorityBinding,
    descriptor: HostStateParticipantDescriptor,
    _private: (),
}

impl std::fmt::Debug for HostStateMaintenanceAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostStateMaintenanceAuthority")
            .field("descriptor", &self.descriptor)
            .finish_non_exhaustive()
    }
}

/// One-owner host-state maintenance unit. It shares the ordinary unit's
/// lazy session, poisoning, commit, and rollback behavior while exposing no
/// cognitive write or read methods.
pub struct HostStateUnitOfWork<'a> {
    inner: UnitOfWork<'a>,
}

/// One Goal of one owner, worked under the Goal work rule
/// ([`AuthzContext::may_work_goals`]): a viewer member of the owner commits
/// it. It writes only [`GoalWorkCommand`]s on that Goal and the Facts each
/// declares, on the Goal's owner, and exposes no other write or read. Opened
/// by [`Engine::goal_work_unit_of_work`]; shares the ordinary unit's lazy
/// session, poisoning, commit and rollback.
///
/// Only this unit names an owner in `app.work_goal` for platform-scoped writes.
pub struct GoalWorkUnitOfWork<'a> {
    inner: UnitOfWork<'a>,
    /// A command applied without all of its Facts (an error or a cancelled
    /// call): the unit then refuses every further call and its commit.
    incomplete: bool,
}

/// What [`GoalWorkUnitOfWork::apply_goal_work`] did: the command's outcome,
/// and the declared Facts it wrote, in order. Facts are written only when the
/// command was [`HostStateOutcome::Permitted`].
#[derive(Debug)]
pub struct GoalWorkOutcome<T> {
    pub state: HostStateOutcome<T>,
    pub facts: Vec<FactIngestOutcome>,
}

// The participant needs a nonempty id and a nonempty set of distinct declared tables.
fn validate_registration(
    registry: &crate::verbs::schema::SpiiceRegistryFrozen,
    descriptor: HostStateParticipantDescriptor,
) -> Result<(), ProtocolError> {
    if descriptor.participant_id().as_str().is_empty() {
        return Err(ProtocolError::invalid_argument(
            "host_state",
            "registered host-state participant id is empty",
        ));
    }
    if descriptor.tables().is_empty() {
        return Err(ProtocolError::invalid_argument(
            "host_state",
            "registered host-state participant declares no state surfaces",
        ));
    }
    for (index, table) in descriptor.tables().iter().enumerate() {
        if table.as_str().is_empty() {
            return Err(ProtocolError::invalid_argument(
                "host_state",
                "registered host-state participant declares an empty state surface",
            ));
        }
        if descriptor.tables()[..index].contains(table) {
            return Err(ProtocolError::invalid_argument(
                "host_state",
                format!(
                    "registered host-state participant declares {} more than once",
                    table.as_str()
                ),
            ));
        }
        if !registry.is_declared_state_surface(table.as_str()) {
            return Err(ProtocolError::invalid_argument(
                "host_state",
                format!(
                    "registered table {} is not a declared SpiiceContract.state_surfaces binding",
                    table.as_str()
                ),
            ));
        }
    }
    Ok(())
}

// A command names the frozen participant and a nonempty, duplicate-free subset of its tables.
fn validate_host_state_command<C: HostStateCommand>(
    engine: &Engine,
    descriptor: HostStateParticipantDescriptor,
) -> Result<(), ProtocolError> {
    if C::PARTICIPANT_ID != descriptor.participant_id() {
        return Err(ProtocolError::invalid_argument(
            "host_state",
            format!(
                "host-state participant {} is not the registered participant {}",
                C::PARTICIPANT_ID.as_str(),
                descriptor.participant_id().as_str()
            ),
        ));
    }
    if C::TABLES.is_empty() {
        return Err(ProtocolError::invalid_argument(
            "host_state",
            "host-state command declares no state surfaces",
        ));
    }
    for (index, table) in C::TABLES.iter().enumerate() {
        if C::TABLES[..index].contains(table) {
            return Err(ProtocolError::invalid_argument(
                "host_state",
                "host-state command declares a state surface more than once",
            ));
        }
        if !engine.registry().is_declared_state_surface(table.as_str()) {
            return Err(ProtocolError::invalid_argument(
                "host_state",
                format!(
                    "table {} is not a declared SpiiceContract.state_surfaces binding",
                    table.as_str()
                ),
            ));
        }
        if !descriptor.tables().contains(table) {
            return Err(ProtocolError::invalid_argument(
                "host_state",
                format!(
                    "host-state command names {}, which the registered participant does not declare",
                    table.as_str()
                ),
            ));
        }
    }
    Ok(())
}

impl std::fmt::Debug for HostStateUnitOfWork<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostStateUnitOfWork")
            .field("inner", &self.inner)
            .finish()
    }
}

impl std::fmt::Debug for UnitOfWork<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnitOfWork")
            .field("poisoned", &self.poisoned)
            .field("open", &self.session.is_some())
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Open a backend-owned write unit. The Postgres transaction starts on
    /// the first write (see [`UnitOfWork`]).
    ///
    /// # Errors
    ///
    /// Storage faults from beginning the transaction (deferred to the first
    /// write).
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "async is part of the port contract, not of this body"
    )]
    pub async fn unit_of_work<'a>(
        &'a self,
        authz: &'a AuthzContext,
    ) -> Result<UnitOfWork<'a>, ProtocolError> {
        Ok(UnitOfWork {
            engine: self,
            authorization: UnitAuthorization::Ordinary(authz),
            session: None,
            poisoned: false,
            written: Vec::new(),
            written_kinds: Vec::new(),
            written_goals: Vec::new(),
            replayed_forgotten: Vec::new(),
            written_owners: Vec::new(),
            erased: None,
            write_route_guards: Vec::new(),
        })
    }

    /// [`UnitOfWork::replay_or`] for a write of its own. Only a replay is
    /// committed.
    pub(crate) async fn replay_or<E: From<ProtocolError>>(
        &self,
        authz: &AuthzContext,
        owner: &OwnerId,
        kind: MemoryKind,
        request: Option<&crate::RequestKey>,
        refusal: E,
    ) -> Result<crate::DerivedMemoryOutcome, E> {
        let mut unit = self.unit_of_work(authz).await?;
        let replay = unit.replay_or(owner, kind, request, refusal).await?;
        // The commit reads the caller's stored role again, so a removed
        // member gets no replay. A conflict is answered without it, as the
        // conflict of an ordinary write is.
        unit.commit().await?;
        Ok(replay)
    }

    /// Open a unit under the host's system authority.
    ///
    /// It admits exactly one erase: the host's retention schedule runs with
    /// nobody in the loop, so there is no user to hold Admin and no tool to
    /// declare itself destructive. [`UnitOfWork::erase_own_series`] keeps the
    /// ordinary unit's spiice-scope rules: one owner, the named spiice's own
    /// schemas. [`UnitOfWork::erase_conversation_turns`] runs on this unit
    /// alone. Every cognitive write on it is refused.
    ///
    /// # Errors
    /// Returns a forbidden error when `authority` belongs to another engine
    /// boot.
    pub fn system_unit_of_work<'a>(
        &'a self,
        authority: &'a SystemAuthority,
    ) -> Result<UnitOfWork<'a>, ProtocolError> {
        if !authority.authorizes(&self.system_authority_binding) {
            return Err(ProtocolError::forbidden(
                "system authority belongs to a different engine boot",
            ));
        }
        Ok(UnitOfWork {
            engine: self,
            authorization: UnitAuthorization::System(authority),
            session: None,
            poisoned: false,
            written: Vec::new(),
            written_kinds: Vec::new(),
            written_goals: Vec::new(),
            replayed_forgotten: Vec::new(),
            written_owners: Vec::new(),
            erased: None,
            write_route_guards: Vec::new(),
        })
    }

    /// Mint the host-only maintenance capability from this engine's boot
    /// witness and its backend's actual frozen participant registration.
    ///
    /// `None` means the backend has no participant. Invalid or undeclared
    /// registrations fail closed before the runtime is exposed.
    ///
    /// # Errors
    /// Returns a forbidden error for a foreign boot witness, or an invalid
    /// argument error when the backend registration is malformed or names
    /// undeclared state surfaces.
    pub fn host_state_maintenance_authority(
        &self,
        system_authority: &SystemAuthority,
    ) -> Result<Option<HostStateMaintenanceAuthority>, ProtocolError> {
        if !system_authority.authorizes(&self.system_authority_binding) {
            return Err(ProtocolError::forbidden(
                "system authority belongs to a different engine boot",
            ));
        }
        let Some(descriptor) = self.storage.write_session.host_state_descriptor() else {
            return Ok(None);
        };
        validate_registration(&self.registry, descriptor)?;
        Ok(Some(HostStateMaintenanceAuthority {
            system_binding: system_authority.binding(),
            descriptor,
            _private: (),
        }))
    }

    /// Open the host-only, one-owner transaction surface. Engine identity
    /// and the live storage descriptor are checked before any session can
    /// begin.
    ///
    /// # Errors
    /// Returns a forbidden error when the capability belongs to another
    /// engine boot or the backend registration changed, and an invalid
    /// argument error for a malformed or undeclared registration.
    pub fn host_state_unit_of_work<'a>(
        &'a self,
        authority: &HostStateMaintenanceAuthority,
        owner: OwnerId,
    ) -> Result<HostStateUnitOfWork<'a>, ProtocolError> {
        // Maintenance authority belongs to this engine boot and its frozen participant.
        if authority.system_binding != self.system_authority_binding {
            return Err(ProtocolError::forbidden(
                "host-state maintenance authority belongs to a different engine",
            ));
        }
        if self.storage.write_session.host_state_descriptor() != Some(authority.descriptor) {
            return Err(ProtocolError::forbidden(
                "host-state participant registration changed after authority minting",
            ));
        }
        validate_registration(&self.registry, authority.descriptor)?;
        Ok(HostStateUnitOfWork {
            inner: UnitOfWork {
                engine: self,
                authorization: UnitAuthorization::HostState {
                    owner,
                    descriptor: authority.descriptor,
                },
                session: None,
                poisoned: false,
                written: Vec::new(),
                written_kinds: Vec::new(),
                written_goals: Vec::new(),
                replayed_forgotten: Vec::new(),
                written_owners: Vec::new(),
                erased: None,
                write_route_guards: Vec::new(),
            },
        })
    }

    /// Open a unit that works `goal` of `owner` under the Goal work rule
    /// ([`GoalWorkUnitOfWork`]). Authority is judged at the first write and
    /// again where storage begins the unit.
    #[must_use]
    pub const fn goal_work_unit_of_work<'a>(
        &'a self,
        authz: &'a AuthzContext,
        owner: OwnerId,
        goal: crate::GoalId,
    ) -> GoalWorkUnitOfWork<'a> {
        GoalWorkUnitOfWork {
            inner: UnitOfWork {
                engine: self,
                authorization: UnitAuthorization::GoalWork { authz, owner, goal },
                session: None,
                poisoned: false,
                written: Vec::new(),
                written_kinds: Vec::new(),
                written_goals: Vec::new(),
                replayed_forgotten: Vec::new(),
                written_owners: Vec::new(),
                erased: None,
                write_route_guards: Vec::new(),
            },
            incomplete: false,
        }
    }

    /// Persist one typed observation and commit it atomically.
    ///
    /// # Errors
    /// Returns authorization, schema, citation, reference, or storage errors.
    pub async fn ingest_fact<P: FactPayload + Clone>(
        &self,
        authz: &AuthzContext,
        spec: FactWrite<'_, P>,
    ) -> Result<FactIngestOutcome, ProtocolError> {
        let mut uow = self.unit_of_work(authz).await?;
        let outcome = uow.ingest_fact(spec).await?;
        uow.commit().await?;
        Ok(outcome)
    }

    /// [`Self::ingest_fact`] on a spawned task, for the Fact that records a
    /// side effect already done upstream (a sent mail, a pushed commit): the
    /// write must land even when the request that caused it is dropped.
    ///
    /// The write is copied and spawned on the first poll, so once this
    /// future has been polled, dropping it (client disconnect, handler
    /// cancellation) no longer cancels the write; it only stops waiting for
    /// the result. `deadline` bounds how long the spawned task works on the
    /// write: past it the write is abandoned and rolls back, unless its
    /// COMMIT was already sent, in which case the outcome is unknown. Every
    /// error the write returns is logged, whether or not anyone still waits.
    ///
    /// The task is not drained at shutdown: a write still in flight when the
    /// runtime stops is cancelled. Retrying the same write (same owner,
    /// source id and payload) is safe after an unknown outcome: Fact ingest
    /// is keyed on the payload's receipt key, so a write that did land
    /// replays (`idempotent_replay`).
    ///
    /// # Errors
    /// Returns [`Self::ingest_fact`]'s errors, and `Internal` when the write
    /// missed `deadline` or its task did not finish (panicked, or the runtime
    /// shut down).
    pub async fn ingest_fact_detached<P: FactPayload + Clone>(
        self: &std::sync::Arc<Self>,
        authz: &AuthzContext,
        spec: FactWrite<'_, P>,
        deadline: std::time::Duration,
    ) -> Result<FactIngestOutcome, ProtocolError> {
        let engine = std::sync::Arc::clone(self);
        let authz = authz.clone();
        let write = spec.to_owned_write();
        let schema_id = P::SCHEMA_ID;
        // `Proxiima.Admission.detachedIngestOrder`.
        let task = tokio::spawn(tracing::Instrument::instrument(
            async move {
                let ingest = engine.ingest_fact(&authz, write.as_write());
                let Ok(result) = tokio::time::timeout(deadline, ingest).await else {
                    tracing::warn!(
                        schema_id,
                        ?deadline,
                        "detached fact ingest missed its deadline; outcome unknown, \
                         retrying the same write replays"
                    );
                    return Err(ProtocolError::internal(format!(
                        "detached ingest of {schema_id} missed its {deadline:?} deadline"
                    )));
                };
                if let Err(error) = &result {
                    tracing::warn!(
                        schema_id,
                        error = %error.message,
                        "detached fact ingest failed; the side effect it records is unrecorded"
                    );
                }
                result
            },
            tracing::Span::current(),
        ));
        match task.await {
            Ok(result) => result,
            Err(error) => Err(ProtocolError::internal(format!(
                "detached ingest of {schema_id} did not finish: {error}"
            ))),
        }
    }
}

impl<'a> UnitOfWork<'a> {
    /// The ordinary authority, borrowed for the unit's own lifetime so a
    /// request built from it can outlive a `&mut self` call.
    fn authz(&self) -> Result<&'a AuthzContext, ProtocolError> {
        match self.authorization {
            UnitAuthorization::Ordinary(authz) => Ok(authz),
            UnitAuthorization::HostState { .. } => Err(ProtocolError::forbidden(
                "host-state unit does not authorize ordinary cognitive writes",
            )),
            UnitAuthorization::System(_) => Err(ProtocolError::forbidden(
                "a system unit authorizes only a series erase",
            )),
            UnitAuthorization::GoalWork { .. } => Err(ProtocolError::forbidden(GOAL_WORK_ONLY)),
        }
    }

    async fn ensure_session(&mut self) -> Result<&mut Box<dyn WriteSession>, ProtocolError> {
        if self.erased.is_some() {
            return Err(ProtocolError::internal(
                "unit of work ran a series erase; commit it and open another unit",
            ));
        }
        if self.poisoned {
            return Err(ProtocolError::internal(
                "unit of work failed or was interrupted mid-write; drop it or call commit to abort",
            ));
        }
        if self.session.is_none() {
            let factory = &self.engine.storage().write_session;
            let session = match &self.authorization {
                UnitAuthorization::GoalWork { authz, owner, goal } => {
                    let (authz, owner, goal) = (*authz, *owner, *goal);
                    // A Goal work unit works a committed Goal.
                    let permit = self
                        .engine
                        .authorize_goal_work(authz, &owner, Naming::Committed)
                        .await?;
                    self.engine
                        .validate_write_permit(permit.owner_write_permit())?;
                    let session = factory
                        .begin_goal_work(permit.owner_write_permit(), goal)
                        .await
                        .map_err(unit_storage_error(|err| {
                            super::errors::map_write_storage_error(err, "goal", "goal not found")
                        }))?;
                    self.session = Some(session);
                    return self.session.as_mut().ok_or_else(|| {
                        ProtocolError::internal("unit of work session missing after begin")
                    });
                }
                UnitAuthorization::Ordinary(authz) => factory.begin(authz.owner_scope()).await,
                UnitAuthorization::HostState { owner, descriptor } => {
                    let permit = HostStateWritePermit::new(
                        *owner,
                        descriptor.participant_id(),
                        descriptor.tables(),
                        HostStateWriteOrigin::Maintenance,
                    );
                    factory.begin_host_state(&permit).await
                }
                UnitAuthorization::System(_) => {
                    return Err(ProtocolError::forbidden(
                        "a system unit authorizes only a series erase",
                    ));
                }
            }
            .map_err(unit_storage_error(|err| {
                ProtocolError::internal(err.to_string())
            }))?;
            self.session = Some(session);
        }
        self.session
            .as_mut()
            .ok_or_else(|| ProtocolError::internal("unit of work session missing after begin"))
    }

    /// The session a system unit's erase kept, for the erased owner's
    /// host-state commands (`Proxiima.HostState.commandAdmission`), the unit
    /// poisoned until the returned latch settles. Nothing else reaches it:
    /// [`Self::ensure_session`] refuses every unit that erased.
    fn erase_session(
        &mut self,
    ) -> Result<(&mut Box<dyn WriteSession>, MutationLatch<'_>), ProtocolError> {
        if self.poisoned {
            return Err(ProtocolError::internal(
                "unit of work failed or was interrupted mid-write; drop it or call commit to abort",
            ));
        }
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| ProtocolError::internal("the unit's erase kept no transaction"))?;
        self.poisoned = true;
        Ok((session, MutationLatch(&mut self.poisoned)))
    }

    /// The session for one storage mutation, the unit poisoned until the
    /// returned latch settles.
    async fn mutation_session(
        &mut self,
    ) -> Result<(&mut Box<dyn WriteSession>, MutationLatch<'_>), ProtocolError> {
        self.ensure_session().await?;
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| ProtocolError::internal("unit of work session missing after begin"))?;
        self.poisoned = true;
        Ok((session, MutationLatch(&mut self.poisoned)))
    }

    /// Answer a keyed write that was refused with `refusal`: with the first
    /// call's answer when `owner`'s request ledger holds `request`, else with
    /// the refusal. A repeat must replay whatever has happened since to the
    /// memories it names, and the write reads those before storage judges the
    /// key. Asked after the write, so a key claimed meanwhile counts.
    ///
    /// The refusal also stands for a caller who may not write `kind` on
    /// `owner`, and when the unit can no longer be read. The unit then knows
    /// the kind of a forgotten replay, as it does after its own writes.
    pub(crate) async fn replay_or<E: From<ProtocolError>>(
        &mut self,
        owner: &OwnerId,
        kind: MemoryKind,
        request: Option<&crate::RequestKey>,
        refusal: E,
    ) -> Result<crate::DerivedMemoryOutcome, E> {
        let Some(request) = request else {
            return Err(refusal);
        };
        let authz = self.authz()?;
        let Ok(permit) = self
            .engine
            .authorize_write(authz, owner, kind, Naming::Committed)
            .await
        else {
            return Err(refusal);
        };
        let request = request.clone().in_space(permit.key_space());
        let Ok(session) = self.ensure_session().await else {
            return Err(refusal);
        };
        let read = session
            .replayed_request(&request, permit.owner_write_permit())
            .await;
        match read {
            Ok(Some(replay)) => {
                if replay.forgotten {
                    self.replayed_forgotten
                        .push((replay.memory_id, kind.entity_kind()));
                }
                Ok(replay.into())
            }
            Err(conflict @ crate::storage::StorageError::IdempotencyConflict { .. }) => {
                Err(super::memory_authoring::map_derived_storage_error(conflict).into())
            }
            Ok(None) | Err(_) => Err(refusal),
        }
    }

    /// Append a typed derived row in this transaction, inferring its phase from readable origins.
    ///
    /// # Errors
    /// Returns authorization, provenance, schema, routing-policy, or storage errors.
    pub async fn derive_memory(
        &mut self,
        memory: crate::DerivedMemory,
    ) -> Result<crate::DerivedMemoryOutcome, ProtocolError> {
        let (item, forgotten_slot) = self.prepare_derived(memory).await?;
        self.write_prepared_derived(item, forgotten_slot).await
    }

    /// Prepare one derived item. When it names a slot that replayed a
    /// forgotten memory, the slot's kind is known from this unit and the
    /// slot is returned: the item must be a replay of its own earlier write,
    /// or it is refused as a source the caller does not read. The unit holds the item's
    /// write route guard from here until it commits or rolls back, so no
    /// cancelled write can release it while its jobs sit in the transaction.
    // `&mut self`: the unit holds a `dyn WriteSession`, which is Send but
    // not Sync, so a shared borrow held across an await is not Send.
    async fn prepare_derived(
        &mut self,
        memory: crate::DerivedMemory,
    ) -> Result<(PreparedDerived, Option<MemoryId>), ProtocolError> {
        let authz = self.authz()?;
        // A session already open holds a connection, which may be the
        // pool's last: the route's minimum is read in it.
        let session = self
            .session
            .as_mut()
            .map(|session| session.as_mut() as &mut dyn WriteSession);
        if self.replayed_forgotten.is_empty() {
            let (item, write_guard) = self
                .engine
                .prepare_derived_memory(
                    authz,
                    memory,
                    &self.written_kinds,
                    &self.written_goals,
                    session,
                )
                .await?;
            self.write_route_guards.push(write_guard);
            return Ok((item, None));
        }
        let kinds = self
            .written_kinds
            .iter()
            .chain(&self.replayed_forgotten)
            .copied()
            .collect::<Vec<_>>();
        let (item, write_guard) = self
            .engine
            .prepare_derived_memory(authz, memory, &kinds, &self.written_goals, session)
            .await?;
        self.write_route_guards.push(write_guard);
        let forgotten_slot = item
            .origins
            .iter()
            .chain(&item.references)
            .filter_map(|endpoint| endpoint.memory_id())
            .find(|id| self.replayed_forgotten.iter().any(|(seen, _)| seen == id));
        Ok((item, forgotten_slot))
    }

    /// Prepare a batch before opening the write transaction, then append every row.
    /// See `Proxiima.Embeddings.admissionOrder`. Drop without commit rolls
    /// back the batch and its jobs.
    /// Use sequential `derive_memory` calls when one result is an input to the next.
    ///
    /// # Errors
    /// Returns authorization, provenance, schema, routing-policy, or storage errors.
    pub async fn derive_memories(
        &mut self,
        memories: impl IntoIterator<Item = crate::DerivedMemory>,
    ) -> Result<Vec<crate::DerivedMemoryOutcome>, ProtocolError> {
        let mut prepared = Vec::new();
        for memory in memories {
            prepared.push(self.prepare_derived(memory).await?);
        }
        let mut outcomes = Vec::with_capacity(prepared.len());
        for (item, forgotten_slot) in prepared {
            outcomes.push(self.write_prepared_derived(item, forgotten_slot).await?);
        }
        Ok(outcomes)
    }

    /// Serialize this transaction against `key` (`pg_advisory_xact_lock`).
    ///
    /// # Errors
    ///
    /// Storage faults from the lock.
    pub async fn advisory_xact_lock(&mut self, key: i64) -> Result<(), ProtocolError> {
        self.exclusive_session(key).await.map(|_| ())
    }

    async fn exclusive_session(
        &mut self,
        key: i64,
    ) -> Result<&mut dyn WriteSession, ProtocolError> {
        let session = self.ensure_session().await?;
        session
            .advisory_xact_lock(key)
            .await
            .map_err(unit_storage_error(|err| {
                ProtocolError::internal(err.to_string())
            }))?;
        Ok(session.as_mut())
    }

    /// Serialize this transaction against `key` in shared mode
    /// (`pg_advisory_xact_lock_shared`).
    ///
    /// A fenced scope's writers take this; the scope's eraser takes the
    /// exclusive mode. Writers do not wait on each other, the erase waits
    /// for all of them, and every writer after it waits for the erase.
    /// [`Self::read_own_sidecar`] acquires its own exclusive lock.
    ///
    /// # Errors
    ///
    /// Storage faults from the lock.
    pub async fn advisory_xact_lock_shared(&mut self, key: i64) -> Result<(), ProtocolError> {
        self.ensure_session()
            .await?
            .advisory_xact_lock_shared(key)
            .await
            .map_err(unit_storage_error(|err| {
                ProtocolError::internal(err.to_string())
            }))
    }

    /// Read `owner`'s own sidecar rows inside THIS transaction.
    ///
    /// The unit acquires the exclusive transaction lock for `key` before
    /// reading. Use the same key for competing read/check/append operations
    /// and append through this unit, which keeps the lock through commit.
    ///
    /// `owner` goes through the same write gate as the append that follows
    /// it, and the resolved permit — not `read` — is what scopes the rows.
    /// A predicate can narrow the answer; nothing a caller passes widens it
    /// past the authorized owner. Read-only by construction — see
    /// [`SidecarSessionRead`] for both invariants.
    ///
    /// # Errors
    ///
    /// Authorization or storage faults, or a refusal when the table is not
    /// a registered memory sidecar or declares no owner column.
    pub async fn read_own_sidecar(
        &mut self,
        key: i64,
        owner: OwnerId,
        read: &SidecarSessionRead<'_>,
    ) -> Result<Vec<serde_json::Value>, ProtocolError> {
        let write_permit = self
            .engine
            .authorize_write(self.authz()?, &owner, MemoryKind::Fact, Naming::Committed)
            .await?;
        // `Proxiima.Admission.sidecarPreconditionOrder`.
        self.exclusive_session(key)
            .await?
            .read_own_sidecar(write_permit.owner_write_permit(), read)
            .await
            .map_err(unit_storage_error(|err| {
                ProtocolError::internal(err.to_string())
            }))
    }

    /// Current owned series head for a sidecar key, read inside THIS
    /// transaction.
    ///
    /// [`Engine::owned_series_handle`] answers the same question against the
    /// pool, which is the right thing before a unit of work is open and the
    /// wrong thing once one is: a lock the session holds does not cover a
    /// read that does not run in it.
    ///
    /// # Errors
    ///
    /// Authorization or storage faults, or a refusal when the table is not
    /// a registered memory sidecar.
    pub async fn owned_series_head_memory_id(
        &mut self,
        owner: OwnerId,
        schema_id: &SchemaId,
        sidecar_table: &str,
        columns: &[(&str, SidecarAtom)],
    ) -> Result<Option<MemoryId>, ProtocolError> {
        let write_permit = self
            .engine
            .authorize_write(self.authz()?, &owner, MemoryKind::Fact, Naming::Committed)
            .await?;
        self.ensure_session()
            .await?
            .owned_series_head_memory_id(
                write_permit.owner_write_permit(),
                schema_id,
                sidecar_table,
                columns,
            )
            .await
            .map_err(unit_storage_error(|err| {
                ProtocolError::internal(err.to_string())
            }))
    }

    /// Execute a typed, authorized host-owned state operation on this unit's
    /// existing write session.
    ///
    /// Owner authority is resolved through the same write gate as Fact
    /// ingest. Declared tables must be [`crate::SpiiceContract::state_surfaces`]
    /// bindings; unregistered participants and invalid bindings are refused
    /// before mutation. The Postgres backend then runs the command on the
    /// live transaction — host ops may run before or after a Fact write and
    /// see this unit's uncommitted rows. Other connections do not.
    ///
    /// A system unit admits commands only after
    /// [`Self::erase_own_series`] kept its transaction, and only of the owner
    /// it erased, so the host deletes its own rows about the erased series
    /// ([`SeriesEraseReceipt::series`]) atomically with the erase.
    ///
    /// # Errors
    ///
    /// Authorization, undeclared state-surface bindings, unregistered
    /// participants, or storage faults. A participant error poisons the
    /// unit: further writes fail and [`Self::commit`] refuses.
    pub async fn apply_host_state<C: HostStateCommand>(
        &mut self,
        command: C,
    ) -> Result<HostStateOutcome<C::Outcome>, ProtocolError> {
        // `Proxiima.HostState.commandAdmission`.
        let host_permit = match &self.authorization {
            UnitAuthorization::Ordinary(authz) => {
                let owner = command.owner();
                let permit = self
                    .engine
                    .authorize_write(*authz, &owner, MemoryKind::Fact, Naming::Committed)
                    .await?;
                self.engine
                    .validate_write_permit(permit.owner_write_permit())?;
                let descriptor = self
                    .engine
                    .storage()
                    .write_session
                    .host_state_descriptor()
                    .ok_or_else(|| {
                        ProtocolError::invalid_argument(
                            "host_state",
                            "no host-state participant is registered",
                        )
                    })?;
                validate_host_state_command::<C>(self.engine, descriptor)?;
                HostStateWritePermit::owner_authorized(
                    *permit.owner_write_permit().owner(),
                    C::PARTICIPANT_ID,
                    C::TABLES,
                    authz,
                )
            }
            UnitAuthorization::System(_) => {
                let Some(erased) = self.erased.filter(|_| self.session.is_some()) else {
                    return Err(ProtocolError::forbidden(
                        "a system unit admits host-state commands only on the transaction \
                         its erase kept",
                    ));
                };
                if command.owner() != erased {
                    return Err(ProtocolError::invalid_argument(
                        "host_state",
                        "host-state command owner is not the owner this unit erased",
                    ));
                }
                let descriptor = self
                    .engine
                    .storage()
                    .write_session
                    .host_state_descriptor()
                    .ok_or_else(|| {
                        ProtocolError::invalid_argument(
                            "host_state",
                            "no host-state participant is registered",
                        )
                    })?;
                validate_host_state_command::<C>(self.engine, descriptor)?;
                HostStateWritePermit::new(
                    erased,
                    C::PARTICIPANT_ID,
                    C::TABLES,
                    HostStateWriteOrigin::Maintenance,
                )
            }
            UnitAuthorization::GoalWork { .. } => {
                return Err(ProtocolError::forbidden(GOAL_WORK_ONLY));
            }
            UnitAuthorization::HostState {
                owner: fixed_owner,
                descriptor,
            } => {
                if command.owner() != *fixed_owner {
                    return Err(ProtocolError::invalid_argument(
                        "host_state",
                        "host-state command owner does not match this unit's owner",
                    ));
                }
                validate_host_state_command::<C>(self.engine, *descriptor)?;
                HostStateWritePermit::new(
                    *fixed_owner,
                    C::PARTICIPANT_ID,
                    C::TABLES,
                    HostStateWriteOrigin::Maintenance,
                )
            }
        };
        self.dispatch_host_state(&host_permit, command).await
    }

    /// Run an authorized host-state command on this unit's session.
    async fn dispatch_host_state<C: HostStateCommand>(
        &mut self,
        host_permit: &HostStateWritePermit,
        command: C,
    ) -> Result<HostStateOutcome<C::Outcome>, ProtocolError> {
        let request = HostStateRequest::from_command(command);
        // `Proxiima.HostState.dispatchLeavesUnitUsable`.
        // Poisoned after the session is live, before dispatch, so a cancelled
        // await after participant SQL cannot be followed by a silent commit.
        let (session, latch) = match self.authorization {
            UnitAuthorization::System(_) => self.erase_session()?,
            _ => self.mutation_session().await?,
        };
        let dispatched = session.apply_host_state(host_permit, request).await;
        let reply = match dispatched {
            Ok(reply) => {
                latch.settle();
                reply
            }
            // The latch stays unsettled: a participant fault poisons the unit.
            // A conflict the database detected under the participant, such as
            // a deadlock against a transfer (`Proxiima.Publication.originCheckOrder`),
            // is answered as every conflict in a unit is: the caller runs it again.
            Err(err) => {
                return Err(unit_storage_error(|err| {
                    super::errors::map_write_storage_error(
                        err,
                        "host_state",
                        "host-state participant not registered",
                    )
                })(err));
            }
        };
        match reply.downcast::<C::Outcome>() {
            Ok((kind, value)) => Ok(match kind {
                HostStateReplyKind::Permitted => HostStateOutcome::Permitted(value),
                HostStateReplyKind::AlreadyApplied => HostStateOutcome::AlreadyApplied(value),
                HostStateReplyKind::Refused => HostStateOutcome::Refused(value),
            }),
            Err(err) => {
                self.poisoned = true;
                Err(super::errors::map_write_storage_error(
                    err,
                    "host_state",
                    "host-state participant not registered",
                ))
            }
        }
    }

    /// Persist one typed observation in this transaction.
    /// The destination is authorized before any natural-key lookup.
    ///
    /// # Errors
    /// Returns authorization, schema, citation, reference, or storage errors.
    pub async fn ingest_fact<P: FactPayload + Clone>(
        &mut self,
        spec: FactWrite<'_, P>,
    ) -> Result<FactIngestOutcome, ProtocolError> {
        let authz = self.authz()?;
        let natural_key = self.engine.declares_natural_key(
            &P::schema_id(),
            crate::SchemaVersion::new(P::SCHEMA_VERSION),
        );
        let permit = self
            .engine
            .authorize_write(
                authz,
                &spec.owner,
                MemoryKind::Fact,
                spec.naming(natural_key),
            )
            .await?;
        self.ingest_fact_permitted(authz, permit, spec).await
    }

    /// Persist one conversation turn in this transaction, answering
    /// [`UtteranceIngestOutcome::Erased`] without poisoning the unit when the
    /// store remembers that its person deleted it or its conversation
    /// (`Proxiima.Erased.answers`).
    pub(crate) async fn ingest_utterance(
        &mut self,
        spec: FactWrite<'_, UtteranceV1>,
    ) -> Result<UtteranceIngestOutcome, ProtocolError> {
        let authz = self.authz()?;
        let natural_key = self.engine.declares_natural_key(
            &UtteranceV1::schema_id(),
            crate::SchemaVersion::new(UtteranceV1::SCHEMA_VERSION),
        );
        let permit = self
            .engine
            .authorize_write(
                authz,
                &spec.owner,
                MemoryKind::Fact,
                spec.naming(natural_key),
            )
            .await?;
        match Box::pin(self.ingest_fact_permitted_in_storage(authz, permit, spec)).await? {
            Ok(outcome) => Ok(UtteranceIngestOutcome::Stored(outcome)),
            Err(crate::StorageError::Refused {
                rule: crate::StorageRule::UtteranceErased,
                ..
            }) => Ok(UtteranceIngestOutcome::Erased),
            Err(err) => Err(unit_storage_error(super::errors::map_fact_ingest_error)(
                err,
            )),
        }
    }

    /// Persist one Fact whose destination `permit` already authorized.
    async fn ingest_fact_permitted<P: FactPayload + Clone>(
        &mut self,
        authz: &AuthzContext,
        permit: super::pipeline::WritePermit,
        spec: FactWrite<'_, P>,
    ) -> Result<FactIngestOutcome, ProtocolError> {
        Box::pin(self.ingest_fact_permitted_in_storage(authz, permit, spec))
            .await?
            .map_err(unit_storage_error(super::errors::map_fact_ingest_error))
    }

    async fn ingest_fact_permitted_in_storage<P: FactPayload + Clone>(
        &mut self,
        authz: &AuthzContext,
        permit: super::pipeline::WritePermit,
        spec: FactWrite<'_, P>,
    ) -> Result<Result<FactIngestOutcome, crate::StorageError>, ProtocolError> {
        let references = self
            .engine
            .resolve_memory_targets(authz, &spec.refs, &self.written_kinds)
            .await?;
        let mut draft = FactWriteCommand {
            occurred_at: spec.observed_at,
            ..FactWriteCommand::from_payload(spec.source_id, spec.payload)
        }
        .with_additional_references(references)
        .with_handle(spec.handle.map(crate::SeriesHandle::into_inner));
        if let Some(request) = spec.request {
            draft = draft.request_key(request);
        }
        if let Some(citation) = spec.citation {
            draft = draft.with_citation(citation);
        }
        if let Some(language) = spec.lexical_language {
            draft = draft.with_lexical_language(Some(language));
        }
        let sidecars = [SidecarPayload::fact(spec.payload.clone())];
        let authorized = self
            .engine
            .authorize_fact_ingest_permitted_visible(
                authz,
                permit,
                draft,
                &sidecars,
                &self.written,
                &self.written_kinds,
            )
            .await?
            .reobserving_displaced(spec.reobserve_displaced)
            .requiring_head(spec.required_head);
        self.engine
            .validate_write_permit(authorized.owner_write_permit())?;
        // A session already open holds a connection, which may be the
        // pool's last: the route's minimum is read in it.
        let engine = self.engine;
        let (embedding_spaces, write_guard) = engine
            .embedding_spaces_for_fact(
                authorized.owner_write_permit(),
                authorized.draft(),
                self.session
                    .as_mut()
                    .map(|session| session.as_mut() as &mut dyn WriteSession),
            )
            .await?;
        self.write_route_guards.push(write_guard);
        let (session, latch) = self.mutation_session().await?;
        let ingested = session
            .ingest_authorized_fact(&authorized, &embedding_spaces)
            .await;
        latch.settle();
        let outcome = match ingested {
            Ok(outcome) => outcome,
            Err(err) => return Ok(Err(err)),
        };
        if !outcome.idempotent_replay {
            self.written.push(outcome.memory_id);
            self.written_kinds
                .push((outcome.memory_id, EntityKind::Fact));
            self.written_owners
                .push((outcome.memory_id, *authorized.permit().owner()));
        } else if outcome.forgotten {
            self.replayed_forgotten
                .push((outcome.memory_id, EntityKind::Fact));
        }
        Ok(Ok(outcome))
    }

    async fn write_prepared_derived(
        &mut self,
        item: PreparedDerived,
        forgotten_slot: Option<MemoryId>,
    ) -> Result<DerivedMemoryOutcome, ProtocolError> {
        let storage_req = item.storage_request();
        let (session, latch) = self.mutation_session().await?;
        let authored = session
            .author_derived(&storage_req, item.write_permit.owner_write_permit())
            .await;
        latch.settle();
        let outcome = authored.map_err(unit_storage_error(|err| {
            if let Some(slot) = forgotten_slot
                && matches!(
                    err,
                    crate::StorageError::ConstraintViolation(_)
                        | crate::StorageError::Refused {
                            rule: crate::StorageRule::DerivedMemoryPinsNothing
                                | crate::StorageRule::ClosedHandle,
                            ..
                        }
                )
            {
                // Not a replay of its own write: a new write naming a
                // forgotten slot reads it as absent, as any id does.
                return ProtocolError::source_not_found(slot);
            }
            super::errors::map_write_storage_error(
                err,
                "derived",
                "derived write referenced row not found",
            )
        }))?;
        // Citing a same-unit forgotten replay is allowed only when this item also replays.
        if let Some(slot) = forgotten_slot
            && !outcome.idempotent_replay
        {
            self.poisoned = true;
            return Err(ProtocolError::source_not_found(slot));
        }
        if !outcome.idempotent_replay {
            self.written.push(outcome.memory_id);
            self.written_kinds.push((outcome.memory_id, item.kind));
            self.written_owners
                .push((outcome.memory_id, *item.write_permit.owner()));
        } else if outcome.forgotten {
            self.replayed_forgotten.push((outcome.memory_id, item.kind));
        }
        Ok(DerivedMemoryOutcome {
            memory_id: outcome.memory_id,
            idempotent_replay: outcome.idempotent_replay,
            forgotten: outcome.forgotten,
            displaced: outcome.displaced,
            edge_count: outcome.edge_count,
            embedding_deferred: outcome.embedding_deferred,
        })
    }

    /// Authorize and persist one Goal create in this transaction.
    ///
    /// Uses the same typed request as [`Engine::create_goal`]. Earlier Memory
    /// writes in this transaction can supply motivation and evidence targets.
    ///
    /// # Errors
    ///
    /// Authorization or storage faults.
    pub async fn create_goal<P>(
        &mut self,
        request: GoalCreateRequest<P>,
    ) -> Result<GoalWriteOutcome, ProtocolError>
    where
        P: GoalPayload,
    {
        let permit = self
            .engine
            .authorize_goal_work(
                self.authz()?,
                &request.owner,
                naming::goal_create(&request, &self.written),
            )
            .await?;
        let request = self.engine.normalize_goal_request(request)?;
        self.create_goal_payload_authorized(request, None, &permit)
            .await
    }

    /// Internal episode/protocol adapter with an optional write-act fact.
    pub(crate) async fn create_goal_from_payload_write(
        &mut self,
        req: super::GoalCreatePayloadWriteRequest,
        write_act_t: Option<MemoryId>,
    ) -> Result<GoalWriteOutcome, ProtocolError> {
        let permit = self
            .engine
            .authorize_goal_work(
                self.authz()?,
                &req.owner,
                naming::goal_create_payload(&req, &self.written),
            )
            .await?;
        let req = super::GoalCreatePayloadWriteRequest {
            payload: self.engine.normalize_payload_write(req.payload)?,
            ..req
        };
        self.create_goal_payload_authorized(req, write_act_t, &permit)
            .await
    }

    /// The stored answer of an exact retry of a committed
    /// [`Self::create_goal_from_payload_write`], or `None` when the request has
    /// not committed. It reads no other store, so a caller looks it up before
    /// reading what a fresh write would need (`Proxiima.Goals.requestReplay`).
    pub(crate) async fn goal_create_replay(
        &mut self,
        req: &super::GoalCreatePayloadWriteRequest,
        write_act_t: Option<MemoryId>,
    ) -> Result<Option<GoalWriteOutcome>, ProtocolError> {
        let permit = self
            .engine
            .authorize_goal_work(
                self.authz()?,
                &req.owner,
                naming::goal_create_payload(req, &self.written),
            )
            .await?;
        let req = super::GoalCreatePayloadWriteRequest {
            payload: self.engine.normalize_payload_write(req.payload.clone())?,
            ..req.clone()
        };
        let atomic = self.create_goal_atomic(&req, write_act_t, &permit)?;
        self.resolve_goal_create_replay(&atomic, &permit).await
    }

    fn create_goal_atomic(
        &self,
        req: &super::GoalCreatePayloadWriteRequest,
        write_act_t: Option<MemoryId>,
        permit: &super::pipeline::WritePermit,
    ) -> Result<CreateGoalAtomicRequest<'a>, ProtocolError> {
        let draft = GoalDraft::active_from_payload_write(
            *permit.owner(),
            req.payload.clone(),
            req.topology.clone(),
            req.authorship.clone(),
            // `Proxiima.Authentication.systemHoldGrants` at `sharedKeys`.
            permit.key_space().goal_request(req.request_id.clone()),
        );
        let context = self
            .engine
            .goal_atomic_context(self.authz()?, req.author_self_perspective_id)?;
        Ok(CreateGoalAtomicRequest {
            draft,
            context,
            write_act_t,
        })
    }

    async fn resolve_goal_create_replay(
        &mut self,
        atomic: &CreateGoalAtomicRequest<'_>,
        permit: &super::pipeline::WritePermit,
    ) -> Result<Option<GoalWriteOutcome>, ProtocolError> {
        let replay = self
            .ensure_session()
            .await?
            .resolve_goal_replay(
                GoalReplayRequest::Create(atomic),
                permit.owner_write_permit(),
            )
            .await
            .map_err(unit_storage_error(
                super::goal_write::map_goal_storage_error,
            ))?;
        replay
            .map(|outcome| outcome.into_goal().map_err(ProtocolError::internal))
            .transpose()
    }

    async fn create_goal_payload_authorized(
        &mut self,
        req: super::GoalCreatePayloadWriteRequest,
        write_act_t: Option<MemoryId>,
        permit: &super::pipeline::WritePermit,
    ) -> Result<GoalWriteOutcome, ProtocolError> {
        let atomic = self.create_goal_atomic(&req, write_act_t, permit)?;
        if let Some(outcome) = self.resolve_goal_create_replay(&atomic, permit).await? {
            return Ok(outcome);
        }
        self.engine
            .validate_goal_topology_authorized_visible(
                self.authz()?,
                permit.owner(),
                &req.topology,
                &self.written,
            )
            .await?;
        self.validate_pending_goal_targets(&req, permit.owner())?;
        if req
            .author_self_perspective_id
            .is_none_or(|id| !self.written.contains(&id))
        {
            self.engine
                .author_self_perspective_authorized(self.authz()?, req.author_self_perspective_id)
                .await?;
        }
        let (session, latch) = self.mutation_session().await?;
        let created = session
            .create_goal(&atomic, permit.owner_write_permit())
            .await;
        latch.settle();
        let outcome = created.map_err(unit_storage_error(
            super::goal_write::map_goal_storage_error,
        ))?;
        if !outcome.idempotent_replay {
            self.written_goals.push((outcome.goal_id, *permit.owner()));
        }
        Ok(outcome)
    }

    fn validate_pending_goal_targets(
        &self,
        req: &super::GoalCreatePayloadWriteRequest,
        goal_owner: &OwnerId,
    ) -> Result<(), ProtocolError> {
        for motivation in req.topology.motivated_by() {
            let perspective = motivation.perspective_id();
            if let Some((_, owner)) = self
                .written_owners
                .iter()
                .find(|(id, _)| *id == perspective)
                && owner != goal_owner
            {
                return Err(ProtocolError::source_not_found(perspective));
            }
            if let Some((_, kind)) = self.written_kinds.iter().find(|(id, _)| *id == perspective)
                && *kind != EntityKind::Perspective
            {
                return Err(ProtocolError::invalid_argument(
                    "motivated_by",
                    "Goal motivation must reference a Perspective",
                ));
            }
        }
        for evidence in req.topology.evidence() {
            if let Some((_, kind)) = self
                .written_kinds
                .iter()
                .find(|(id, _)| *id == evidence.memory_id())
                && !matches!(kind, EntityKind::Fact | EntityKind::Abstraction)
            {
                return Err(ProtocolError::invalid_argument(
                    "evidence",
                    "Goal evidence must reference a Fact or Abstraction",
                ));
            }
        }
        if let Some(id) = req.author_self_perspective_id
            && let Some((_, kind)) = self
                .written_kinds
                .iter()
                .find(|(written, _)| *written == id)
            && *kind != EntityKind::Perspective
        {
            return Err(ProtocolError::invalid_argument(
                "author_self_perspective_id",
                "author self must reference a Perspective",
            ));
        }
        Ok(())
    }

    /// Forget one owned memory `t` in this transaction: mark it forgotten.
    ///
    /// Delegated one-shot forget is [`Engine::forget_memory`] (generic
    /// [`crate::EngineAuthority`]). This path is `AuthzContext` only.
    ///
    /// # Errors
    ///
    /// Authorization or storage faults.
    pub async fn forget(
        &mut self,
        owner: OwnerId,
        memory_id: MemoryId,
    ) -> Result<(), ProtocolError> {
        let write_permit = self
            .engine
            .authorize_write_limit(self.authz()?, &owner)
            .await?;
        let (session, latch) = self.mutation_session().await?;
        let forgotten = session
            .forget_memory(write_permit.owner_write_permit(), memory_id)
            .await;
        latch.settle();
        forgotten.map_err(unit_storage_error(|err| {
            super::errors::map_write_storage_error(err, "memory", "memory not found")
        }))
    }

    /// Hard-erase whole series of `spiice_id`'s own memory schemas under
    /// `owner` (docs/data-and-erasure.md).
    ///
    /// Every selected admission is expanded to its whole series, live and
    /// forgotten, and every series with a row referencing the set through a
    /// foreign key joins it: a reference to erased data is erased with it. A
    /// joined series is held to the same scope as a selected one, so a row of
    /// another spiice's schema refuses the erase.
    /// The effect per version is the physical erase the owner erase runs —
    /// sidecars, sketches, embeddings, heads, captured publications, the erase
    /// witness — and a cited blob goes with its last citer. Blob objects are
    /// enqueued here and destroyed after [`Self::commit`].
    ///
    /// Admission, all before the first delete:
    /// - `spiice_id` names a registered spiice other than core, and every
    ///   erased series is one of its Fact, Abstraction or Perspective schemas.
    ///   The host erases core's conversation turns with
    ///   [`Self::erase_conversation_turns`];
    /// - every version and every referencing row belongs to `owner`;
    /// - Admin on `owner` ([`Engine::unit_of_work`]) or the host's system
    ///   authority ([`Engine::system_unit_of_work`]);
    /// - inside a tool handler, the tool is one `spiice_id` declares
    ///   `destructive` in its contract;
    /// - a selection naming a schema names one of those; `SidecarEquals`
    ///   and `DeclaredBefore` read that schema's declared sidecar, name only
    ///   its columns, and `DeclaredBefore`'s is `timestamptz`;
    /// - at most [`MAX_ERASE_SERIES_PER_CALL`] series and
    ///   [`MAX_ERASE_VERSIONS_PER_CALL`] versions: an `Ids` selection over
    ///   the cap is refused, every other selection erases one page of its
    ///   closure, referrers first, and reports `more_remaining`.
    ///
    /// It must be the unit's first and only operation: the erase takes its
    /// locks before anything else in the transaction. [`EraseMode::DryRun`]
    /// runs the same path and rolls it back.
    ///
    /// # Errors
    /// [`SeriesEraseError::Refused`] names what put the selection out of
    /// scope; [`SeriesEraseError::Retryable`] asks for the unit to be run
    /// again; [`SeriesEraseError::Protocol`] for authorization, declaration
    /// and storage faults.
    pub async fn erase_own_series(
        &mut self,
        spiice_id: &str,
        owner: OwnerId,
        selection: SeriesSelection,
        mode: EraseMode,
    ) -> Result<SeriesEraseReceipt, SeriesEraseError> {
        self.unused_for_an_erase()?;
        let (contract, own_schemas, sidecar_table) =
            self.admit_series_erase(spiice_id, &selection)?;
        self.erase_series_page(
            contract.spiice_id,
            owner,
            &own_schemas,
            SeriesEraseSelection::Own(&selection),
            sidecar_table,
            mode,
        )
        .await
    }

    /// Hard-erase the conversation turns ([`crate::UtteranceV1`]) of `owner`
    /// that `selection` names, for the `cause` the host states: by `Ids`, by
    /// `SidecarEquals` on `conversation_id` for one conversation, or by
    /// [`SeriesSelection::ConversationTurnsBefore`]. Only the host's system
    /// authority ([`Engine::system_unit_of_work`]) is admitted.
    ///
    /// Scope, closure, pages, caps, locks and receipt are those of
    /// [`Self::erase_own_series`]. A row of any other schema that references a
    /// turn refuses the erase.
    ///
    /// The cause decides what the decisions of `owner` keep of the turns:
    ///
    /// - [`EraseCause::Aged`] changes no decision.
    /// - [`EraseCause::PersonDeleted`] takes the sentences out of every
    ///   version of the person's decisions, forgotten ones included, in the
    ///   commit that erases their turns. A selection of one whole conversation
    ///   also takes the sentences that stand in no stored turn, so repeat it
    ///   until [`SeriesEraseReceipt::more_remaining`] is false even where no
    ///   turn is left. An answer goes with its question. The decision itself
    ///   stays, and what other spaces were given stays with them. With
    ///   [`crate::GivenWords::TakeBack`] the page refuses with
    ///   [`SeriesEraseRefusalKind::GivenWordsRemain`] while another space
    ///   holds a sentence that goes with it.
    ///
    /// Repeating an erase with the same cause changes nothing further.
    ///
    /// # Errors
    /// As [`Self::erase_own_series`].
    pub async fn erase_conversation_turns(
        &mut self,
        owner: OwnerId,
        selection: SeriesSelection,
        cause: EraseCause,
        mode: EraseMode,
    ) -> Result<SeriesEraseReceipt, SeriesEraseError> {
        self.unused_for_an_erase()?;
        // `Proxiima.ErasureExport.admitSeriesSchema`.
        if !matches!(self.authorization, UnitAuthorization::System(_)) {
            return Err(ProtocolError::forbidden(CORE_CLOSED).into());
        }
        let (own_schemas, sidecar_table) = admit_turn_selection(&selection)?;
        self.erase_series_page(
            crate::spiice::SPIICE_0.spiice_id,
            owner,
            &own_schemas,
            SeriesEraseSelection::ConversationTurns(&selection, cause),
            sidecar_table,
            mode,
        )
        .await
    }

    // `Proxiima.ErasureExport.seriesTransaction`.
    fn unused_for_an_erase(&self) -> Result<(), ProtocolError> {
        if self.poisoned || self.erased.is_some() || self.session.is_some() {
            return Err(ProtocolError::invalid_argument(
                "unit_of_work",
                "an erase must be the first and only operation of its unit",
            ));
        }
        Ok(())
    }

    pub(super) async fn erase_series_page(
        &mut self,
        spiice_id: &'static str,
        owner: OwnerId,
        own_schemas: &[String],
        selection: SeriesEraseSelection<'_>,
        sidecar_table: Option<&str>,
        mode: EraseMode,
    ) -> Result<SeriesEraseReceipt, SeriesEraseError> {
        let permit = authorize_series_erase(self.engine, &self.authorization, owner).await?;
        let request = SeriesEraseRequest {
            own_schemas,
            selection,
            sidecar_table,
            max_series: MAX_ERASE_SERIES_PER_CALL,
            max_versions: MAX_ERASE_VERSIONS_PER_CALL,
            mode,
        };
        // Spent from here on, whatever the outcome: the session below is the
        // erase's, and nothing else may run on it.
        self.erased = Some(*permit.owner());
        // An empty id list is authorized and answered here. It erases
        // nothing, so it takes no lock: a caller paging through a scope asks
        // with an empty page to learn it may erase at all.
        let report = if selection.is_empty() {
            SeriesEraseReport::default()
        } else {
            let mut session = self
                .engine
                .storage()
                .write_session
                .begin_series_erase(&permit)
                .await
                .map_err(erase_storage_error)?;
            let outcome = session
                .erase_series(&permit, &request)
                .await
                .map_err(erase_storage_error)?;
            let report = match outcome {
                SeriesEraseOutcome::Erased(report) => report,
                SeriesEraseOutcome::Refused(refusal) => {
                    return Err(SeriesEraseError::Refused(refusal));
                }
            };
            // `Proxiima.ErasureExport.seriesTransaction`. Dropping the dry-run session rolls it back.
            if mode == EraseMode::Erase {
                self.session = Some(session);
            }
            report
        };
        Ok(SeriesEraseReceipt {
            spiice_id,
            owner: *permit.owner(),
            mode,
            series_erased: count_u64(report.series.len()),
            series: report.series,
            versions_erased: count_u64(report.versions.len()),
            versions: report.versions,
            referencing_series: report.referencing_series,
            blobs_removed: report.blobs_removed,
            cold_objects_pending: report.cold_objects_pending,
            dangling_pins: report.dangling_pins,
            more_remaining: report.more_remaining,
        })
    }

    /// Commit the transaction. Further methods fail.
    ///
    /// # Errors
    ///
    /// Storage commit faults.
    // `Proxiima.Admission.commitsUnit`.
    pub async fn commit(mut self) -> Result<(), ProtocolError> {
        if self.poisoned {
            self.session.take();
            return Err(ProtocolError::internal(
                "unit of work failed or was interrupted mid-write; the transaction was not committed",
            ));
        }
        let Some(session) = self.session.take() else {
            return Ok(());
        };
        session.commit().await.map_err(commit_storage_error)
    }
}

/// Every storage failure on a unit's session answers through here: a
/// conflict the database detected takes [`commit_storage_error`], wherever in
/// the unit it arises, and every other failure takes the verb's `otherwise`.
/// `Proxiima.HostState.unitRetriedWhole`.
pub(in crate::engine) fn unit_storage_error(
    otherwise: impl FnOnce(crate::storage::StorageError) -> ProtocolError,
) -> impl FnOnce(crate::storage::StorageError) -> ProtocolError {
    move |err| match err {
        err @ crate::storage::StorageError::Retryable(_) => commit_storage_error(err),
        other => otherwise(other),
    }
}

/// A unit commits once and cannot replay its writes, so the caller re-runs
/// the whole unit. Commit-time holder and space caps keep their own codes; a conflict the
/// database detected (a deadlock between two units that lock the same
/// holders' cap rows in opposite orders, a serialization failure, or one a
/// write, a lock or a host-state participant met before the commit) is
/// declared backpressure, which a caller retries, not an internal fault. A
/// cap row is locked when each series reconciles at commit, in queue order,
/// so the locks cannot be taken in holder order beforehand.
pub(super) fn commit_storage_error(err: crate::storage::StorageError) -> ProtocolError {
    if let Some(refusal) = super::errors::cap_refusal(&err) {
        return refusal;
    }
    if let Some(refusal) = super::errors::goal_head_refusal(&err) {
        return refusal;
    }
    match err {
        crate::storage::StorageError::Retryable(message) => ProtocolError::capacity_exhausted(
            format!("the unit conflicted with another writer; run the unit again: {message}"),
        ),
        // The caller's current Group role no longer admits a write of the unit.
        crate::storage::StorageError::Forbidden(message) => ProtocolError::forbidden(message),
        other => ProtocolError::internal(other.to_string()),
    }
}

impl UnitOfWork<'_> {
    /// The declaration half of [`Self::erase_own_series`]: the named spiice,
    /// the calling tool, and the selection's own shape. Nothing here reads
    /// storage. Answers the contract, its own memory schemas, and the
    /// sidecar table a sidecar selection reads.
    fn admit_series_erase(
        &self,
        spiice_id: &str,
        selection: &SeriesSelection,
    ) -> Result<
        (
            &'static crate::SpiiceContract,
            Vec<String>,
            Option<&'static str>,
        ),
        SeriesEraseError,
    > {
        let contract = self
            .engine
            .registry()
            .spiice_contract(spiice_id)
            .ok_or_else(|| {
                ProtocolError::invalid_argument(
                    "spiice",
                    format!("{spiice_id} is not a registered spiice"),
                )
            })?;
        // `Proxiima.ErasureExport.admitSeriesSchema`: core's turns have a verb
        // of their own, which asks for the cause.
        if contract.is_core() {
            return Err(ProtocolError::forbidden(CORE_CLOSED).into());
        }
        let own_schemas = own_memory_schemas(contract);
        // The calling action's own effect, stamped by the registration's
        // call wrapper, and a tool the named spiice's contract lists — so a
        // destructive tool of one spiice cannot erase another's series.
        // `Proxiima.ErasureExport.seriesScope`.
        if let UnitAuthorization::Ordinary(authz) = self.authorization
            && let Some(tool) = authz.invoking_tool()
            && !(tool.effect.is_some_and(ToolEffect::is_destructive)
                && contract
                    .tools
                    .iter()
                    .any(|declared| declared.wire_name == tool.name))
        {
            return Err(ProtocolError::forbidden(format!(
                "tool {} is not a destructive tool of spiice {spiice_id}, so it cannot erase",
                tool.name
            ))
            .into());
        }
        admit_id_count(selection)?;
        if let Some(schema) = selection.schema()
            && !own_schemas.iter().any(|own| own == schema)
        {
            return Err(SeriesEraseError::Refused(SeriesEraseRefusal {
                kind: SeriesEraseRefusalKind::ForeignSchema,
                offending: vec![format!("schema={schema}")],
            }));
        }
        let sidecar_table = match selection {
            SeriesSelection::Ids(_)
            | SeriesSelection::AdmittedBefore { .. }
            | SeriesSelection::OccurredBefore { .. }
            | SeriesSelection::ConversationTurnsBefore { .. }
            | SeriesSelection::ConversationTurnsUntil { .. } => None,
            SeriesSelection::SidecarEquals { predicates, .. } if predicates.is_empty() => {
                return Err(ProtocolError::invalid_argument(
                    "selection",
                    "SidecarEquals needs at least one column predicate; \
                     AdmittedBefore selects a schema's series by age",
                )
                .into());
            }
            SeriesSelection::SidecarEquals { schema, .. }
            | SeriesSelection::DeclaredBefore { schema, .. } => {
                Some(own_sidecar_table(contract, schema)?)
            }
        };
        Ok((contract, own_schemas, sidecar_table))
    }
}

/// The authority half of [`UnitOfWork::erase_own_series`]: Admin on
/// `owner`, or the host's system authority.
///
/// A free function over the unit's parts, not a method: the future must be
/// `Send` for a tool handler to await it, and `&UnitOfWork` is not.
async fn authorize_series_erase(
    engine: &Engine,
    authorization: &UnitAuthorization<'_>,
    owner: OwnerId,
) -> Result<crate::storage_ports::OwnerWritePermit, SeriesEraseError> {
    // `Proxiima.ErasureExport.seriesAuthority`.
    let permit = match *authorization {
        UnitAuthorization::Ordinary(authz) => engine.authorize_owner_admin(authz, &owner).await?,
        UnitAuthorization::System(authority) => {
            return system_erase_permit(engine, authority, owner).await;
        }
        UnitAuthorization::HostState { .. } => {
            return Err(ProtocolError::forbidden(
                "host-state unit does not authorize erase_own_series",
            )
            .into());
        }
        UnitAuthorization::GoalWork { .. } => {
            return Err(ProtocolError::forbidden(GOAL_WORK_ONLY).into());
        }
    };
    let permit = permit.into_owner_write();
    engine.validate_write_permit(&permit)?;
    Ok(permit)
}

/// The host's own authority over the rows of `owner` that it erases.
pub(super) async fn system_erase_permit(
    engine: &Engine,
    authority: &SystemAuthority,
    owner: OwnerId,
) -> Result<crate::storage_ports::OwnerWritePermit, SeriesEraseError> {
    let authz = AuthzContext::for_system(authority, system_erase_roles(owner));
    let permit = engine
        .authorize_owner_admin(&authz, &owner)
        .await?
        .into_owner_write();
    engine.validate_write_permit(&permit)?;
    Ok(permit)
}

const CORE_CLOSED: &str = "core schemas are erased only by the owner and source-scope erases, and conversation \
     turns by the host's erase_conversation_turns";

/// The one schema an erase of conversation turns may reach, and the sidecar
/// table `selection` reads. Refuses a selection that does not say which turns
/// it means.
// `Proxiima.ErasureExport.admitTurnErase`.
pub(super) fn admit_turn_selection(
    selection: &SeriesSelection,
) -> Result<(Vec<String>, Option<&'static str>), SeriesEraseError> {
    if !selection.names_conversation_turns() {
        return Err(ProtocolError::forbidden(CORE_CLOSED).into());
    }
    if let SeriesSelection::ConversationTurnsUntil {
        conversation_id, ..
    } = selection
        && conversation_id.trim().is_empty()
    {
        return Err(ProtocolError::invalid_argument(
            "selection",
            "conversation_id must be non-empty",
        )
        .into());
    }
    admit_id_count(selection)?;
    let sidecar_table = match selection {
        SeriesSelection::SidecarEquals { .. } => UtteranceV1::sidecar_table(),
        _ => None,
    };
    Ok((vec![UtteranceV1::SCHEMA_ID.to_owned()], sidecar_table))
}

fn admit_id_count(selection: &SeriesSelection) -> Result<(), SeriesEraseError> {
    match selection {
        SeriesSelection::Ids(ids) if ids.len() > MAX_ERASE_VERSIONS_PER_CALL => {
            Err(SeriesEraseError::Refused(SeriesEraseRefusal {
                kind: SeriesEraseRefusalKind::OverCap,
                offending: vec![format!(
                    "ids={} (max {MAX_ERASE_VERSIONS_PER_CALL})",
                    ids.len()
                )],
            }))
        }
        _ => Ok(()),
    }
}

/// The Fact, Abstraction and Perspective schema ids a spiice declares:
/// the only series its erase may reach.
pub(super) fn own_memory_schemas(contract: &crate::SpiiceContract) -> Vec<String> {
    use crate::verbs::schema::PayloadKind;
    let mut schemas: Vec<String> = contract
        .schemas
        .iter()
        .filter(|schema| {
            matches!(
                schema.kind,
                PayloadKind::Fact | PayloadKind::Abstraction | PayloadKind::Perspective
            )
        })
        .map(|schema| schema.id.render())
        .collect();
    schemas.sort_unstable();
    schemas.dedup();
    schemas
}

/// The sidecar table `schema` declares in `contract`: the one table a
/// sidecar selection reads.
fn own_sidecar_table(
    contract: &crate::SpiiceContract,
    schema: &crate::SchemaId,
) -> Result<&'static str, ProtocolError> {
    contract
        .schemas
        .iter()
        .filter(|declared| declared.id.render() == schema.as_str())
        .find_map(|declared| declared.sidecar_table)
        .ok_or_else(|| {
            ProtocolError::invalid_argument(
                "selection",
                format!(
                    "schema {} declares no sidecar table to select by",
                    schema.as_str()
                ),
            )
        })
}

/// The roles a system erase context carries: exactly `owner`, at the role
/// that writes Goals (Admin).
///
/// Admin granted by the host's system authority, under a subject that is no
/// user: the owner is never the subject's own id, whatever the registry calls
/// it.
fn system_erase_roles(owner: OwnerId) -> crate::access::OwnerRoles {
    use crate::access::{OwnerRoles, Role};
    OwnerRoles::scoped_to(crate::UserId::new(uuid::Uuid::nil()), owner, Role::admin())
}

/// A transient storage fault is the caller's to retry; everything else is
/// the unit's failure.
pub(super) fn erase_storage_error(err: crate::storage::StorageError) -> SeriesEraseError {
    match err {
        crate::storage::StorageError::Retryable(message) => SeriesEraseError::Retryable(message),
        other => SeriesEraseError::Protocol(super::errors::map_write_storage_error(
            other,
            "selection",
            "erase target not found",
        )),
    }
}

impl HostStateUnitOfWork<'_> {
    /// Execute a command for this unit's fixed owner and captured participant.
    ///
    /// # Errors
    /// Returns before storage access for an owner, participant, or table
    /// mismatch. Participant faults poison this unit and prevent commit.
    pub async fn apply_host_state<C: HostStateCommand>(
        &mut self,
        command: C,
    ) -> Result<HostStateOutcome<C::Outcome>, ProtocolError> {
        self.inner.apply_host_state(command).await
    }

    /// Commit this host-state-only unit.
    ///
    /// # Errors
    /// Returns a storage fault or refuses a unit poisoned by participant
    /// failure/cancellation.
    pub async fn commit(self) -> Result<(), ProtocolError> {
        self.inner.commit().await
    }
}

const GOAL_WORK_ONLY: &str =
    "a Goal work unit writes only its Goal work commands and the Facts they declare";

impl GoalWorkUnitOfWork<'_> {
    /// Apply one [`GoalWorkCommand`] on this unit's Goal, then write the
    /// Facts it declares (`facts`, each on the Goal's owner) when the
    /// command was [`HostStateOutcome::Permitted`]. Each write is admitted
    /// by the Goal work gate on the owner, never by the Fact write ceiling,
    /// and storage holds the owner fence and resolves the membership again
    /// where the unit begins.
    ///
    /// # Errors
    /// Refuses a command of another owner or Goal, and a Fact on another
    /// owner, with a pin or with a citation, before any write; a caller who works no Goal of the owner, and
    /// a Goal storage does not find for that owner and caller. Participant
    /// faults poison this unit and prevent commit.
    pub async fn apply_goal_work<C: GoalWorkCommand>(
        &mut self,
        command: C,
        facts: impl IntoIterator<Item = FactWrite<'_, C::Fact>>,
    ) -> Result<GoalWorkOutcome<C::Outcome>, ProtocolError> {
        if self.incomplete {
            return Err(ProtocolError::internal(GOAL_WORK_INCOMPLETE));
        }
        let UnitAuthorization::GoalWork { authz, owner, goal } = self.inner.authorization else {
            return Err(ProtocolError::internal(
                "a Goal work unit lost its authority",
            ));
        };
        if command.owner() != owner || command.goal() != goal {
            return Err(ProtocolError::invalid_argument(
                "goal",
                "a Goal work command names this unit's owner and Goal",
            ));
        }
        let facts: Vec<_> = facts.into_iter().collect();
        if facts.iter().any(|fact| fact.owner != owner) {
            return Err(ProtocolError::invalid_argument(
                "owner",
                "a Goal work command declares Facts on its Goal's owner only",
            ));
        }
        // `Proxiima.GoalCollaboration.companionFactsAdmitted`.
        if facts
            .iter()
            .any(|fact| !fact.refs.is_empty() || fact.citation.is_some())
        {
            return Err(ProtocolError::invalid_argument(
                "refs",
                "a Goal work Fact pins no memory and cites no object",
            ));
        }
        let engine = self.inner.engine;
        let permit = engine
            .authorize_goal_work(authz, &owner, Naming::Committed)
            .await?;
        engine.validate_write_permit(permit.owner_write_permit())?;
        let descriptor = engine
            .storage()
            .write_session
            .host_state_descriptor()
            .ok_or_else(|| {
                ProtocolError::invalid_argument(
                    "host_state",
                    "no host-state participant is registered",
                )
            })?;
        validate_host_state_command::<C>(engine, descriptor)?;
        let host_permit = HostStateWritePermit::owner_authorized(
            *permit.owner_write_permit().owner(),
            C::PARTICIPANT_ID,
            C::TABLES,
            authz,
        );
        let state = self
            .inner
            .dispatch_host_state(&host_permit, command)
            .await?;
        let mut written = Vec::new();
        if matches!(state, HostStateOutcome::Permitted(_)) {
            // The command and its Facts land together or not at all.
            self.incomplete = true;
            for fact in facts {
                // `Causa.request_may_write_goal_work`.
                let permit = engine
                    .authorize_goal_work(authz, &owner, Naming::Committed)
                    .await?;
                written.push(
                    self.inner
                        .ingest_fact_permitted(authz, permit, fact)
                        .await?,
                );
            }
            self.incomplete = false;
        }
        Ok(GoalWorkOutcome {
            state,
            facts: written,
        })
    }

    /// Commit this Goal work unit.
    ///
    /// # Errors
    /// Returns a storage fault or refuses a unit poisoned by participant
    /// failure/cancellation, or one whose command landed without all of its
    /// Facts.
    pub async fn commit(self) -> Result<(), ProtocolError> {
        if self.incomplete {
            return Err(ProtocolError::internal(GOAL_WORK_INCOMPLETE));
        }
        self.inner.commit().await
    }
}

const GOAL_WORK_INCOMPLETE: &str =
    "a Goal work command was applied without all of its Facts; the unit was not committed";

impl std::fmt::Debug for GoalWorkUnitOfWork<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoalWorkUnitOfWork")
            .field("inner", &self.inner)
            .field("incomplete", &self.incomplete)
            .finish()
    }
}

/// Keeps its unit poisoned while one storage mutation is awaited. A
/// mutation whose future is dropped mid-await never settles it, so the unit
/// refuses every later write and [`UnitOfWork::commit`]: whatever the
/// interrupted mutation left in the transaction only rolls back.
#[must_use = "settle the latch once the mutation's await returned"]
struct MutationLatch<'u>(&'u mut bool);

impl MutationLatch<'_> {
    /// The mutation's await returned, `Ok` or a typed error: the unit is
    /// usable again.
    fn settle(self) {
        *self.0 = false;
    }
}

impl Drop for UnitOfWork<'_> {
    fn drop(&mut self) {
        self.session.take();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::authz::SystemAuthority;
    use crate::spiice::contract::{
        CounterRule, EraseRule, ExportRule, ForgetRule, KeyShape, ProjectionDecl, SpiiceContract,
        Surface, TransferRule,
    };
    use crate::storage::StorageError;
    use crate::storage_ports::{
        HostStateCommand, HostStateParticipantDescriptor, HostStateParticipantId, StateSurfaceName,
        StoragePorts, WriteSession, WriteSessionFactory,
    };
    use crate::{Engine, OwnerId, UserId};

    const PARTICIPANT_ID: HostStateParticipantId = HostStateParticipantId::new("host_state_test");
    const STATE_TABLE: StateSurfaceName = StateSurfaceName::new("host_state_test.state");
    const STATE_TABLES: &[StateSurfaceName] = &[STATE_TABLE];
    const DESCRIPTOR: HostStateParticipantDescriptor =
        HostStateParticipantDescriptor::new(PARTICIPANT_ID, STATE_TABLES);
    const STATE_SURFACES: &[Surface] = &[Surface {
        table: "host_state_test.state",
        key: KeyShape::OwnerId,
        owner_column: Some("owner_id"),
        transfer: TransferRule::StaysOnKey,
        erase: EraseRule::ByOwner,
        export: ExportRule::Rows,
        import: crate::spiice::ImportRule::Taken,
        forget: ForgetRule::Keep {
            why: "a host-state test surface is not a memory sidecar",
        },
        lexical_language_column: None,
        counter: CounterRule::Uncounted {
            why: "the test surface is outside owner-erase receipts",
        },
        completeness: None,
    }];
    static HOST_STATE_TEST_CONTRACT: SpiiceContract = SpiiceContract {
        retired_facts: &[],
        spiice_id: "host_state_test",
        ordinal: 97,
        schemas: &[],
        state_surfaces: STATE_SURFACES,
        scopes: &[],
        kernel_surfaces: &[],
        tools: &[],
        resources: &[],
        projection: ProjectionDecl::None {
            why: "the host-state test spiice has no search surface",
        },
        bespoke_erase_legs: &[],
        bespoke_transfer_legs: &[],
        evolutions: &[],
    };

    struct EmptyTablesCommand {
        owner: OwnerId,
    }

    impl HostStateCommand for EmptyTablesCommand {
        const PARTICIPANT_ID: HostStateParticipantId = PARTICIPANT_ID;
        const TABLES: &'static [StateSurfaceName] = &[];
        type Outcome = ();

        fn owner(&self) -> OwnerId {
            self.owner
        }
    }

    pub(crate) struct BeginSpyFactory {
        pub(crate) begin_calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl WriteSessionFactory for BeginSpyFactory {
        fn host_state_descriptor(&self) -> Option<HostStateParticipantDescriptor> {
            Some(DESCRIPTOR)
        }

        async fn begin_series_erase(
            &self,
            _permit: &crate::storage_ports::OwnerWritePermit,
        ) -> Result<Box<dyn WriteSession>, StorageError> {
            self.begin_calls.fetch_add(1, Ordering::SeqCst);
            Err(StorageError::Unavailable(
                "the begin spy must not open a session".to_owned(),
            ))
        }

        async fn begin(
            &self,
            _scope: Option<&crate::OwnerScope>,
        ) -> Result<Box<dyn WriteSession>, StorageError> {
            self.begin_calls.fetch_add(1, Ordering::SeqCst);
            Err(StorageError::Unavailable(
                "the begin spy must not open a session".to_owned(),
            ))
        }
    }

    fn engine(begin_calls: Arc<AtomicUsize>) -> (Engine, SystemAuthority) {
        engine_with(Arc::new(BeginSpyFactory { begin_calls }))
    }

    fn engine_with(
        factory: crate::storage_ports::WriteSessionFactoryHandle,
    ) -> (Engine, SystemAuthority) {
        let mut registry = crate::SpiiceRegistry::new();
        registry
            .try_add_contract(&HOST_STATE_TEST_CONTRACT)
            .expect("the host-state test contract registers");
        Engine::new_with_system_authority(
            registry
                .try_freeze()
                .expect("the host-state test registry must freeze"),
            StoragePorts::rejecting_with_write_session(factory),
            crate::publication::PublicationConfig::default(),
        )
        .expect("the host-state test engine assembles")
    }

    #[test]
    fn foreign_engine_maintenance_authority_is_rejected_before_storage_begin() {
        let issuer_begins = Arc::new(AtomicUsize::new(0));
        let (issuer, system) = engine(issuer_begins.clone());
        let authority = issuer
            .host_state_maintenance_authority(&system)
            .expect("the issuer's descriptor is valid")
            .expect("the test backend has a host-state participant");

        let foreign_begins = Arc::new(AtomicUsize::new(0));
        let (foreign_engine, _) = engine(foreign_begins.clone());
        let err = foreign_engine
            .host_state_unit_of_work(&authority, OwnerId::from(UserId::new(uuid::Uuid::nil())))
            .expect_err("another engine boot cannot accept the authority");

        assert!(err.to_string().contains("different engine"));
        assert_eq!(issuer_begins.load(Ordering::SeqCst), 0);
        assert_eq!(foreign_begins.load(Ordering::SeqCst), 0);
    }

    #[derive(Clone, Copy, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum EraseRoute {
        OwnerAdmin,
        System,
        HostState,
        GoalWork,
    }

    /// Whose schema the erase names (`Proxiima.ErasureExport.SeriesSchema`).
    #[derive(Clone, Copy, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum ErasedSchema {
        Spiice,
        ConversationTurn,
        OtherCore,
    }

    /// How it says which turns it means (`Proxiima.ErasureExport.TurnSelection`).
    #[derive(Clone, Copy, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum ErasedTurns {
        Ids,
        OneConversation,
        AgeKeepingConversations,
        Age,
        OtherValue,
    }

    /// The calls the ledger decides on, each with its answer.
    fn ledger_erase_calls() -> Vec<(
        EraseRoute,
        &'static str,
        crate::verbs::own_erase::SeriesSelection,
        bool,
    )> {
        use super::{UtteranceV1, own_memory_schemas};
        use crate::FactPayload as _;
        use crate::verbs::own_erase::SeriesSelection;
        use crate::verbs::query::SidecarAtom;

        #[derive(serde::Deserialize)]
        struct Vector<In> {
            #[serde(rename = "in")]
            input: In,
            out: bool,
        }

        fn equals(schema: &str, column: &str) -> SeriesSelection {
            SeriesSelection::SidecarEquals {
                schema: crate::SchemaId::new(schema.to_owned()),
                predicates: vec![(column.to_owned(), SidecarAtom::Text("harbour".into()))],
            }
        }

        fn by_age(schema: &str) -> Vec<SeriesSelection> {
            let schema = crate::SchemaId::new(schema.to_owned());
            let cutoff = time::OffsetDateTime::now_utc();
            vec![
                SeriesSelection::AdmittedBefore {
                    schema: schema.clone(),
                    cutoff,
                },
                SeriesSelection::OccurredBefore {
                    schema: schema.clone(),
                    cutoff,
                },
                SeriesSelection::DeclaredBefore {
                    schema,
                    column: "said_at".into(),
                    cutoff,
                },
            ]
        }

        let ids = || SeriesSelection::Ids(vec![crate::MemoryId::new(uuid::Uuid::now_v7())]);
        let turn = UtteranceV1::SCHEMA_ID;
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let schemas: Vec<Vector<(EraseRoute, ErasedSchema)>> =
            serde_json::from_value(vectors["Proxiima.ErasureExport.admitSeriesSchema"].clone())
                .expect("the ledger emits the schemas open to each route");
        let turns: Vec<Vector<(EraseRoute, ErasedTurns)>> =
            serde_json::from_value(vectors["Proxiima.ErasureExport.admitTurnErase"].clone())
                .expect("the ledger emits the turn selections open to each route");
        assert_eq!((schemas.len(), turns.len()), (12, 20));

        let mut calls = Vec::new();
        for Vector { input, out } in schemas {
            let (route, schema) = input;
            match schema {
                ErasedSchema::Spiice => {
                    calls.push((route, HOST_STATE_TEST_CONTRACT.spiice_id, ids(), out));
                }
                ErasedSchema::ConversationTurn => calls.push((route, "core", ids(), out)),
                ErasedSchema::OtherCore => {
                    for other in own_memory_schemas(&crate::spiice::SPIICE_0) {
                        if other != turn {
                            calls.push((route, "core", equals(&other, "conversation_id"), out));
                            let aged = by_age(&other).into_iter();
                            calls.extend(aged.map(|selection| (route, "core", selection, out)));
                        }
                    }
                }
            }
        }
        for Vector { input, out } in turns {
            let (route, selection) = input;
            let selections = match selection {
                ErasedTurns::Ids => vec![ids()],
                ErasedTurns::OneConversation => vec![
                    equals(turn, "conversation_id"),
                    SeriesSelection::ConversationTurnsUntil {
                        conversation_id: "conversation_id".into(),
                        erasure: crate::ConversationErasure {
                            until: crate::MemoryId::new(uuid::Uuid::now_v7()),
                            said_until: time::OffsetDateTime::UNIX_EPOCH,
                        },
                    },
                ],
                ErasedTurns::AgeKeepingConversations => {
                    vec![SeriesSelection::ConversationTurnsBefore {
                        cutoff: time::OffsetDateTime::now_utc(),
                        kept_conversations: Vec::new(),
                    }]
                }
                ErasedTurns::Age => by_age(turn),
                ErasedTurns::OtherValue => vec![equals(turn, "speaker")],
            };
            calls.extend(
                selections
                    .into_iter()
                    .map(|made| (route, "core", made, out)),
            );
        }
        calls
    }

    /// Replays `Proxiima.ErasureExport.admitSeriesSchema` and
    /// `Proxiima.ErasureExport.admitTurnErase` on the call itself: an admitted
    /// erase begins its session and a refused one does not
    /// (`Proxiima.ErasureExport.only_the_host_erases_a_core_series_and_only_a_turn`,
    /// `Proxiima.ErasureExport.a_spiice_series_follows_the_erase_authority`,
    /// `Proxiima.ErasureExport.no_turn_is_erased_by_age_alone`,
    /// `Proxiima.ErasureExport.the_host_says_which_turns_it_erases`).
    #[tokio::test]
    async fn a_series_erase_reaches_what_the_ledger_opens_to_its_authority() {
        use super::UnitAuthorization;
        use crate::verbs::own_erase::{EraseCause, EraseMode};
        use crate::{AuthPath, AuthzContext};

        let begins = Arc::new(AtomicUsize::new(0));
        let (engine, system) = engine(begins.clone());
        let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        let authz = AuthzContext::single_owner(&owner, AuthPath::HostBearer);
        for (route, spiice, selection, out) in ledger_erase_calls() {
            let mut unit = engine.unit_of_work(&authz).await.expect("a unit opens");
            unit.authorization = match route {
                EraseRoute::OwnerAdmin => UnitAuthorization::Ordinary(&authz),
                EraseRoute::System => UnitAuthorization::System(&system),
                EraseRoute::HostState => UnitAuthorization::HostState {
                    owner,
                    descriptor: DESCRIPTOR,
                },
                EraseRoute::GoalWork => UnitAuthorization::GoalWork {
                    authz: &authz,
                    owner,
                    goal: crate::GoalId::new(uuid::Uuid::now_v7()),
                },
            };
            begins.store(0, Ordering::SeqCst);
            let called = format!("{spiice} {selection:?}");
            let erased = if spiice == "core" {
                unit.erase_conversation_turns(owner, selection, EraseCause::Aged, EraseMode::DryRun)
                    .await
            } else {
                unit.erase_own_series(spiice, owner, selection, EraseMode::DryRun)
                    .await
            };
            erased.expect_err("the begin spy opens no session");
            assert_eq!(begins.load(Ordering::SeqCst) == 1, out, "{called}");
        }
    }

    #[tokio::test]
    async fn empty_host_state_command_is_rejected_before_storage_begin() {
        let begin_calls = Arc::new(AtomicUsize::new(0));
        let (engine, system) = engine(begin_calls.clone());
        let authority = engine
            .host_state_maintenance_authority(&system)
            .expect("the participant descriptor is valid")
            .expect("the test backend has a host-state participant");
        let owner = OwnerId::from(UserId::new(uuid::Uuid::nil()));
        let mut unit = engine
            .host_state_unit_of_work(&authority, owner)
            .expect("the capability belongs to the engine");

        let err = unit
            .apply_host_state(EmptyTablesCommand { owner })
            .await
            .expect_err("an empty command table declaration must be refused");

        assert!(err.to_string().contains("no state surfaces"));
        assert_eq!(begin_calls.load(Ordering::SeqCst), 0);
    }
    struct StateCommand {
        owner: OwnerId,
    }

    impl HostStateCommand for StateCommand {
        const PARTICIPANT_ID: HostStateParticipantId = PARTICIPANT_ID;
        const TABLES: &'static [StateSurfaceName] = STATE_TABLES;
        type Outcome = ();

        fn owner(&self) -> OwnerId {
            self.owner
        }
    }

    /// The step of a unit at which [`ConflictedSession`] meets a deadlock.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ConflictAt {
        Participant,
        RouteFloor,
        FactWrite,
    }

    /// A session that meets a deadlock at its step. It grants a shared lock,
    /// which opens it, and reads no route floor; nothing else is called.
    struct ConflictedSession(ConflictAt);

    fn not_called() -> StorageError {
        StorageError::Unavailable("the session runs only the step under test".to_owned())
    }

    fn deadlock() -> StorageError {
        StorageError::Retryable("deadlock detected".into())
    }

    impl ConflictedSession {
        fn at(&self, step: ConflictAt) -> StorageError {
            if self.0 == step {
                deadlock()
            } else {
                not_called()
            }
        }
    }

    #[async_trait::async_trait]
    impl WriteSession for ConflictedSession {
        async fn advisory_xact_lock(&mut self, _key: i64) -> Result<(), StorageError> {
            Err(not_called())
        }

        async fn advisory_xact_lock_shared(&mut self, _key: i64) -> Result<(), StorageError> {
            Ok(())
        }

        async fn read_own_sidecar(
            &mut self,
            _permit: &crate::storage_ports::OwnerWritePermit,
            _read: &crate::storage_ports::SidecarSessionRead<'_>,
        ) -> Result<Vec<serde_json::Value>, StorageError> {
            Err(not_called())
        }

        async fn owned_series_head_memory_id(
            &mut self,
            _permit: &crate::storage_ports::OwnerWritePermit,
            _schema_id: &crate::SchemaId,
            _sidecar_table: &str,
            _columns: &[(&str, crate::verbs::query::SidecarAtom)],
        ) -> Result<Option<crate::MemoryId>, StorageError> {
            Err(not_called())
        }

        async fn embedding_route_min_revision(
            &mut self,
            _owner: &OwnerId,
        ) -> Result<Option<u64>, StorageError> {
            match self.0 {
                ConflictAt::RouteFloor => Err(deadlock()),
                _ => Ok(None),
            }
        }

        async fn ingest_authorized_fact(
            &mut self,
            _authorized: &crate::verbs::fact_ingest::AuthorizedFactWrite,
            _embedding_spaces: &crate::WriteSpaces,
        ) -> Result<crate::verbs::fact_ingest::FactIngestOutcome, StorageError> {
            Err(self.at(ConflictAt::FactWrite))
        }

        async fn author_derived(
            &mut self,
            _req: &crate::storage::AuthorDerivedRequest<'_>,
            _permit: &crate::storage_ports::OwnerWritePermit,
        ) -> Result<crate::storage::AuthorDerivedOutcome, StorageError> {
            Err(not_called())
        }

        async fn forget_memory(
            &mut self,
            _permit: &crate::storage_ports::OwnerWritePermit,
            _memory_id: crate::MemoryId,
        ) -> Result<(), StorageError> {
            Err(not_called())
        }

        async fn resolve_goal_replay(
            &mut self,
            _req: crate::verbs::goal_write::GoalReplayRequest<'_, '_>,
            _permit: &crate::storage_ports::OwnerWritePermit,
        ) -> Result<Option<crate::verbs::goal_write::GoalReplayOutcome>, StorageError> {
            Err(not_called())
        }

        async fn create_goal(
            &mut self,
            _req: &crate::verbs::goal_write::CreateGoalAtomicRequest<'_>,
            _permit: &crate::storage_ports::OwnerWritePermit,
        ) -> Result<crate::verbs::goal_write::GoalWriteOutcome, StorageError> {
            Err(not_called())
        }

        async fn apply_host_state(
            &mut self,
            _permit: &crate::storage_ports::HostStateWritePermit,
            _request: crate::storage_ports::HostStateRequest,
        ) -> Result<crate::storage_ports::HostStateReply, StorageError> {
            Err(self.at(ConflictAt::Participant))
        }

        async fn commit(self: Box<Self>) -> Result<(), StorageError> {
            Ok(())
        }
    }

    struct ConflictedFactory(ConflictAt);

    #[async_trait::async_trait]
    impl WriteSessionFactory for ConflictedFactory {
        fn host_state_descriptor(&self) -> Option<HostStateParticipantDescriptor> {
            Some(DESCRIPTOR)
        }

        async fn begin(
            &self,
            _scope: Option<&crate::OwnerScope>,
        ) -> Result<Box<dyn WriteSession>, StorageError> {
            Ok(Box::new(ConflictedSession(self.0)))
        }
    }

    #[tokio::test]
    async fn a_participant_conflict_asks_the_caller_to_run_the_unit_again() {
        let (engine, system) = engine_with(Arc::new(ConflictedFactory(ConflictAt::Participant)));
        let authority = engine
            .host_state_maintenance_authority(&system)
            .expect("the participant descriptor is valid")
            .expect("the test backend has a host-state participant");
        let owner = OwnerId::from(UserId::new(uuid::Uuid::nil()));
        let mut unit = engine
            .host_state_unit_of_work(&authority, owner)
            .expect("the capability belongs to the engine");

        let err = unit
            .apply_host_state(StateCommand { owner })
            .await
            .expect_err("the participant met a deadlock");
        assert_eq!(err.code, crate::error::ErrorCode::CapacityExhausted);
        unit.commit()
            .await
            .expect_err("the unit the participant left is not committed");
    }

    /// A Fact written on an open unit that meets a deadlock at `step`.
    async fn fact_write_meeting(step: ConflictAt) -> crate::ProtocolError {
        let (engine, _) = engine_with(Arc::new(ConflictedFactory(step)));
        let user = UserId::new(uuid::Uuid::now_v7());
        let owner = OwnerId::from(user);
        // The subject's own id holds the personal role.
        let authz = crate::AuthzContext::for_subject_with_role(
            user,
            std::iter::empty(),
            crate::AuthPath::HostBearer,
        );
        let mut unit = engine.unit_of_work(&authz).await.expect("a unit opens");
        // Open the session, so the write reads its route floor in it.
        unit.advisory_xact_lock_shared(1)
            .await
            .expect("the session opens");
        let note = crate::AgentNoteV1 {
            note_id: uuid::Uuid::now_v7(),
            title: "conflict".into(),
            body: "a write that meets a deadlock".into(),
            tags: Vec::new(),
            idempotency_key: None,
        };
        unit.ingest_fact(super::FactWrite::new(owner, "conflict", &note))
            .await
            .expect_err("the write met a deadlock")
    }

    #[tokio::test]
    async fn a_fact_write_conflict_asks_the_caller_to_run_the_unit_again() {
        let err = fact_write_meeting(ConflictAt::FactWrite).await;
        assert_eq!(
            err.code,
            crate::error::ErrorCode::CapacityExhausted,
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_route_floor_conflict_asks_the_caller_to_run_the_unit_again() {
        let err = fact_write_meeting(ConflictAt::RouteFloor).await;
        assert_eq!(
            err.code,
            crate::error::ErrorCode::CapacityExhausted,
            "{err:?}"
        );
    }
}

#[cfg(test)]
mod commit_error_tests {
    use super::commit_storage_error;
    use crate::error::ErrorCode;
    use crate::storage::{StorageError, StorageRule};

    #[test]
    fn a_commit_keeps_the_cap_and_types_the_retryable_conflict() {
        let cap = StorageError::Refused {
            rule: StorageRule::HolderCapCitedBytes,
            detail: "over".into(),
        };
        assert_eq!(
            commit_storage_error(cap).code,
            ErrorCode::HolderCapCitedBytes
        );
        let deadlock = StorageError::Retryable("deadlock detected".into());
        assert_eq!(
            commit_storage_error(deadlock).code,
            ErrorCode::CapacityExhausted
        );
        let other = StorageError::Internal("boom".into());
        assert_eq!(commit_storage_error(other).code, ErrorCode::Internal);
    }

    /// `Proxiima.Goals.headRefusalAnswer`: a unit whose Goal write the host's
    /// port refused answers the host's sentence, not an internal fault.
    #[test]
    fn a_goal_head_refusal_at_commit_is_invalid_argument() {
        let reason = "the host keeps this series closed";
        let refused = commit_storage_error(StorageError::Refused {
            rule: StorageRule::GoalHeadRefused,
            detail: reason.into(),
        });
        let expected = crate::error::ProtocolError::invalid_argument("goal", reason);
        assert_eq!(
            (refused.code, refused.message.as_str()),
            (expected.code, expected.message.as_str())
        );
    }
}
