use std::borrow::Cow;
use std::fmt::Debug;
use std::ops::Deref;

use crate::MemoryId;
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
    /// A person hands a decision from their own space to the group `to_owner`,
    /// with the sentences of theirs that `give` names and no other. Asked
    /// too when they give the group one more sentence later, with the
    /// sentences they give then. A hook that vetoes [`Self::EntityTransfer`]
    /// out of a personal space decides this as well: the decision leaves the
    /// space the same way. Taking a sentence back asks nothing.
    DecisionShare {
        decision: MemoryId,
        to_owner: OwnerId,
        give: Vec<uuid::Uuid>,
    },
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

/// The caller's context as core shows it to an [`OwnerResolver`] and to every
/// [`AuthorizationHook`]: its claims and its
/// [`AuthProvenance`](crate::AuthProvenance), without the
/// [`SystemAuthority`](crate::SystemAuthority) seal.
///
/// A resolver or hook can keep a clone of what it is shown. So a context the
/// witness or its [`SystemContextSealer`](crate::SystemContextSealer)
/// sealed is shown as a copy without the seal, and a kept clone
/// grants what an unsealed context grants: no System read or write, no owner
/// administration, no owner export, import or erase, no group-admin
/// bootstrap and no operator maintenance
/// (`Proxiima.ErasureExport.shownRoute`,
/// `Proxiima.ErasureExport.a_shown_context_grants_no_owner_inverse`). Any
/// other context is shown as itself, without a copy.
///
/// [`AuthzContext::shown`] is the only way to one, so the sealed original
/// cannot be handed to a hook:
///
/// ```compile_fail
/// # use proxiima_core::{AuthorizationHook, AuthzContext, AuthzInput, AuthzOperation, OwnerId};
/// fn hand_over(hook: &dyn AuthorizationHook, sealed: &AuthzContext, owner: &OwnerId) {
///     let _ = hook.veto(&AuthzInput {
///         authz: sealed,
///         requested: owner,
///         resolved: owner,
///         operation: AuthzOperation::OwnerAdmin,
///     });
/// }
/// ```
///
/// nor to a resolver:
///
/// ```compile_fail
/// # use proxiima_core::{AuthzContext, OwnerId, OwnerResolver};
/// fn hand_over(resolver: &dyn OwnerResolver, sealed: &AuthzContext, owner: &OwnerId) {
///     let _ = resolver.resolve(sealed, owner);
/// }
/// ```
///
/// What compiles is the context it shows:
///
/// ```
/// # use proxiima_core::{AuthorizationHook, AuthzContext, AuthzInput, AuthzOperation, OwnerId, OwnerResolver};
/// fn show(
///     hook: &dyn AuthorizationHook,
///     resolver: &dyn OwnerResolver,
///     sealed: &AuthzContext,
///     owner: &OwnerId,
/// ) {
///     let shown = sealed.shown();
///     let _ = resolver.resolve(&shown, owner);
///     let _ = hook.veto(&AuthzInput {
///         authz: &shown,
///         requested: owner,
///         resolved: owner,
///         operation: AuthzOperation::OwnerAdmin,
///     });
/// }
/// ```
#[derive(Debug)]
pub struct ShownContext<'a>(Cow<'a, AuthzContext>);

impl AuthzContext {
    /// This context as core shows it to resolvers and hooks: itself, or a
    /// copy without its [`SystemAuthority`](crate::SystemAuthority) seal when
    /// it carries one. See [`ShownContext`].
    #[must_use]
    pub fn shown(&self) -> ShownContext<'_> {
        ShownContext(match self.system_seal {
            None => Cow::Borrowed(self),
            Some(_) => Cow::Owned(Self {
                system_seal: None,
                ..self.clone()
            }),
        })
    }
}

impl Deref for ShownContext<'_> {
    type Target = AuthzContext;

    fn deref(&self) -> &AuthzContext {
        &self.0
    }
}

#[derive(Debug)]
pub struct AuthzInput<'a> {
    pub authz: &'a ShownContext<'a>,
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
    fn resolve(
        &self,
        authz: &ShownContext<'_>,
        requested: &OwnerId,
    ) -> Result<OwnerId, ProtocolError>;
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
