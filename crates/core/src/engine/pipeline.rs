use crate::MemoryId;
use crate::MemoryKind;
use crate::OwnerId;
use crate::access::EntityId;
use crate::authz::{
    AuthProvenance, AuthzContext, AuthzInput, AuthzOperation, AuthzOutcome, EngineAuthority,
    EngineOperationAuthority, ShownContext, SystemHold,
};
use crate::error::ProtocolError;
use crate::storage::StorageError;
use crate::storage_ports::{OwnerWritePermit, Receives, WriteAuthority};
use crate::verbs::idempotency::KeySpace;

use super::Engine;
use super::naming::Naming;

/// Proof that the resolved owner passed a write gate. Sealed: only this
/// module's authorization gates can mint it.
#[derive(Debug)]
pub struct WritePermit {
    owner_write: OwnerWritePermit,
    /// The replay keys the admitted write is judged among, from the hold
    /// that sealed its context.
    key_space: KeySpace,
}

impl WritePermit {
    pub(in crate::engine) fn authorize_destination(
        &mut self,
        destination: OwnerId,
        receives: Receives,
        authz: &AuthzContext,
    ) {
        self.owner_write
            .authorize_destination(destination, receives, authz);
    }

    #[must_use]
    pub fn owner(&self) -> &OwnerId {
        self.owner_write.owner()
    }

    #[must_use]
    pub const fn owner_write_permit(&self) -> &OwnerWritePermit {
        &self.owner_write
    }

    pub(in crate::engine) fn into_owner_write(self) -> OwnerWritePermit {
        self.owner_write
    }

    /// The replay keys the admitted write is judged among.
    pub(crate) const fn key_space(&self) -> KeySpace {
        self.key_space
    }

    #[must_use]
    pub fn owner_scope(&self) -> Option<&crate::OwnerScope> {
        self.owner_write.owner_scope()
    }

    /// Test-only write permit. The gates in this module remain the
    /// production mint; see
    /// [`crate::verbs::fact_ingest::AuthorizedFactWrite::new_for_tests`].
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn for_tests(owner_write: OwnerWritePermit) -> Self {
        Self {
            owner_write,
            key_space: KeySpace::Shared,
        }
    }

    #[cfg(test)]
    pub(crate) fn expire_delegated_write_for_test(&mut self) {
        self.owner_write.expire_delegated_for_test();
    }
}

/// The uniform answer [`Engine::authorize_entry_read`] gives for both a
/// nonexistent entity and one the caller may not see — existence is not
/// disclosed to non-readers. Read verbs that want to present the case as
/// a not-found (rather than a forbidden) match on this constant.
pub(in crate::engine) const ENTRY_NOT_FOUND_MESSAGE: &str = "entry not found";

/// Why [`Engine::authorize_entry_reads`] refused.
#[derive(Debug)]
enum EntryRefusal {
    /// The index of the first entry the caller does not read: absent, or outside what it may read.
    Unreadable(usize),
    Failed(ProtocolError),
}

impl From<ProtocolError> for EntryRefusal {
    fn from(err: ProtocolError) -> Self {
        Self::Failed(err)
    }
}

/// The refusal of a context sealer's context that names committed state.
pub(in crate::engine) const SEALER_CITES_NOTHING: &str = "a SystemContextSealer's context reads nothing, so its write cites no committed entry and revises none it must read; that requires a context from AuthzContext::for_system or AuthzContext::for_system_with_writer";

/// Proof that one entry passed the read-scope predicate. Sealed: only this
/// module's authorization gates can mint it.
#[derive(Debug)]
pub struct EntryReadPermit {
    owner: OwnerId,
    kind: crate::EntityKind,
    schema_id: Option<crate::SchemaId>,
    forgotten: bool,
}

impl EntryReadPermit {
    #[must_use]
    pub fn owner(&self) -> &OwnerId {
        &self.owner
    }

    pub(in crate::engine) const fn kind(&self) -> crate::EntityKind {
        self.kind
    }

    /// The kind of the permitted memory `named`, as a write pins it. A write
    /// refuses a forgotten source as an absent one
    /// (`Proxiima.Edges.pinAdmissionWitness`,
    /// `Proxiima.Edges.a_named_source_is_kept_on_the_fresh_witness`,
    /// `Proxiima.Edges.refusal_discloses_no_existence`).
    pub(in crate::engine) fn live_kind(
        &self,
        named: MemoryId,
    ) -> Result<crate::EntityKind, ProtocolError> {
        if self.forgotten {
            Err(ProtocolError::source_not_found(named))
        } else {
            Ok(self.kind)
        }
    }

    pub(in crate::engine) fn schema_id(&self) -> Option<&crate::SchemaId> {
        self.schema_id.as_ref()
    }
}

impl Engine {
    /// Storage-tier owner-write gate for `kind`. A `System` context must
    /// come from [`AuthzContext::for_system`],
    /// [`AuthzContext::for_system_with_writer`] or a
    /// [`crate::SystemContextSealer`] with this engine's
    /// [`crate::SystemAuthority`].
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when `authz` cannot write `kind` on `owner`.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "keeps the owner-write gate on the async Engine authorization seam"
    )]
    pub async fn authorize_owner_write(
        &self,
        authz: &AuthzContext,
        owner: &OwnerId,
        kind: MemoryKind,
    ) -> Result<OwnerWritePermit, ProtocolError> {
        // A spiice contract's permit reaches its own sidecar rows by key.
        Ok(self
            .write_permit(
                authz,
                owner,
                WriteAuthority::Memory(kind),
                Naming::Committed,
            )?
            .owner_write)
    }

    /// Write gate: the rule for `kind` on `owner`, for a write that names
    /// what `naming` says.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "keeps the write gate on the async Engine authorization seam"
    )]
    pub(in crate::engine) async fn authorize_write<A>(
        &self,
        authority: &A,
        owner: &OwnerId,
        kind: MemoryKind,
        naming: Naming,
    ) -> Result<WritePermit, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        self.write_permit(authority, owner, WriteAuthority::Memory(kind), naming)
    }

    /// Goal work gate ([`Role::works_goals`]): set, modify and transition a
    /// Goal of `owner`, for a request that names what `naming` says beside
    /// that Goal. The permit's scope names `owner` as its Goal work and
    /// carries none of its memory writes.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "keeps the Goal work gate on the async Engine authorization seam"
    )]
    pub(in crate::engine) async fn authorize_goal_work<A>(
        &self,
        authority: &A,
        owner: &OwnerId,
        naming: Naming,
    ) -> Result<WritePermit, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        self.goal_permit(authority, owner, WriteAuthority::GoalWork, naming)
    }

    /// Goal forget gate ([`Role::forgets_goals`]), on a permit as
    /// [`Self::authorize_goal_work`] mints. A host judges it as Goal work.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "keeps the Goal forget gate on the async Engine authorization seam"
    )]
    pub(in crate::engine) async fn authorize_goal_forget<A>(
        &self,
        authority: &A,
        owner: &OwnerId,
    ) -> Result<WritePermit, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        self.goal_permit(
            authority,
            owner,
            WriteAuthority::GoalForget,
            Naming::Committed,
        )
    }

    fn goal_permit<A>(
        &self,
        authority: &A,
        owner: &OwnerId,
        need: WriteAuthority,
        naming: Naming,
    ) -> Result<WritePermit, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        self.write_permit(authority, owner, need, naming)
            .map(|permit| WritePermit {
                owner_write: permit.owner_write.for_goal_work(),
                key_space: permit.key_space,
            })
    }

    /// Write gate for rows whose kind only storage reads (forget,
    /// hydration, embedding backfill): the permit carries the caller's write limit on `owner`,
    /// and storage answers `NotFound` for a row above it.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "keeps the write gate on the async Engine authorization seam"
    )]
    pub(in crate::engine) async fn authorize_write_limit<A>(
        &self,
        authority: &A,
        owner: &OwnerId,
    ) -> Result<WritePermit, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let kind = write_limit(self.operation_authority(authority)?.authz(), owner);
        self.write_permit(
            authority,
            owner,
            WriteAuthority::Memory(kind),
            Naming::Committed,
        )
    }

    /// The owner-admin gate ([`Role::administers`]): membership admin,
    /// transfer, erase, the graph overview, and achieving, decomposing and
    /// sharing the owner's Goals.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "keeps the owner-admin gate on the async Engine authorization seam"
    )]
    pub(in crate::engine) async fn authorize_owner_admin<A>(
        &self,
        authority: &A,
        owner: &OwnerId,
    ) -> Result<WritePermit, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        self.write_permit(
            authority,
            owner,
            WriteAuthority::Administration,
            Naming::Committed,
        )
    }

    /// One permit per admitted need: the gate judges the operation that
    /// names `need`, and the permit carries that same need to storage.
    fn write_permit<A>(
        &self,
        authority: &A,
        owner: &OwnerId,
        need: WriteAuthority,
        naming: Naming,
    ) -> Result<WritePermit, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let authority = self.operation_authority(authority)?;
        let authz = authority.authz();
        let resolved = self.gate(
            authz,
            owner,
            (operation_of(need), naming),
            authority.redeemed_phase(),
            admits(need),
        )?;
        self.mint_permit(&authority, resolved, need)
    }

    /// The permit of an owner a gate of this module admitted.
    fn mint_permit(
        &self,
        authority: &EngineOperationAuthority<'_>,
        resolved: OwnerId,
        need: WriteAuthority,
    ) -> Result<WritePermit, ProtocolError> {
        let authz = authority.authz();
        let owner_write = if authority.redeemed_phase() {
            let expires_at = authz.expires_at().ok_or_else(|| {
                ProtocolError::forbidden("delegated worker phase has no finite expiry")
            })?;
            OwnerWritePermit::new_delegated(
                resolved,
                need,
                self.delegation_runtime_binding.clone(),
                expires_at,
                authz,
            )
        } else {
            OwnerWritePermit::authorized(resolved, need, authz)
        };
        // `Proxiima.Authentication.enginePermits`.
        Ok(WritePermit {
            owner_write,
            key_space: KeySpace::of(authz.system_hold(&self.system_authority_binding)),
        })
    }

    /// The permit for the words the caller said themselves, in the own space
    /// of the person the request acts for. No role in the space that has the
    /// words and no host veto stands between a person and them
    /// (`Proxiima.Decisions.the_sayers_take_back_is_never_refused`).
    pub(in crate::engine) fn own_words_permit(
        &self,
        authz: &AuthzContext,
    ) -> Result<OwnerWritePermit, ProtocolError> {
        // `Proxiima.Decisions.takeBackAnswer`,
        // `Proxiima.Decisions.no_own_space_takes_nothing_back`.
        let own = authz
            .own_space()
            .filter(|own| own.is_writable())
            .ok_or_else(|| ProtocolError::forbidden("requires write on the caller's own space"))?;
        self.permit_on(
            authz,
            own.owner(),
            WriteAuthority::Memory(crate::MemoryKind::Fact),
        )
    }

    /// The permit for `need` on `owner`, which the caller has gated.
    pub(in crate::engine) fn permit_on(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        need: WriteAuthority,
    ) -> Result<OwnerWritePermit, ProtocolError> {
        let authority = self.operation_authority(authz)?;
        if let Some(refused) =
            self.system_seal_refusal(authz, &AuthzOperation::OwnerAdmin, Naming::Committed)
        {
            return Err(refused);
        }
        self.mint_permit(&authority, owner, need)
            .map(WritePermit::into_owner_write)
    }

    /// The gate for `operation` on `owner`, saying apart what refused it.
    pub(in crate::engine) fn look_at_gate(
        &self,
        authz: &AuthzContext,
        owner: &OwnerId,
        operation: AuthzOperation,
        look: Look,
    ) -> Result<OwnerId, GateRefusal> {
        let redeemed = self
            .operation_authority(authz)
            .map_err(GateRefusal::Raw)?
            .redeemed_phase();
        let gated = (operation, Naming::Committed);
        match look {
            Look::Preview => self.gate_decision(authz, owner, gated, redeemed, allows),
            Look::Act => self.observed_gate(authz, owner, gated, redeemed, allows),
        }
    }

    /// Read gate for one owner: the rule for `kind`. Returns the resolved
    /// owner.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "keeps the read gate on the async Engine authorization seam"
    )]
    pub(in crate::engine) async fn authorize_owner_read<A>(
        &self,
        authority: &A,
        owner: &OwnerId,
        kind: MemoryKind,
    ) -> Result<OwnerId, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let authority = self.operation_authority(authority)?;
        self.gate(
            authority.authz(),
            owner,
            (AuthzOperation::Read { kind }, Naming::Committed),
            authority.redeemed_phase(),
            allows,
        )
    }

    fn gate(
        &self,
        authz: &AuthzContext,
        owner: &OwnerId,
        gated: (AuthzOperation, Naming),
        redeemed_phase: bool,
        admits: Admits,
    ) -> Result<OwnerId, ProtocolError> {
        self.observed_gate(authz, owner, gated, redeemed_phase, admits)
            .map_err(GateRefusal::into_error)
    }

    /// [`Self::gate`], saying apart what refused.
    fn observed_gate(
        &self,
        authz: &AuthzContext,
        owner: &OwnerId,
        (operation, naming): (AuthzOperation, Naming),
        redeemed_phase: bool,
        admits: Admits,
    ) -> Result<OwnerId, GateRefusal> {
        let decision = self.gate_decision(
            authz,
            owner,
            (operation.clone(), naming),
            redeemed_phase,
            admits,
        );
        let shown = authz.shown();
        let (resolved, outcome) = match &decision {
            Ok(resolved) => (resolved, AuthzOutcome::Allowed),
            Err(GateRefusal::Raw(_)) => return decision,
            Err(GateRefusal::Observed {
                resolved, outcome, ..
            }) => (resolved, *outcome),
        };
        let input = AuthzInput {
            authz: &shown,
            requested: owner,
            resolved,
            operation,
        };
        self.registry.run_authorization_observers(&input, outcome);
        decision
    }

    /// What [`Self::gate`] decides, observed by no one: a read that says
    /// whether a write would be admitted asks this, so it records no
    /// decision the caller never requested.
    pub(in crate::engine) fn gate_decision(
        &self,
        authz: &AuthzContext,
        owner: &OwnerId,
        (operation, naming): (AuthzOperation, Naming),
        redeemed_phase: bool,
        admits: Admits,
    ) -> Result<OwnerId, GateRefusal> {
        if authz.auth_path() == AuthProvenance::Delegated && !redeemed_phase {
            return Err(GateRefusal::Raw(ProtocolError::forbidden(
                "raw delegated authorization contexts are not Engine authority",
            )));
        }
        let shown = authz.shown();
        let refuse = |resolved: &OwnerId, outcome, error| {
            Err(GateRefusal::Observed {
                resolved: *resolved,
                outcome,
                error,
            })
        };
        if let Some(refused) = self.system_seal_refusal(authz, &operation, naming) {
            return refuse(owner, AuthzOutcome::DeniedGrant, refused);
        }
        // `Proxiima.OwnerAuthority.ownerGateOrder`. Host vetoes run in registration order.
        let resolved = match self.registry.resolve_owner(&shown, owner) {
            Ok(resolved) => resolved,
            Err(err) => return refuse(owner, AuthzOutcome::DeniedResolution, err),
        };
        if !admits(authz, &resolved, &operation) {
            return refuse(&resolved, AuthzOutcome::DeniedGrant, denied(&operation));
        }
        let input = AuthzInput {
            authz: &shown,
            requested: owner,
            resolved: &resolved,
            operation,
        };
        if let Err(err) = self.registry.run_authorization_vetoes(&input) {
            return refuse(&resolved, AuthzOutcome::DeniedVeto, err);
        }
        Ok(resolved)
    }

    /// The owner on whom [`Self::write_permit`] would admit `authz` for
    /// `need`, for a write on `owner` that names committed state, without
    /// observing a decision. A role held through stored Group membership is
    /// read again where the write commits
    /// (`Proxiima.OwnerAuthority.recheckedAtCommit`).
    pub(in crate::engine) fn write_admitted(
        &self,
        authz: &AuthzContext,
        owner: &OwnerId,
        need: WriteAuthority,
    ) -> Option<OwnerId> {
        let redeemed = self.operation_authority(authz).ok()?.redeemed_phase();
        if redeemed && authz.expires_at().is_none() {
            return None;
        }
        let gated = (operation_of(need), Naming::Committed);
        self.gate_decision(authz, owner, gated, redeemed, admits(need))
            .ok()
    }

    /// The refusal of `operation`, naming what `naming` says, by this
    /// engine's seal on a System context, or `None` when the seal admits it
    /// (`Proxiima.Authentication.systemHoldGrants`). The witness's own seal
    /// writes, reads and administers by the context's roles. A context
    /// sealer's seal creates new entries and nothing else: a write through
    /// it that names committed state, by a field, a read gate or a read set,
    /// is refused here before storage is asked (`cite`). A System context without this engine's seal is admitted to
    /// nothing. A context that is not System-path is not asked.
    fn system_seal_refusal(
        &self,
        authz: &AuthzContext,
        operation: &AuthzOperation,
        naming: Naming,
    ) -> Option<ProtocolError> {
        if authz.auth_path() != AuthProvenance::System {
            return None;
        }
        let hold = authz.system_hold(&self.system_authority_binding);
        let cites = match naming {
            Naming::NewEntries => !authz.read_set().is_empty(),
            Naming::Committed => true,
        };
        let refused = match operation {
            // `systemWrite`, and `cite` for what the write names.
            AuthzOperation::Write { .. } | AuthzOperation::GoalWork => match hold {
                Some(SystemHold::Witness) => return None,
                Some(SystemHold::ContextSealer) if !cites => return None,
                Some(SystemHold::ContextSealer) => SEALER_CITES_NOTHING,
                None => {
                    "System write authority requires a context from AuthzContext::for_system, AuthzContext::for_system_with_writer or a SystemContextSealer"
                }
            },
            // `read` and `cite`.
            AuthzOperation::Read { .. } | AuthzOperation::GoalRead => match hold {
                Some(SystemHold::Witness) => return None,
                Some(SystemHold::ContextSealer) => SEALER_CITES_NOTHING,
                None => {
                    "System read authority requires a context from AuthzContext::for_system or AuthzContext::for_system_with_writer"
                }
            },
            // `administer`.
            AuthzOperation::OwnerAdmin
            | AuthzOperation::Membership { .. }
            | AuthzOperation::EntityTransfer { .. }
            | AuthzOperation::DecisionShare { .. }
            | AuthzOperation::GroupMoveToPersonal
            | AuthzOperation::GoalCollaboration { .. } => match hold {
                Some(SystemHold::Witness) => return None,
                Some(SystemHold::ContextSealer) | None => {
                    "System owner administration requires a context from AuthzContext::for_system or AuthzContext::for_system_with_writer"
                }
            },
        };
        Some(ProtocolError::forbidden(refused))
    }

    /// Refuse, before storage is asked, a System context whose seal admits
    /// no citation of committed state: a set or entry read, or a write field
    /// no read gate judges (a remote pin, a Goal dependency). One
    /// `DeniedGrant` decision for its principal.
    pub(in crate::engine) fn admit_system_citation(
        &self,
        authz: &AuthzContext,
    ) -> Result<(), ProtocolError> {
        let operation = AuthzOperation::Read {
            kind: MemoryKind::Fact,
        };
        let Some(refused) = self.system_seal_refusal(authz, &operation, Naming::Committed) else {
            return Ok(());
        };
        let shown = authz.shown();
        let principal = shown.principal();
        let input = AuthzInput {
            authz: &shown,
            requested: &principal,
            resolved: &principal,
            operation,
        };
        self.registry
            .run_authorization_observers(&input, AuthzOutcome::DeniedGrant);
        Err(refused)
    }

    /// Veto each candidate owner once at Fact-read standing. Storage applies the actual kind ceiling.
    ///
    /// # Errors
    ///
    /// `Forbidden` only when the context reads no owner at all.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "keeps the shared read gate source-compatible with async Engine callers"
    )]
    pub(in crate::engine) async fn authorize_read<A>(
        &self,
        authority: &A,
    ) -> Result<Vec<OwnerId>, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let operation = self.operation_authority(authority)?;
        let shown = operation.authz().shown();
        self.admit_system_citation(operation.authz())?;
        let read = self.readable_set(&shown)?;
        Ok(read
            .into_iter()
            .filter(|owner| {
                self.veto_read_owner(&shown, owner, MemoryKind::Fact)
                    .is_ok()
            })
            .collect())
    }

    /// `Proxiima.Query.permitsReadSurface`.
    ///
    /// Candidate owners for row reads. Goal candidates only narrow a scan;
    /// the authenticated transaction still checks each exact row. They never
    /// enter the caller's owner roles or the public owner-authority read set.
    pub(in crate::engine) async fn authorize_row_read<A>(
        &self,
        authority: &A,
    ) -> Result<Vec<OwnerId>, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let operation = self.operation_authority(authority)?;
        let shown = operation.authz().shown();
        self.admit_system_citation(operation.authz())?;
        let candidates = self.row_read_candidates(&shown).await?;
        Ok(candidates
            .into_iter()
            .filter(|owner| {
                self.veto_read_owner(&shown, owner, MemoryKind::Fact)
                    .is_ok()
            })
            .collect())
    }

    async fn row_read_candidates(
        &self,
        shown: &ShownContext<'_>,
    ) -> Result<Vec<OwnerId>, ProtocolError> {
        let mut candidates = self.readable_set(shown)?;
        if let Some(scope) = shown
            .owner_scope()
            .filter(|scope| scope.goal_principal().is_some())
        {
            let goal_candidates = self
                .storage()
                .pipeline
                .goal_collaboration
                .read_owner_candidates(scope)
                .await
                .map_err(|err| storage_error("goal_read_candidates", &err))?;
            candidates.extend(goal_candidates);
            candidates.sort_unstable();
            candidates.dedup();
        }
        Ok(candidates)
    }

    /// The unvetoed read set: every owner this context may read anything of.
    /// A context that reads nothing is refused here, with one
    /// `DeniedResolution` decision for its principal.
    fn readable_set(&self, shown: &ShownContext<'_>) -> Result<Vec<OwnerId>, ProtocolError> {
        let read = shown.readable_owners(MemoryKind::Fact);
        if read.is_empty() {
            let principal = shown.principal();
            let input = AuthzInput {
                authz: shown,
                requested: &principal,
                resolved: &principal,
                operation: AuthzOperation::Read {
                    kind: MemoryKind::Fact,
                },
            };
            self.registry
                .run_authorization_observers(&input, AuthzOutcome::DeniedResolution);
            return Err(ProtocolError::forbidden("this context reads no owner"));
        }
        Ok(read)
    }

    /// [`Self::veto_read`] for a memory read of `kind`.
    fn veto_read_owner(
        &self,
        shown: &ShownContext<'_>,
        owner: &OwnerId,
        kind: MemoryKind,
    ) -> Result<(), ProtocolError> {
        self.veto_read(shown, owner, AuthzOperation::Read { kind })
    }

    /// Keep this veto aligned with the stored owner used by the storage filter.
    fn veto_read(
        &self,
        shown: &ShownContext<'_>,
        owner: &OwnerId,
        operation: AuthzOperation,
    ) -> Result<(), ProtocolError> {
        let input = AuthzInput {
            authz: shown,
            requested: owner,
            resolved: owner,
            operation,
        };
        if let Err(err) = self.registry.run_authorization_vetoes(&input) {
            self.registry
                .run_authorization_observers(&input, AuthzOutcome::DeniedVeto);
            return Err(err);
        }
        self.registry
            .run_authorization_observers(&input, AuthzOutcome::Allowed);
        Ok(())
    }

    /// Single-entry read gate. Existence is not disclosed to non-readers: a
    /// missing entity, one whose kind the caller may not read, and one whose
    /// home owner a host veto denies are all [`ENTRY_NOT_FOUND_MESSAGE`].
    ///
    /// Only the one owner that matters is gated: storage finds the entity's
    /// single home owner within the unvetoed read set, and that owner is then
    /// vetoed with the entity's real kind. One observer decision per entry.
    pub(in crate::engine) async fn authorize_entry_read<A>(
        &self,
        authority: &A,
        entity: EntityId,
    ) -> Result<EntryReadPermit, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        match self.authorize_entry_reads(authority, &[entity]).await {
            Ok(mut permits) => Ok(permits.remove(0)),
            Err(EntryRefusal::Unreadable(_)) => {
                Err(ProtocolError::forbidden(ENTRY_NOT_FOUND_MESSAGE))
            }
            Err(EntryRefusal::Failed(err)) => Err(err),
        }
    }

    /// The read gate for the memories a write names as its sources, in order: the first one the
    /// caller does not read refuses the write, named as [`ProtocolError::source_not_found`]
    /// (`Proxiima.Edges.admitSource`, `Proxiima.Edges.declared_unreadable_source_is_refused`).
    /// A forgotten memory passes: a repeated write may name one
    /// ([`EntryReadPermit::live_kind`]).
    pub(in crate::engine) async fn authorize_source_reads<A>(
        &self,
        authority: &A,
        memories: &[MemoryId],
    ) -> Result<Vec<EntryReadPermit>, ProtocolError>
    where
        A: EngineAuthority + ?Sized,
    {
        let entities: Vec<EntityId> = memories.iter().copied().map(EntityId::Memory).collect();
        self.authorize_entry_reads(authority, &entities)
            .await
            .map_err(|refusal| match refusal {
                EntryRefusal::Unreadable(index) => ProtocolError::source_not_found(memories[index]),
                EntryRefusal::Failed(err) => err,
            })
    }

    /// [`Self::authorize_entry_read`] for each of `entities`, in order, with
    /// one storage lookup for all of them. Each entry gets its own decision;
    /// the first refused entry is the error and the entries after it are not
    /// decided.
    /// `Proxiima.Query.entryAuthorization`. The result collector stops at the first refusal.
    async fn authorize_entry_reads<A>(
        &self,
        authority: &A,
        entities: &[EntityId],
    ) -> Result<Vec<EntryReadPermit>, EntryRefusal>
    where
        A: EngineAuthority + ?Sized,
    {
        if entities.is_empty() {
            return Ok(Vec::new());
        }
        let operation = self.operation_authority(authority)?;
        let authz = operation.authz();
        let shown = authz.shown();
        self.admit_system_citation(authz)?;
        let read = self.readable_set(&shown)?;
        let homes = self
            .storage()
            .pipeline
            .owner_access_read
            .visible_entries(authz.owner_scope(), entities, &read)
            .await
            .map_err(|err| storage_error("visible_entries", &err))?;
        homes
            .into_iter()
            .enumerate()
            .map(|(index, home)| {
                let entry = home
                    .filter(|entry| match entry.route {
                        crate::storage_ports::EntryReadRoute::Owner => {
                            authz.may_read_entry(&entry.owner, entry.kind)
                        }
                        crate::storage_ports::EntryReadRoute::Goal => authz
                            .owner_scope()
                            .is_some_and(|scope| scope.goal_principal().is_some()),
                    })
                    .ok_or(EntryRefusal::Unreadable(index))?;
                let (owner, kind) = (entry.owner, entry.kind);
                let operation = match MemoryKind::of(kind) {
                    Some(kind) => AuthzOperation::Read { kind },
                    None => AuthzOperation::GoalRead,
                };
                self.veto_read(&shown, &owner, operation)
                    .map_err(|_| EntryRefusal::Unreadable(index))?;
                // `Proxiima.Authentication.enginePermits`.
                Ok(EntryReadPermit {
                    owner,
                    kind,
                    schema_id: entry.schema,
                    forgotten: entry.forgotten,
                })
            })
            .collect()
    }
}

/// Whether a decision is only shown to the caller or acted on. The host's
/// observers are told of an act alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Look {
    Preview,
    Act,
}

/// Selects the effect gate for a resolved owner.
type Admits = fn(&AuthzContext, &OwnerId, &AuthzOperation) -> bool;

/// A refusal [`Engine::gate_decision`] reached: one before the gate observes
/// anything, or one it observes with the owner it resolved.
pub(in crate::engine) enum GateRefusal {
    Raw(ProtocolError),
    Observed {
        resolved: OwnerId,
        outcome: AuthzOutcome,
        error: ProtocolError,
    },
}

impl GateRefusal {
    pub(in crate::engine) fn into_error(self) -> ProtocolError {
        match self {
            Self::Raw(error) | Self::Observed { error, .. } => error,
        }
    }
}

/// The highest kind `authz` writes on `owner`: what a write asks for whose row
/// only storage reads.
pub(in crate::engine) fn write_limit(authz: &AuthzContext, owner: &OwnerId) -> MemoryKind {
    authz
        .role_for_owner(owner)
        .and_then(|role| role.write_ceiling().top())
        .unwrap_or(MemoryKind::Fact)
}

/// The operation the gate judges for a write that needs `need`.
const fn operation_of(need: WriteAuthority) -> AuthzOperation {
    match need {
        WriteAuthority::Memory(kind) => AuthzOperation::Write { kind },
        WriteAuthority::GoalWork | WriteAuthority::GoalForget => AuthzOperation::GoalWork,
        WriteAuthority::Administration => AuthzOperation::OwnerAdmin,
    }
}

/// What the gate asks of the caller for a write that needs `need`: more than
/// its operation says where that names a wider need.
fn admits(need: WriteAuthority) -> Admits {
    match need {
        WriteAuthority::GoalForget => |authz, owner, _| authz.may_forget_goals(owner),
        WriteAuthority::Memory(_) | WriteAuthority::GoalWork | WriteAuthority::Administration => {
            allows
        }
    }
}

fn allows(authz: &AuthzContext, owner: &OwnerId, operation: &AuthzOperation) -> bool {
    match *operation {
        AuthzOperation::Read { kind } => authz.may_read(owner, kind),
        AuthzOperation::GoalRead => authz.may_read_goals(owner),
        AuthzOperation::Write { kind } => authz.may_write(owner, kind),
        AuthzOperation::GoalWork => authz.may_work_goals(owner),
        AuthzOperation::OwnerAdmin => authz.may_administer(owner),
        AuthzOperation::Membership { .. }
        | AuthzOperation::EntityTransfer { .. }
        | AuthzOperation::DecisionShare { .. }
        | AuthzOperation::GroupMoveToPersonal
        | AuthzOperation::GoalCollaboration { .. } => false,
    }
}

fn denied(operation: &AuthzOperation) -> ProtocolError {
    ProtocolError::forbidden(match operation {
        AuthzOperation::Read { kind } => format!("requires {kind:?} read on this owner"),
        AuthzOperation::GoalRead => "requires Goal read on this owner".to_owned(),
        AuthzOperation::Write { kind } => format!("requires {kind:?} write on this owner"),
        AuthzOperation::GoalWork => "requires Goal work on this owner".to_owned(),
        AuthzOperation::OwnerAdmin
        | AuthzOperation::Membership { .. }
        | AuthzOperation::EntityTransfer { .. }
        | AuthzOperation::DecisionShare { .. }
        | AuthzOperation::GroupMoveToPersonal
        | AuthzOperation::GoalCollaboration { .. } => "requires admin on this owner".to_owned(),
    })
}

fn storage_error(context: &str, err: &StorageError) -> ProtocolError {
    ProtocolError::internal(format!("{context}: {err}"))
}

#[cfg(test)]
#[path = "pipeline_tests.rs"]
mod tests;
