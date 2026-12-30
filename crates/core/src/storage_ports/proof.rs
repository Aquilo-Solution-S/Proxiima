use std::time::SystemTime;

use crate::MemoryKind;
use crate::authz::DelegationRuntimeBinding;
use crate::error::ProtocolError;
use crate::{OwnerId, OwnerScope};

struct DelegatedWriteGuard {
    runtime_binding: DelegationRuntimeBinding,
    expires_at: SystemTime,
}

/// What the engine admitted an owner write on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteAuthority {
    /// The owner's memory of this kind and below.
    Memory(MemoryKind),
    /// The owner's Goals ([`crate::Role::works_goals`]), and the Facts a Goal
    /// work command declares for its Goal. No row-level memory call runs
    /// under it.
    GoalWork,
    /// Forget and restore of the owner's Goals with the Facts that tell of
    /// them ([`crate::Role::forgets_goals`]).
    GoalForget,
    /// The owner itself ([`crate::Role::administers`]): transfer and erase
    /// reach every row of the owner, whatever its kind.
    Administration,
}

impl WriteAuthority {
    /// The top memory kind a row-level call under this authority reaches.
    #[must_use]
    pub const fn memory_limit(self) -> Option<MemoryKind> {
        match self {
            Self::Memory(kind) => Some(kind),
            Self::GoalWork | Self::GoalForget => None,
            Self::Administration => Some(MemoryKind::Perspective),
        }
    }

    /// Whether `role` on the owner gives this authority.
    #[must_use]
    pub const fn given_by(self, role: crate::Role) -> bool {
        match self {
            Self::Memory(kind) => role.may_write(kind),
            Self::GoalWork => role.works_goals(),
            Self::GoalForget => role.forgets_goals(),
            Self::Administration => role.administers(),
        }
    }
}

/// Sealed owner-write carrier for storage-tier writes.
///
/// Engine authorization is the only constructor. Storage backends use the
/// stamped owner from this permit rather than accepting caller-supplied owner
/// authority.
pub struct OwnerWritePermit {
    owner: OwnerId,
    authority: WriteAuthority,
    owner_scope: Option<OwnerScope>,
    transfer_destination: Option<TransferDestination>,
    delegated: Option<DelegatedWriteGuard>,
    /// The host's read set, minted from the authorizing context (#677).
    reads: crate::authz::BoundReadSet,
    /// What the caller reads beside the owner this write is narrowed to.
    read_scope: Option<Box<OwnerScope>>,
    /// Whether the role on `owner` is held through the subject's stored
    /// Group membership ([`Self::held_through_membership`]).
    held_through_membership: bool,
    _private: (),
}

/// What a destination consented to receive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Receives {
    /// A memory moved there (`Proxiima.OwnerAuthority.transferConsent`).
    Transfer,
    /// A decision its writer shares (`Proxiima.OwnerAuthority.shareConsent`).
    Share,
}

/// The destination one of the engine's gates consented to.
#[derive(Clone, Copy)]
struct TransferDestination {
    owner: OwnerId,
    receives: Receives,
    /// Whether the receiving consent is held through the subject's stored
    /// Group membership ([`role_held_through_membership`]).
    held_through_membership: bool,
}

/// Whether `authz`'s role on `owner` is held through the subject's stored
/// Group membership, which a membership change can remove while a write
/// runs: a direct bearer's role on an owner other than its own personal
/// space, or a redeemed delegation's, whose role is its issuer's stored
/// membership met with the grant's ceiling. A forwarded owner's and a
/// system context's role come from no stored membership.
/// `Proxiima.OwnerAuthority.recheckedAtCommit`.
pub(crate) fn role_held_through_membership(authz: &crate::AuthzContext, owner: OwnerId) -> bool {
    owner != OwnerId::from(authz.subject())
        && match authz.auth_path() {
            crate::AuthProvenance::HostBearer => authz.verified_forwarded_owner().is_none(),
            // `Proxiima.OwnerAuthority.membership_roles_rechecked`.
            crate::AuthProvenance::Delegated => true,
            crate::AuthProvenance::System => false,
        }
}

/// Authorization evidence carried with a membership write.
///
/// The engine does not read the member's kind.  It records whether the
/// caller also manages the member owner; storage applies that evidence only
/// when the member id resolves to a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembershipMemberAuthority {
    CallerDoesNotManageMember,
    CallerManagesMember,
}

/// Endpoint whose manage authority admitted a membership removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembershipEndpointAuthority {
    Parent,
    Member,
}

/// The parent-owner write permit plus the member-side authority needed when
/// the member id is a group.  Storage receives this as one capability so a
/// backend cannot accidentally omit the second authorization input.
#[derive(Debug)]
pub struct MembershipWritePermit<'a> {
    owner: &'a OwnerWritePermit,
    parent: OwnerId,
    member_authority: MembershipMemberAuthority,
    endpoint_authority: MembershipEndpointAuthority,
    caller: Option<crate::UserId>,
}

impl<'a> MembershipWritePermit<'a> {
    /// Test-fixture constructor for storage-port doubles and PG tests.
    /// Production code uses the engine-only constructor below.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub const fn new_for_tests(
        owner: &'a OwnerWritePermit,
        parent: Option<OwnerId>,
        member_authority: Option<MembershipMemberAuthority>,
        endpoint_authority: Option<MembershipEndpointAuthority>,
    ) -> Self {
        Self {
            owner,
            parent: match parent {
                Some(parent) => parent,
                None => owner.owner,
            },
            member_authority: match member_authority {
                Some(authority) => authority,
                None => MembershipMemberAuthority::CallerDoesNotManageMember,
            },
            endpoint_authority: match endpoint_authority {
                Some(authority) => authority,
                None => MembershipEndpointAuthority::Parent,
            },
            caller: None,
        }
    }

    /// The production constructor is private to the engine.
    ///
    /// ```compile_fail
    /// use proxiima_core::storage_ports::MembershipWritePermit;
    /// let _ = MembershipWritePermit::new(todo!(), todo!(), todo!(), todo!());
    /// ```
    pub(crate) const fn new(
        owner: &'a OwnerWritePermit,
        parent: OwnerId,
        member_authority: MembershipMemberAuthority,
        endpoint_authority: MembershipEndpointAuthority,
    ) -> Self {
        Self {
            owner,
            parent,
            member_authority,
            endpoint_authority,
            caller: None,
        }
    }

    /// Name the person whose authority this write runs on. Storage then
    /// re-reads that person's manage role on the parent under the group-tree
    /// lock, so a role revoked after the engine checked it refuses the write.
    /// It only narrows: a permit without a caller is the host's own write.
    #[must_use]
    pub const fn with_caller(mut self, caller: crate::UserId) -> Self {
        self.caller = Some(caller);
        self
    }

    /// The person this write runs on, when the engine named one.
    #[must_use]
    pub const fn caller(&self) -> Option<crate::UserId> {
        self.caller
    }

    #[must_use]
    pub const fn owner(&self) -> &OwnerWritePermit {
        self.owner
    }

    #[must_use]
    pub const fn parent(&self) -> OwnerId {
        self.parent
    }

    #[must_use]
    pub const fn member_authority(&self) -> MembershipMemberAuthority {
        self.member_authority
    }

    #[must_use]
    pub const fn endpoint_authority(&self) -> MembershipEndpointAuthority {
        self.endpoint_authority
    }
}

/// Provenance stamped on a host-state request after its existing admission path.
/// It describes the caller or maintenance path and grants no authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStateWriteOrigin {
    OwnerAuthorized { principal: crate::OwnerId },
    Maintenance,
}

/// Narrow command stamp for host-state SQL. This is deliberately distinct
/// from [`OwnerWritePermit`]: it binds the fixed owner, participant and exact
/// command table subset, carries no access kind, cannot authorize ordinary
/// cognitive writes, and has no conversion back to that permit.
pub struct HostStateWritePermit {
    owner: OwnerId,
    participant_id: crate::storage_ports::HostStateParticipantId,
    tables: &'static [crate::storage_ports::StateSurfaceName],
    origin: HostStateWriteOrigin,
    authority_read_scope: Option<OwnerScope>,
    _private: (),
}

impl std::fmt::Debug for HostStateWritePermit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostStateWritePermit")
            .field("owner", &self.owner)
            .field("participant_id", &self.participant_id)
            .field("tables", &self.tables)
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

impl HostStateWritePermit {
    #[must_use]
    pub(crate) const fn new(
        owner: OwnerId,
        participant_id: crate::storage_ports::HostStateParticipantId,
        tables: &'static [crate::storage_ports::StateSurfaceName],
        origin: HostStateWriteOrigin,
    ) -> Self {
        Self {
            owner,
            participant_id,
            tables,
            origin,
            authority_read_scope: None,
            _private: (),
        }
    }

    /// Test-only constructor for a host-state command its owner authorized,
    /// for a storage test that drives a write session without the engine.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub const fn owner_authorized_for_tests(
        owner: OwnerId,
        participant_id: crate::storage_ports::HostStateParticipantId,
        tables: &'static [crate::storage_ports::StateSurfaceName],
    ) -> Self {
        Self::new(
            owner,
            participant_id,
            tables,
            HostStateWriteOrigin::OwnerAuthorized { principal: owner },
        )
    }

    /// Owner stamped by the engine for this host-state operation.
    #[must_use]
    pub const fn owner(&self) -> &OwnerId {
        &self.owner
    }

    /// Participant stamped by the engine for this host-state operation.
    #[must_use]
    pub const fn participant_id(&self) -> crate::storage_ports::HostStateParticipantId {
        self.participant_id
    }

    /// Exact table subset stamped by the engine for this command.
    #[must_use]
    pub const fn tables(&self) -> &'static [crate::storage_ports::StateSurfaceName] {
        self.tables
    }

    /// Authenticated caller provenance or host maintenance for this request.
    /// This value describes the existing admission path; it grants no authority.
    #[must_use]
    pub const fn origin(&self) -> HostStateWriteOrigin {
        self.origin
    }

    pub(crate) fn owner_authorized(
        owner: OwnerId,
        participant_id: crate::storage_ports::HostStateParticipantId,
        tables: &'static [crate::storage_ports::StateSurfaceName],
        authz: &crate::AuthzContext,
    ) -> Self {
        let mut permit = Self::new(
            owner,
            participant_id,
            tables,
            HostStateWriteOrigin::OwnerAuthorized {
                principal: authz.principal(),
            },
        );
        if authz.auth_path() == crate::AuthProvenance::HostBearer
            && authz.verified_forwarded_owner().is_none()
        {
            permit.authority_read_scope = authz.owner_scope().cloned();
        }
        permit
    }

    /// Authenticated subject scope for transaction-local authority reads.
    /// Maintenance, delegated and forwarded commands carry none. The scope
    /// retains its existing memory limits; membership answers do not widen it.
    #[must_use]
    pub const fn authority_read_scope(&self) -> Option<&OwnerScope> {
        self.authority_read_scope.as_ref()
    }

    /// Whether the request carries exactly the stamped participant and table list.
    #[must_use]
    pub fn matches_request(&self, request: &crate::storage_ports::HostStateRequest) -> bool {
        self.participant_id == request.participant_id() && self.tables == request.tables()
    }
}

impl std::fmt::Debug for OwnerWritePermit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("OwnerWritePermit");
        debug
            .field("owner", &self.owner)
            .field("authority", &self.authority)
            .field("delegated", &self.delegated.is_some());
        if let Some(delegated) = &self.delegated {
            debug.field("expires_at", &delegated.expires_at);
        }
        debug.finish_non_exhaustive()
    }
}

impl OwnerWritePermit {
    /// Test-only constructor for a memory write. Engine remains the
    /// production mint.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn new_for_tests(owner: OwnerId, access_kind: MemoryKind) -> Self {
        Self::with_authority_for_tests(owner, WriteAuthority::Memory(access_kind))
    }

    /// Test-only constructor for owner administration.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn admin_for_tests(owner: OwnerId) -> Self {
        Self::with_authority_for_tests(owner, WriteAuthority::Administration)
    }

    /// [`Self::new_for_tests`] whose writer is `writer`, for a test that
    /// asserts who wrote a version.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn written_by_for_tests(
        owner: OwnerId,
        access_kind: MemoryKind,
        writer: crate::UserId,
    ) -> Self {
        Self::with_writer_for_tests(owner, WriteAuthority::Memory(access_kind), writer)
    }

    #[cfg(any(test, feature = "testkit"))]
    fn with_authority_for_tests(owner: OwnerId, authority: WriteAuthority) -> Self {
        Self::with_writer_for_tests(owner, authority, crate::UserId::new(uuid::Uuid::now_v7()))
    }

    #[cfg(any(test, feature = "testkit"))]
    fn with_writer_for_tests(
        owner: OwnerId,
        authority: WriteAuthority,
        writer: crate::UserId,
    ) -> Self {
        let subject = writer.into_inner();
        let roles =
            crate::OwnerRoles::scoped_to(crate::UserId::new(subject), owner, crate::Role::admin());
        Self {
            owner,
            authority,
            owner_scope: Some(OwnerScope::from_verified_roles(
                roles,
                None,
                crate::WriterAttribution {
                    by: subject,
                    via: None,
                },
            )),
            transfer_destination: None,
            delegated: None,
            reads: crate::authz::BoundReadSet::default(),
            read_scope: None,
            held_through_membership: false,
            _private: (),
        }
    }

    /// [`Self::transfer_for_tests`] for the share of a decision.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn share_for_tests(sayer: OwnerId, group: OwnerId) -> Self {
        let mut permit = Self::transfer_for_tests(sayer, MemoryKind::Fact, group);
        permit.authority = WriteAuthority::Administration;
        permit.transfer_destination = Some(TransferDestination {
            owner: group,
            receives: Receives::Share,
            held_through_membership: false,
        });
        permit
    }

    /// Synthetic two-owner consent for storage transfer fixtures. Production
    /// permits are minted only after the engine authorizes both owners.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn transfer_for_tests(
        owner: OwnerId,
        access_kind: MemoryKind,
        destination: OwnerId,
    ) -> Self {
        let subject = uuid::Uuid::now_v7();
        let roles =
            crate::OwnerRoles::scoped_to(crate::UserId::new(subject), owner, crate::Role::admin())
                .with_group_role(destination.as_group(), crate::Role::admin());
        Self {
            owner,
            authority: WriteAuthority::Memory(access_kind),
            owner_scope: Some(OwnerScope::from_verified_roles(
                roles,
                None,
                crate::WriterAttribution {
                    by: subject,
                    via: None,
                },
            )),
            transfer_destination: Some(TransferDestination {
                owner: destination,
                receives: Receives::Transfer,
                held_through_membership: false,
            }),
            delegated: None,
            reads: crate::authz::BoundReadSet::default(),
            read_scope: None,
            held_through_membership: false,
            _private: (),
        }
    }

    /// The permit `authz` was admitted on for `authority` on `owner`.
    #[must_use]
    pub(crate) fn authorized(
        owner: OwnerId,
        authority: WriteAuthority,
        authz: &crate::AuthzContext,
    ) -> Self {
        Self {
            held_through_membership: role_held_through_membership(authz, owner),
            read_scope: authz.read_scope().map(Box::new),
            ..Self::new(
                owner,
                authority,
                authz.owner_scope().cloned(),
                authz.bound_reads(),
            )
        }
    }

    /// `reads` is the authorizing context's read set
    /// ([`crate::AuthzContext::bound_reads`]).
    #[must_use]
    pub(crate) fn new(
        owner: OwnerId,
        authority: WriteAuthority,
        owner_scope: Option<OwnerScope>,
        reads: crate::authz::BoundReadSet,
    ) -> Self {
        Self {
            owner,
            authority,
            owner_scope,
            transfer_destination: None,
            delegated: None,
            reads,
            read_scope: None,
            held_through_membership: false,
            _private: (),
        }
    }

    /// This permit's scope working its owner's Goals
    /// ([`OwnerScope::goal_work`]).
    #[must_use]
    pub(crate) fn for_goal_work(mut self) -> Self {
        self.owner_scope = self
            .owner_scope
            .map(|scope| scope.for_goal_work(self.owner));
        self
    }

    /// The permit a redeemed delegation's `authz` was admitted on for
    /// `authority` on `owner`, valid until `expires_at` on the runtime
    /// `runtime_binding` names.
    #[must_use]
    pub(crate) fn new_delegated(
        owner: OwnerId,
        authority: WriteAuthority,
        runtime_binding: DelegationRuntimeBinding,
        expires_at: SystemTime,
        authz: &crate::AuthzContext,
    ) -> Self {
        Self {
            delegated: Some(DelegatedWriteGuard {
                runtime_binding,
                expires_at,
            }),
            ..Self::authorized(owner, authority, authz)
        }
    }

    /// The memories the host certified this write's session read; storage
    /// keeps them as `read` pins and checks each is readable.
    #[must_use]
    pub const fn reads(&self) -> &crate::authz::BoundReadSet {
        &self.reads
    }

    /// The scope the caller reads in, or the write's own where nothing wider
    /// is known. It admits no write.
    #[must_use]
    pub fn read_scope(&self) -> Option<&OwnerScope> {
        self.read_scope.as_deref().or(self.owner_scope.as_ref())
    }

    pub(crate) fn validate_for_engine(
        &self,
        runtime_binding: &DelegationRuntimeBinding,
    ) -> Result<(), ProtocolError> {
        let Some(delegated) = &self.delegated else {
            return Ok(());
        };
        if delegated.runtime_binding != *runtime_binding {
            return Err(ProtocolError::forbidden(
                "delegated write witness belongs to a different runtime",
            ));
        }
        if delegated.expires_at <= SystemTime::now() {
            return Err(ProtocolError::forbidden(
                "delegated write witness has expired",
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn expire_delegated_for_test(&mut self) {
        if let Some(delegated) = &mut self.delegated {
            delegated.expires_at = SystemTime::UNIX_EPOCH;
        }
    }

    #[must_use]
    pub const fn owner(&self) -> &OwnerId {
        &self.owner
    }

    /// What the engine admitted this write on.
    #[must_use]
    pub const fn authority(&self) -> WriteAuthority {
        self.authority
    }

    pub(crate) fn authorize_destination(
        &mut self,
        destination: crate::OwnerId,
        receives: Receives,
        authz: &crate::AuthzContext,
    ) {
        self.transfer_destination = Some(TransferDestination {
            owner: destination,
            receives,
            held_through_membership: role_held_through_membership(authz, destination),
        });
    }

    /// Destination independently consented by the engine's transfer gate.
    #[must_use]
    pub fn transfer_destination(&self) -> Option<crate::OwnerId> {
        self.destination(Receives::Transfer)
            .map(|destination| destination.owner)
    }

    /// The group the engine's share gate admitted a decision of this permit's
    /// owner into.
    #[must_use]
    pub fn share_destination(&self) -> Option<crate::OwnerId> {
        self.destination(Receives::Share)
            .map(|destination| destination.owner)
    }

    fn destination(&self, receives: Receives) -> Option<TransferDestination> {
        self.transfer_destination
            .filter(|destination| destination.receives == receives)
    }

    /// The transfer destination whose receiving consent is held through the
    /// subject's stored Group membership, which a backend reads again in the
    /// transaction that commits the transfer.
    #[must_use]
    pub fn transfer_destination_held_through_membership(&self) -> Option<crate::OwnerId> {
        self.destination(Receives::Transfer)
            .filter(|destination| destination.held_through_membership)
            .map(|destination| destination.owner)
    }

    /// [`Self::transfer_destination_held_through_membership`] for the group of
    /// a share.
    #[must_use]
    pub fn share_destination_held_through_membership(&self) -> Option<crate::OwnerId> {
        self.destination(Receives::Share)
            .filter(|destination| destination.held_through_membership)
            .map(|destination| destination.owner)
    }

    /// The authenticated owner scope stamped by engine admission, if this
    /// permit came from a verified request context. Legacy and platform paths
    /// deliberately carry `None` so an RLS backend can refuse them explicitly.
    #[must_use]
    pub fn owner_scope(&self) -> Option<&OwnerScope> {
        self.owner_scope.as_ref()
    }

    /// Whether the role this permit was admitted on is held through the
    /// subject's stored Group membership, which a membership change can
    /// remove while the write runs. A backend re-reads that role in the
    /// transaction that commits the write.
    #[must_use]
    pub const fn held_through_membership(&self) -> bool {
        self.held_through_membership
    }
}

/// Sealed carrier of an admitted group move: administration and management
/// of the group, the host's veto on the move, and the personal space of the
/// caller it moves into. Only the engine's group-move gate mints one
/// (`Proxiima.OwnerAuthority.groupMoveOrder`), so a storage backend never
/// moves a group on an ordinary write permit, and the destination is always
/// the caller's own, never a group's.
///
/// ```compile_fail
/// use proxiima_core::storage_ports::GroupMovePermit;
/// let _ = GroupMovePermit::new(todo!(), todo!());
/// ```
#[derive(Debug)]
pub struct GroupMovePermit {
    group: OwnerWritePermit,
    destination: OwnerId,
    _private: (),
}

impl GroupMovePermit {
    /// `group` is the engine's administration permit on the group. `None`
    /// when the group is `caller`'s own personal space, which a move could
    /// only leave where it is.
    pub(crate) fn new(group: OwnerWritePermit, caller: crate::UserId) -> Option<Self> {
        let destination = OwnerId::from(caller);
        (*group.owner() != destination).then_some(Self {
            group,
            destination,
            _private: (),
        })
    }

    /// `caller`'s administration of `group`, as the engine admits a group
    /// move. Production permits are minted only by the engine's gate.
    ///
    /// # Panics
    ///
    /// When `group` is `caller`'s own personal space.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn for_tests(group: crate::GroupId, caller: crate::UserId) -> Self {
        let owner = OwnerId::from(group);
        let roles = crate::OwnerRoles::scoped_to(caller, owner, crate::Role::admin());
        let admin = OwnerWritePermit {
            owner,
            authority: WriteAuthority::Administration,
            owner_scope: Some(OwnerScope::from_verified_roles(
                roles,
                None,
                crate::WriterAttribution {
                    by: caller.into_inner(),
                    via: None,
                },
            )),
            transfer_destination: None,
            delegated: None,
            reads: crate::authz::BoundReadSet::default(),
            read_scope: None,
            held_through_membership: false,
            _private: (),
        };
        Self::new(admin, caller).expect("a group move leaves the caller's personal space")
    }

    /// The group whose memories move.
    #[must_use]
    pub const fn group(&self) -> &OwnerId {
        self.group.owner()
    }

    /// The caller's personal space, where the memories move.
    #[must_use]
    pub const fn destination(&self) -> OwnerId {
        self.destination
    }

    /// The administration of the group this move was admitted on, for the
    /// backend's own owner-lifecycle checks.
    #[must_use]
    pub const fn group_permit(&self) -> &OwnerWritePermit {
        &self.group
    }
}

/// Unforgeable witness that engine admission already authorized the
/// agent-authored derived-memory write — owner write permit, supersedes
/// ownership/kind checks, and read authority on every declared origin and
/// reference target — before a storage backend performs the atomic derive
/// append.
#[derive(Debug, Clone, Copy)]
pub struct OperatorWriteProof {
    _private: (),
}

impl OperatorWriteProof {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self { _private: () }
    }
}

/// Unforgeable witness that engine admission already authorized the
/// memory/fact write or embedding-job claim that made an entity eligible
/// for an embedding write before a storage backend performs it.
#[derive(Debug, Clone, Copy)]
pub struct EmbeddingWriteProof {
    claim_fence: Option<(uuid::Uuid, uuid::Uuid)>,
    _private: (),
}

impl EmbeddingWriteProof {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            claim_fence: None,
            _private: (),
        }
    }

    #[must_use]
    pub(crate) const fn for_claim(claim: &crate::EmbeddingJobClaim) -> Self {
        Self {
            claim_fence: Some((claim.job_id, claim.claim_token)),
            _private: (),
        }
    }

    /// Test-only constructor for exercising a backend's claim fence.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub const fn for_claim_for_tests(claim: &crate::EmbeddingJobClaim) -> Self {
        Self::for_claim(claim)
    }

    /// Test-only constructor for exercising a backend's claimless direct write path.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub const fn for_direct_write_for_tests() -> Self {
        Self::new()
    }

    /// The durable job id and per-claim fencing token, when this write was
    /// authorized by a queue claim rather than direct entity admission.
    #[must_use]
    pub const fn claim_fence(self) -> Option<(uuid::Uuid, uuid::Uuid)> {
        self.claim_fence
    }
}

/// Unforgeable witness that the engine already authorized an owner-agnostic
/// operator maintenance action.
#[derive(Debug, Clone, Copy)]
pub struct OperatorMaintenanceProof {
    _private: (),
}

impl OperatorMaintenanceProof {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self { _private: () }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_move_moves_out_of_a_group_and_never_out_of_its_callers_own_space() {
        let caller = crate::UserId::new(uuid::Uuid::now_v7());
        let group = crate::GroupId::new(uuid::Uuid::now_v7());
        let admitted = GroupMovePermit::for_tests(group, caller);
        assert_eq!(*admitted.group(), OwnerId::from(group));
        assert_eq!(admitted.destination(), OwnerId::from(caller));

        let personal = OwnerWritePermit::admin_for_tests(OwnerId::from(caller));
        assert!(GroupMovePermit::new(personal, caller).is_none());
    }

    #[test]
    fn the_roles_a_permit_rechecks_match_the_ledger() {
        #[derive(serde::Deserialize)]
        struct Vector {
            #[serde(rename = "in")]
            input: [String; 1],
            out: bool,
        }
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json")).unwrap();
        let rows: Vec<Vector> =
            serde_json::from_value(vectors["Proxiima.OwnerAuthority.recheckedAtCommit"].clone())
                .unwrap();
        assert_eq!(rows.len(), 4);
        let subject = crate::UserId::new(uuid::Uuid::now_v7());
        let group = OwnerId::from(crate::GroupId::new(uuid::Uuid::now_v7()));
        let roles = || crate::OwnerRoles::for_subject(subject, [(group, crate::Role::editor())]);
        let context = |path| crate::AuthzContext::server_resolved(roles().unwrap(), path);
        for Vector {
            input: [source],
            out,
        } in rows
        {
            let (authz, owner) = match source.as_str() {
                "personalSpace" => (context(crate::AuthPath::HostBearer), OwnerId::from(subject)),
                "bearerMembership" => (context(crate::AuthPath::HostBearer), group),
                "delegatedMembership" => (context(crate::AuthPath::Delegated), group),
                "forwardedOrSystem" => (
                    crate::AuthzContext::unsealed_system_for_tests(roles().unwrap()),
                    group,
                ),
                other => panic!("unknown ledger role source {other}"),
            };
            assert_eq!(role_held_through_membership(&authz, owner), out, "{source}");
        }
    }
}
