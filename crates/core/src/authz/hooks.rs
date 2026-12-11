use std::fmt::Debug;

use crate::MemoryKind;
use crate::access::{EntityId, Relation};
use crate::authz::AuthzContext;
use crate::error::ProtocolError;
use crate::{GroupId, OwnerId};

/// Reason a hook denied an otherwise-allowed request.
#[derive(Debug)]
pub struct AuthzVeto(pub String);

/// Outcome reported to observers (audit). Fired on allow AND every denial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthzOutcome {
    Allowed,
    DeniedGrant,
    DeniedVeto,
    DeniedResolution,
    DeniedInternal,
}

/// Direction of a group membership mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembershipChange {
    Add,
    Remove,
}

/// A mutation scoped to one Goal's audience or selected work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalCollaborationChange {
    GrantAccess,
    RevokeAccess,
    Publish,
    Unpublish,
    BindWork,
    UnbindWork,
    AuthorWork,
    Edit,
    Fork,
}

impl GoalCollaborationChange {
    /// The tool argument that carries the Goal's handle for this change.
    #[must_use]
    pub fn goal_field(self) -> &'static str {
        match self {
            Self::AuthorWork | Self::Fork => "working_goal",
            Self::Edit => "goal",
            Self::GrantAccess
            | Self::RevokeAccess
            | Self::Publish
            | Self::Unpublish
            | Self::BindWork
            | Self::UnbindWork => "goal_handle",
        }
    }
}

/// What one gate checks on the resolved owner: each operation names the
/// part of the role it needs. A memory read or write needs the limit for that
/// direction to be at least `kind`; Goal work and owner administration are
/// capabilities of their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthzOperation {
    /// Read `kind` on the owner.
    ///
    /// Every engine read is gated, not only search. A set read (by-id and
    /// batch reads, lineage, edges, pins, sketches, counts, query) gates each
    /// owner in the caller's read set once, as `Read { kind: Fact }`, meaning
    /// "any read on this owner"; storage still applies the per-kind limits.
    /// An entry read (a citation or prior checked on a write path) gates only
    /// the entry's home owner, with the entry's real kind. A vetoed owner
    /// drops out of the read: its entries read exactly like absent ones.
    Read { kind: MemoryKind },
    /// Read a Goal of the owner ([`crate::Role::reads_goals`]). An entry
    /// read of a Goal gates its home owner with this.
    GoalRead,
    /// Write `kind` on the owner.
    Write { kind: MemoryKind },
    /// Set, modify, pause, resume or abandon a Goal of the owner
    /// ([`crate::Role::works_goals`]).
    GoalWork,
    /// Owner-level administration ([`crate::Role::administers`]).
    OwnerAdmin,
    /// Membership mutation audited by group, member, relation, and direction.
    Membership {
        change: MembershipChange,
        group: GroupId,
        member: OwnerId,
        relation: Relation,
    },
    /// Entity ownership move audited by entity and destination owner.
    /// There is no share: an owner transfer is the only cross-owner move,
    /// and the series leaves the source owner's view entirely.
    EntityTransfer { entity: EntityId, to_owner: OwnerId },
    /// Every memory of the resolved owner, a group, moving into the
    /// subject's own personal space. The move then asks [`Self::EntityTransfer`]
    /// for every version it would take, so a hook that vetoes one memory's
    /// transfer keeps the whole group where it is.
    GroupMoveToPersonal,
    /// A separate Goal authority route. The resolved owner is the captured
    /// Goal controller; storage rechecks both it and the operation's grant.
    GoalCollaboration {
        goal: crate::GoalHandle,
        change: GoalCollaborationChange,
    },
}

#[derive(Debug)]
pub struct AuthzInput<'a> {
    pub authz: &'a AuthzContext,
    pub requested: &'a OwnerId,
    pub resolved: &'a OwnerId,
    pub operation: AuthzOperation,
}

/// At most one per composed app. Remap requested -> target owner; MAY deny.
/// The resolved owner is still gated, so resolution cannot escalate.
pub trait OwnerResolver: Send + Sync + Debug + 'static {
    /// # Errors
    ///
    /// Returns a protocol error when the requested owner cannot be resolved.
    fn resolve(&self, authz: &AuthzContext, requested: &OwnerId) -> Result<OwnerId, ProtocolError>;
}

/// Zero or more, run in registration order. `veto` deny-only; `observe` is audit.
///
/// Reads are reported once per owner gated: a set read yields one decision
/// per owner in the caller's read set (`Read { kind: Fact }`), an entry read
/// one decision for the entry's home owner with its real kind. See
/// [`AuthzOperation::Read`]. Vetoing only some kinds on an owner is honoured
/// on entry reads; set reads are vetoed per owner, not per kind.
pub trait AuthorizationHook: Send + Sync + Debug + 'static {
    /// # Errors
    ///
    /// Returns [`AuthzVeto`] to deny an otherwise-authorized request.
    fn veto(&self, _input: &AuthzInput<'_>) -> Result<(), AuthzVeto> {
        Ok(())
    }

    fn observe(&self, _input: &AuthzInput<'_>, _outcome: AuthzOutcome) {}
}
