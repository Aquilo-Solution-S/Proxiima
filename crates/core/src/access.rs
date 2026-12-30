//! Owner-role access vocabulary.

use std::collections::HashMap;

use async_trait::async_trait;
use thiserror::Error;
use uuid::Uuid;

use crate::{GoalId, GroupId, MemoryId, MemoryKind, OwnerId, UserId};

impl<'de> serde::Deserialize<'de> for Role {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        struct Raw {
            read: AccessCeiling,
            write: AccessCeiling,
            goals: GoalAccess,
            administers: bool,
            manage: bool,
        }
        let raw = Raw::deserialize(deserializer)?;
        let role = Self::new(raw.read, raw.write)
            .map_err(serde::de::Error::custom)?
            .with_goals(raw.goals);
        Ok(Self {
            administers: raw.administers,
            manage: raw.manage,
            ..role
        })
    }
}

/// How far up the memory ladder a role reads or writes.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    sqlx::Type,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[sqlx(type_name = "proxiima_core.memory_ceiling", rename_all = "lowercase")]
pub enum AccessCeiling {
    None,
    Fact,
    Abstraction,
    Perspective,
}

impl AccessCeiling {
    /// The database label, as `#[sqlx(rename_all = "lowercase")]` encodes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Fact => "fact",
            Self::Abstraction => "abstraction",
            Self::Perspective => "perspective",
        }
    }

    /// The ceiling [`Self::as_str`] names `label`, or `None` for any other word.
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        [Self::None, Self::Fact, Self::Abstraction, Self::Perspective]
            .into_iter()
            .find(|ceiling| ceiling.as_str() == label)
    }

    #[must_use]
    pub const fn rank(self) -> u8 {
        // `Proxiima.OwnerAuthority.AccessCeiling.rank`.
        self as u8
    }

    /// The lowest ceiling that covers `kind`: a memory kind's place on the
    /// access ladder (`Proxiima.OwnerAuthority.coveringCeiling`). A
    /// Goal is intent, not memory, and is not on this ladder: what a role
    /// may do with Goals is [`Role::goals`].
    #[must_use]
    pub const fn covering(kind: MemoryKind) -> Self {
        match kind {
            MemoryKind::Fact => Self::Fact,
            MemoryKind::Abstraction => Self::Abstraction,
            MemoryKind::Perspective => Self::Perspective,
        }
    }

    #[must_use]
    pub const fn allows(self, kind: MemoryKind) -> bool {
        // `Proxiima.OwnerAuthority.covers`.
        Self::covering(kind).rank() <= self.rank()
    }

    /// The highest kind this limit covers; `None` covers none.
    #[must_use]
    pub const fn top(self) -> Option<MemoryKind> {
        match self {
            Self::None => None,
            Self::Fact => Some(MemoryKind::Fact),
            Self::Abstraction => Some(MemoryKind::Abstraction),
            Self::Perspective => Some(MemoryKind::Perspective),
        }
    }
}

/// What a role may do with the owner's Goals: nothing, read them, or work
/// them (set, modify, transition). Its own chain beside the memory ladder
/// (`GoalAccess` in `lean/Causa/Owner.lean`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    sqlx::Type,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[sqlx(type_name = "proxiima_core.goal_access", rename_all = "lowercase")]
pub enum GoalAccess {
    None,
    Reads,
    Works,
}

impl GoalAccess {
    /// The database label, as `#[sqlx(rename_all = "lowercase")]` encodes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Reads => "reads",
            Self::Works => "works",
        }
    }

    /// The access [`Self::as_str`] names `label`, or `None` for any other word.
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        [Self::None, Self::Reads, Self::Works]
            .into_iter()
            .find(|access| access.as_str() == label)
    }

    #[must_use]
    pub const fn rank(self) -> u8 {
        // `Proxiima.OwnerAuthority.GoalAccess.rank`.
        self as u8
    }
}

/// What a forwarding credential states the party it acts for reaches at its
/// owner: the highest memory kind it reads, and its Goal access. The edge
/// meets the forwarder's policy role with it, so a forwarded request reads
/// no more than that party (`Proxiima.Authentication.forwardedReadLimit`,
/// `Proxiima.Authentication.forwardedGoalLimit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForwardedReach {
    pub read: AccessCeiling,
    pub goals: GoalAccess,
}

impl ForwardedReach {
    /// The reach of a party that reads every memory kind and works Goals:
    /// the policy role alone limits it.
    pub const WHOLE: Self = Self {
        read: AccessCeiling::Perspective,
        goals: GoalAccess::Works,
    };
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AccessError {
    #[error("write ceiling exceeds read ceiling")]
    WriteExceedsRead,
    #[error("personal roles are derived, not resolver-provided")]
    DerivedOwnerOverride,
    #[error("owner access resolution failed: {0}")]
    Resolution(String),
    /// A read needed to resolve current access could not complete.
    #[error("owner access temporarily unavailable: {0}")]
    Unavailable(String),
    /// A stored access row could not be decoded as a valid role.
    #[error("stored owner access is invalid: {0}")]
    InvalidRow(String),
    #[error("subject {0:?} is registered as a group owner")]
    SubjectIsGroup(UserId),
}

/// Two ceilings over the memory ladder and three capabilities: what the role
/// may do with the owner's Goals, whether it administers the owner, whether
/// it manages the group. No capability follows from a ceiling (`Role` in
/// `lean/Causa/Owner.lean`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, schemars::JsonSchema)]
pub struct Role {
    read: AccessCeiling,
    write: AccessCeiling,
    goals: GoalAccess,
    administers: bool,
    manage: bool,
}

impl Role {
    /// A role over memory alone: no Goals, no administration, no management.
    /// Add those with [`Self::with_goals`], [`Self::administering`] and
    /// [`Self::managing`].
    ///
    /// # Errors
    ///
    /// Returns [`AccessError::WriteExceedsRead`] when `write` is above `read`.
    pub const fn new(read: AccessCeiling, write: AccessCeiling) -> Result<Self, AccessError> {
        // `Proxiima.OwnerAuthority.ceilingAdmitted`.
        if write.rank() > read.rank() {
            return Err(AccessError::WriteExceedsRead);
        }
        Ok(Self {
            read,
            write,
            goals: GoalAccess::None,
            administers: false,
            manage: false,
        })
    }

    #[must_use]
    pub const fn with_goals(self, goals: GoalAccess) -> Self {
        Self { goals, ..self }
    }

    #[must_use]
    pub const fn administering(self) -> Self {
        Self {
            administers: true,
            ..self
        }
    }

    #[must_use]
    pub const fn managing(self) -> Self {
        Self {
            manage: true,
            ..self
        }
    }

    /// Everything over one's own scope except management: a personal owner
    /// has no membership to manage.
    #[must_use]
    pub const fn personal() -> Self {
        Self {
            read: AccessCeiling::Perspective,
            write: AccessCeiling::Perspective,
            goals: GoalAccess::Works,
            administers: true,
            manage: false,
        }
    }

    /// Reads every kind, writes none, works Goals.
    #[must_use]
    pub const fn viewer() -> Self {
        Self {
            read: AccessCeiling::Perspective,
            write: AccessCeiling::None,
            goals: GoalAccess::Works,
            administers: false,
            manage: false,
        }
    }

    /// Facts in and out only, no Goals.
    #[must_use]
    pub const fn ingest() -> Self {
        Self {
            read: AccessCeiling::Fact,
            write: AccessCeiling::Fact,
            goals: GoalAccess::None,
            administers: false,
            manage: false,
        }
    }

    /// Writes every memory kind and works Goals, without administration.
    #[must_use]
    pub const fn editor() -> Self {
        Self {
            read: AccessCeiling::Perspective,
            write: AccessCeiling::Perspective,
            goals: GoalAccess::Works,
            administers: false,
            manage: false,
        }
    }

    /// Everything, including administration and management.
    #[must_use]
    pub const fn admin() -> Self {
        Self {
            read: AccessCeiling::Perspective,
            write: AccessCeiling::Perspective,
            goals: GoalAccess::Works,
            administers: true,
            manage: true,
        }
    }

    /// The role whose only limits are `reach`: memory read and written no
    /// higher than its ceiling, and Goals no further than its Goal access.
    /// Meeting another role with it lowers only those
    /// (`Proxiima.Authentication.forwardedReadLimit`,
    /// `Proxiima.Authentication.forwardedGoalLimit`).
    pub(crate) const fn within(reach: ForwardedReach) -> Self {
        Self {
            read: reach.read,
            write: reach.read,
            goals: reach.goals,
            administers: true,
            manage: true,
        }
    }

    // `Proxiima.Authentication.forwardingCap`.
    const fn forwarding_cap() -> Self {
        Self {
            read: AccessCeiling::Perspective,
            write: AccessCeiling::Perspective,
            goals: GoalAccess::Reads,
            administers: false,
            manage: false,
        }
    }

    #[must_use]
    pub const fn may_read(self, kind: MemoryKind) -> bool {
        self.read.allows(kind)
    }

    #[must_use]
    pub const fn may_write(self, kind: MemoryKind) -> bool {
        self.write.allows(kind)
    }

    /// Reading one entry of `kind`: a memory by the read limit, a Goal by
    /// reading Goals.
    #[must_use]
    pub const fn may_read_entry(self, kind: crate::EntityKind) -> bool {
        match MemoryKind::of(kind) {
            Some(kind) => self.may_read(kind),
            None => self.reads_goals(),
        }
    }

    #[must_use]
    pub const fn manages(self) -> bool {
        self.manage
    }

    #[must_use]
    pub const fn goals(self) -> GoalAccess {
        self.goals
    }

    /// Reads the owner's Goals.
    #[must_use]
    pub const fn reads_goals(self) -> bool {
        self.goals.rank() >= GoalAccess::Reads.rank()
    }

    /// Goal work on the owner: setting, modifying and transitioning its
    /// Goals. It is the role's own capability: the write ceiling bounds the
    /// owner's memory, not its work, so a viewer member works a group's Goals
    /// and still writes none of its Facts or Perspectives.
    #[must_use]
    pub const fn works_goals(self) -> bool {
        self.goals.rank() >= GoalAccess::Works.rank()
    }

    /// Forgets and restores the owner's Goals. The Facts that tell of a Goal go and come back
    /// with it, so the role also writes the owner's Facts: a viewer works Goals and forgets none.
    /// `Proxiima.OwnerAuthority.goalForgetAdmitted`,
    /// `Proxiima.OwnerAuthority.an_editor_forgets_a_goal_and_a_viewer_does_not`.
    #[must_use]
    pub const fn forgets_goals(self) -> bool {
        self.works_goals() && self.may_write(MemoryKind::Fact)
    }

    /// Owner-level administration: transfer, erase, the graph overview, and
    /// achieving, decomposing and sharing the owner's Goals. Membership
    /// changes and group transfers also need [`Self::manages`].
    #[must_use]
    pub const fn administers(self) -> bool {
        self.administers
    }

    #[must_use]
    pub const fn read_ceiling(self) -> AccessCeiling {
        self.read
    }

    /// Whether a member with this role hands the space of `kind` a decision
    /// from their own space. Administration is not needed.
    /// `Proxiima.OwnerAuthority.shareConsent`,
    /// `Proxiima.OwnerAuthority.an_editor_shares_and_a_viewer_does_not`,
    /// `Proxiima.OwnerAuthority.only_a_writer_shares`,
    /// `Proxiima.OwnerAuthority.a_share_never_reaches_a_person`.
    #[must_use]
    pub const fn may_share_into(self, kind: crate::verbs::decision::SpaceKind) -> bool {
        match kind {
            crate::verbs::decision::SpaceKind::Personal => false,
            crate::verbs::decision::SpaceKind::Group => self.may_write(MemoryKind::Perspective),
        }
    }

    #[must_use]
    pub const fn write_ceiling(self) -> AccessCeiling {
        self.write
    }

    /// Greatest role no more powerful than either input.
    ///
    /// Delegated authority uses this as a ceiling: later membership promotion
    /// cannot widen a grant. Redemption separately requires current membership
    /// still to dominate the recorded ceiling, so demotion fails closed.
    ///
    /// See `Causa.Role.meet`.
    #[must_use]
    pub const fn meet(self, other: Self) -> Self {
        Self {
            read: if self.read.rank() <= other.read.rank() {
                self.read
            } else {
                other.read
            },
            write: if self.write.rank() <= other.write.rank() {
                self.write
            } else {
                other.write
            },
            goals: if self.goals.rank() <= other.goals.rank() {
                self.goals
            } else {
                other.goals
            },
            administers: self.administers && other.administers,
            manage: self.manage && other.manage,
        }
    }

    /// Least role at least as powerful as either input: the stronger ceilings
    /// and Goal access, and each capability when either has it.
    ///
    /// A member who holds two relations in one group holds both, so their role
    /// for that group is the join (`Causa.Role.join`).
    /// `write <= read` holds because each input satisfies it and max is
    /// monotone.
    #[must_use]
    pub const fn join(self, other: Self) -> Self {
        Self {
            read: if self.read.rank() >= other.read.rank() {
                self.read
            } else {
                other.read
            },
            write: if self.write.rank() >= other.write.rank() {
                self.write
            } else {
                other.write
            },
            goals: if self.goals.rank() >= other.goals.rank() {
                self.goals
            } else {
                other.goals
            },
            administers: self.administers || other.administers,
            manage: self.manage || other.manage,
        }
    }

    /// Whether `self` contains every capability in `required`.
    #[must_use]
    pub const fn dominates(self, required: Self) -> bool {
        self.read.rank() >= required.read.rank()
            && self.write.rank() >= required.write.rank()
            && self.goals.rank() >= required.goals.rank()
            && (!required.administers || self.administers)
            && (!required.manage || self.manage)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerRoles {
    subject: UserId,
    roles: HashMap<OwnerId, Role>,
}

impl OwnerRoles {
    /// A verified forwarding claim has no role until its owner is resolved.
    pub(crate) fn without_access(subject: UserId) -> Self {
        Self {
            subject,
            roles: HashMap::new(),
        }
    }
    /// The one role rule: the owner equal to the subject's own id holds
    /// [`Role::personal`]; any other owner holds the subject's membership role
    /// in it, or nothing. A Group named more than once (a member holding
    /// several relations in one group) resolves to the [`Role::join`] of its
    /// roles, whatever order the resolver yields them in.
    ///
    /// See `Causa.Owner.ofUser`.
    ///
    /// # Errors
    ///
    /// Returns [`AccessError::DerivedOwnerOverride`] if the resolver names the
    /// subject's own id; its role is derived by the kernel rule.
    pub fn for_subject<I>(subject: UserId, group_roles: I) -> Result<Self, AccessError>
    where
        I: IntoIterator<Item = (OwnerId, Role)>,
    {
        let own = OwnerId::from(subject);
        let mut roles = HashMap::new();
        roles.insert(own, Role::personal());
        for (owner, role) in group_roles {
            if owner == own {
                return Err(AccessError::DerivedOwnerOverride);
            }
            roles
                .entry(owner)
                .and_modify(|held: &mut Role| *held = held.join(role))
                .or_insert(role);
        }
        Ok(Self { subject, roles })
    }

    /// The same map with one more host-resolved Group role — the entry the
    /// resolver answered on demand instead of in the eager enumeration.
    /// `role` is the resolver's whole answer for `group` (its relations
    /// already joined, as [`Self::for_subject`] joins them), so it replaces an
    /// earlier entry rather than joining it: a later answer after a demotion is
    /// never widened by the stale one. The subject's own id is a kernel rule,
    /// never a resolver's answer, so an answer naming it is dropped.
    #[must_use]
    pub fn with_group_role(mut self, group: GroupId, role: Role) -> Self {
        let owner = OwnerId::from(group);
        if owner != OwnerId::from(self.subject) {
            self.roles.insert(owner, role);
        }
        self
    }

    #[must_use]
    pub const fn subject(&self) -> UserId {
        self.subject
    }

    #[must_use]
    pub(crate) fn scoped_to(subject: UserId, owner: OwnerId, role: Role) -> Self {
        let mut roles = HashMap::new();
        roles.insert(owner, role);
        Self { subject, roles }
    }

    #[must_use]
    pub fn empty_for_subject(subject: UserId) -> Self {
        let mut roles = HashMap::new();
        roles.insert(OwnerId::from(subject), Role::personal());
        Self { subject, roles }
    }

    /// Whether `owner` is the subject's own id.
    #[must_use]
    pub fn is_own(&self, owner: &OwnerId) -> bool {
        *owner == OwnerId::from(self.subject)
    }

    #[must_use]
    pub fn role_for(&self, owner: &OwnerId) -> Option<Role> {
        // Access comes from a role on the owner: queries, tags, lists and pins create no audience, pins grant no target access, and nesting gathers no memories.
        self.roles.get(owner).copied()
    }

    #[must_use]
    pub fn may_read(&self, owner: &OwnerId, kind: MemoryKind) -> bool {
        self.role_for(owner).is_some_and(|role| role.may_read(kind))
    }

    #[must_use]
    pub fn may_write(&self, owner: &OwnerId, kind: MemoryKind) -> bool {
        self.role_for(owner)
            .is_some_and(|role| role.may_write(kind))
    }

    #[must_use]
    pub fn reads_goals(&self, owner: &OwnerId) -> bool {
        self.role_for(owner).is_some_and(Role::reads_goals)
    }

    #[must_use]
    pub fn works_goals(&self, owner: &OwnerId) -> bool {
        self.role_for(owner).is_some_and(Role::works_goals)
    }

    #[must_use]
    pub fn administers(&self, owner: &OwnerId) -> bool {
        self.role_for(owner).is_some_and(Role::administers)
    }

    /// A personal owner never manages: the subject's own id is refused before
    /// any role is read.
    ///
    /// See `Causa.may_manage`.
    #[must_use]
    pub fn may_manage(&self, owner: &OwnerId) -> bool {
        !self.is_own(owner) && self.role_for(owner).is_some_and(Role::manages)
    }

    /// Whether each required owner role is covered by this subject's role for that owner.
    pub(crate) fn all_roles_dominate(&self, required: &Self) -> bool {
        required.roles.iter().all(|(owner, required_role)| {
            self.role_for(owner)
                .is_some_and(|role| role.dominates(*required_role))
        })
    }

    /// Owners readable at `kind`, the subject's own id first, then by id: the
    /// order of memory spaces.
    #[must_use]
    pub fn readable_owners(&self, kind: MemoryKind) -> Vec<OwnerId> {
        self.ordered(|role| role.may_read(kind))
    }

    /// Owners writable at `kind`, ordered as [`Self::readable_owners`].
    #[must_use]
    pub fn writable_owners(&self, kind: MemoryKind) -> Vec<OwnerId> {
        self.ordered(|role| role.may_write(kind))
    }

    /// Owners whose Goals the subject reads, ordered as
    /// [`Self::readable_owners`].
    #[must_use]
    pub fn goal_reading_owners(&self) -> Vec<OwnerId> {
        self.ordered(Role::reads_goals)
    }

    /// Owners whose Goals the subject works, ordered as
    /// [`Self::readable_owners`].
    #[must_use]
    pub fn goal_working_owners(&self) -> Vec<OwnerId> {
        self.ordered(Role::works_goals)
    }

    fn ordered(&self, keep: impl Fn(Role) -> bool) -> Vec<OwnerId> {
        let mut owners: Vec<OwnerId> = self
            .roles
            .iter()
            .filter_map(|(owner, role)| keep(*role).then_some(*owner))
            .collect();
        // `Proxiima.OwnerAuthority.ownerListOrder`.
        owners.sort_by_key(|owner| (!self.is_own(owner), *owner));
        owners
    }
}

/// The forwarding ceilings accepted by a host policy.
///
/// ```compile_fail
/// use proxiima_core::{ForwarderRole, Role};
/// let _ = ForwarderRole::new(Role::personal());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwarderRole {
    Viewer,
    Ingest,
    Editor,
}

impl ForwarderRole {
    /// The preset under the forwarding cap: a forwarded request reads Goals
    /// at most, and neither administers nor manages.
    #[must_use]
    pub const fn role(self) -> Role {
        match self {
            Self::Viewer => Role::viewer(),
            Self::Ingest => Role::ingest(),
            Self::Editor => Role::editor(),
        }
        .meet(Role::forwarding_cap())
    }
}

/// An owner with what the registry holds, or shall hold, them as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisteredOwner {
    Personal(UserId),
    Group(GroupId),
}

impl From<RegisteredOwner> for OwnerId {
    fn from(owner: RegisteredOwner) -> Self {
        match owner {
            RegisteredOwner::Personal(user) => user.into(),
            RegisteredOwner::Group(group) => group.into(),
        }
    }
}

/// What the owner registry answers for a verified forwarded owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardedOwner {
    /// The store holds the owner as a person: the forwarder acts for them at
    /// this capped role.
    Person(ForwarderRole),
    /// The store holds the owner as a group, at the same role.
    Group(ForwarderRole),
    /// The store holds no such owner. A call at its owner registers them when
    /// the credential says what they are; the owner erase acts on it as it is.
    Unregistered,
}

#[async_trait]
pub trait OwnerAccessPort: Send + Sync {
    /// # Errors
    ///
    /// Returns [`AccessError`] when the host cannot resolve access roles.
    async fn resolve_roles_for_subject(&self, subject: UserId) -> Result<OwnerRoles, AccessError>;

    /// Whether this subject must bind every request to a verified owner claim.
    /// This reads policy only, without resolving any target owner.
    ///
    /// # Errors
    ///
    /// Returns [`AccessError`] when the policy port is unavailable.
    fn is_forwarder(&self, _subject: UserId) -> Result<bool, AccessError> {
        Ok(false)
    }

    /// Resolve the policy role for exactly one verified owner, or that the
    /// registry does not hold it; `None` when this subject forwards nothing.
    /// Ordinary memberships never contribute to this answer. Callers check
    /// claim/selection agreement before invoking this target-owner probe.
    ///
    /// # Errors
    ///
    /// Returns [`AccessError`] when the registry or policy cannot be read.
    async fn resolve_forwarded_owner_role(
        &self,
        _subject: UserId,
        _owner: OwnerId,
    ) -> Result<Option<ForwardedOwner>, AccessError> {
        Ok(None)
    }

    /// Register `owner`, whom the store does not hold, as what the verified
    /// credential of the forwarder `subject` says they are. An id the store
    /// holds by now stays what it is, and a removed person stays removed: the
    /// caller resolves the owner again for the outcome.
    ///
    /// The default registers nobody, so the call is refused as before: a host
    /// that keeps its own registry decides who enters it.
    ///
    /// # Errors
    ///
    /// Returns [`AccessError`] when the registry cannot be written.
    async fn register_forwarded_owner(
        &self,
        _subject: UserId,
        _owner: RegisteredOwner,
    ) -> Result<(), AccessError> {
        Ok(())
    }

    /// Resolve only the role `subject` holds in `group`, on demand.
    ///
    /// Same host-resolved currency as [`Self::resolve_roles_for_subject`],
    /// asked one Group at a time. A host that serves many parties from one
    /// trusted forwarder subject cannot bound the eager map — it grows with
    /// the number of Group owners, not with the request — so the edge asks
    /// per selected Group instead. `Ok(None)` is "no role", which every
    /// caller must treat as a refusal; it is never a reason to fall back to
    /// a caller-supplied role.
    ///
    /// Typed on [`GroupId`]: a Personal owner is a kernel rule (the subject's
    /// own is `personal`, anyone else's is no role) and never a resolver's
    /// answer, so it cannot be asked here.
    ///
    /// The default implementation answers out of the eager map, so every
    /// existing implementor keeps its current behavior byte for byte.
    /// Override it when a single-group probe is cheaper than the full
    /// enumeration.
    ///
    /// # Errors
    ///
    /// Returns [`AccessError`] when the host cannot resolve access roles.
    async fn resolve_group_role(
        &self,
        subject: UserId,
        group: GroupId,
    ) -> Result<Option<Role>, AccessError> {
        Ok(self
            .resolve_roles_for_subject(subject)
            .await?
            .role_for(&OwnerId::from(group)))
    }
}

/// The stored name of a membership preset. Authorization reads the preset's
/// [`Role`] ([`Self::role`]), never the name.
///
/// Wire spelling is [`Self::as_str`], the lowercase variant name.
/// [`std::str::FromStr`] folds case so a tool arg is not casing-sensitive.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type, serde::Serialize, schemars::JsonSchema,
)]
#[sqlx(
    type_name = "proxiima_core.membership_relation",
    rename_all = "lowercase"
)]
#[serde(rename_all = "lowercase")]
pub enum Relation {
    Admin,
    Editor,
    Viewer,
    Ingest,
}

impl Relation {
    /// Every relation, in the order of the database enum.
    pub const ALL: [Self; 4] = [Self::Admin, Self::Editor, Self::Viewer, Self::Ingest];

    #[must_use]
    pub const fn role(self) -> Role {
        match self {
            Self::Admin => Role::admin(),
            Self::Editor => Role::editor(),
            Self::Viewer => Role::viewer(),
            Self::Ingest => Role::ingest(),
        }
    }

    /// The wire / database label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Editor => "editor",
            Self::Viewer => "viewer",
            Self::Ingest => "ingest",
        }
    }
}

impl std::fmt::Display for Relation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A membership relation that is none of [`Relation::ALL`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelationParseError;

impl std::fmt::Display for RelationParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names = Relation::ALL.map(Relation::as_str).join(", ");
        write!(f, "relation must be one of: {names}")
    }
}

impl std::error::Error for RelationParseError {}

impl std::str::FromStr for Relation {
    type Err = RelationParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        // Accept the lowercase storage labels in any ASCII case.
        Self::ALL
            .into_iter()
            .find(|relation| relation.as_str().eq_ignore_ascii_case(raw))
            .ok_or(RelationParseError)
    }
}

impl<'de> serde::Deserialize<'de> for Relation {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntityId {
    Memory(MemoryId),
    Goal(GoalId),
}

impl EntityId {
    #[must_use]
    pub const fn uuid(&self) -> Uuid {
        match self {
            Self::Memory(memory_id) => memory_id.into_inner(),
            Self::Goal(goal_id) => goal_id.into_inner(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MembershipRow {
    pub group: GroupId,
    pub role: Role,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one role rule: the subject's own id is personal, another user's id
    /// is no role, and a group is the membership role.
    #[test]
    fn a_subject_reads_its_own_owner_as_personal_and_another_users_as_none() {
        let subject = UserId::new(uuid::Uuid::now_v7());
        let other = UserId::new(uuid::Uuid::now_v7());
        let group = GroupId::new(uuid::Uuid::now_v7());
        let roles =
            OwnerRoles::for_subject(subject, [(OwnerId::from(group), Role::viewer())]).unwrap();

        assert_eq!(
            roles.role_for(&OwnerId::from(subject)),
            Some(Role::personal())
        );
        assert_eq!(roles.role_for(&OwnerId::from(other)), None);
        assert!(!roles.may_read(&OwnerId::from(other), MemoryKind::Fact));
        assert_eq!(roles.role_for(&OwnerId::from(group)), Some(Role::viewer()));
        assert_eq!(
            roles.readable_owners(MemoryKind::Fact).first(),
            Some(&OwnerId::from(subject)),
            "the subject's own space comes first"
        );
    }

    #[test]
    fn role_write_is_never_above_read() {
        assert!(Role::new(AccessCeiling::Fact, AccessCeiling::Perspective).is_err());
        assert!(Role::new(AccessCeiling::Perspective, AccessCeiling::Abstraction).is_ok());
    }

    #[test]
    fn builtin_roles_match_lean_owner_rules() {
        for kind in MemoryKind::ALL {
            assert!(Role::personal().may_read(kind));
            assert!(Role::personal().may_write(kind));
            assert!(Role::viewer().may_read(kind));
            assert!(!Role::viewer().may_write(kind));
        }
        assert!(!Role::personal().manages());
        assert!(!Role::viewer().manages());
        assert!(Role::admin().manages());
        // No capability follows from a ceiling: a viewer works Goals and
        // writes nothing, an ingest writes Facts and reads no Goal.
        assert!(Role::viewer().works_goals() && !Role::viewer().administers());
        assert!(!Role::ingest().reads_goals());
        assert!(Role::editor().works_goals() && !Role::editor().administers());
        assert!(Role::personal().administers() && Role::admin().administers());
    }

    #[test]
    fn owner_roles_auto_include_subject_personal_owner() {
        let subject = UserId::new(uuid::Uuid::now_v7());
        let other = UserId::new(uuid::Uuid::now_v7());
        let group = GroupId::new(uuid::Uuid::now_v7());
        let owner = OwnerId::from(group);

        let roles = OwnerRoles::for_subject(subject, [(owner, Role::editor())]).unwrap();

        assert!(roles.administers(&OwnerId::from(subject)));
        assert!(!roles.may_manage(&OwnerId::from(subject)));
        assert!(!roles.may_read(&OwnerId::from(other), MemoryKind::Fact));

        assert!(roles.may_write(&owner, MemoryKind::Perspective));
        assert!(roles.works_goals(&owner));
        assert!(!roles.administers(&owner));
    }

    #[test]
    fn owner_roles_reject_personal_overrides() {
        let subject = UserId::new(uuid::Uuid::now_v7());
        assert!(
            OwnerRoles::for_subject(subject, [(OwnerId::from(subject), Role::admin())]).is_err()
        );
    }

    /// A port that implements only the eager enumeration still answers the
    /// per-group question, through the default method.
    #[tokio::test]
    async fn the_default_per_group_method_answers_out_of_the_eager_map() {
        let subject = UserId::new(uuid::Uuid::now_v7());
        let mapped = GroupId::new(uuid::Uuid::now_v7());
        let unmapped = GroupId::new(uuid::Uuid::now_v7());
        let port = EagerOnlyAccess {
            roles: OwnerRoles::for_subject(subject, [(OwnerId::from(mapped), Role::editor())])
                .unwrap(),
        };

        assert_eq!(
            port.resolve_group_role(subject, mapped).await.unwrap(),
            Some(Role::editor())
        );
        assert_eq!(
            port.resolve_group_role(subject, unmapped).await.unwrap(),
            None,
            "a group the map lacks is no role, never a default one"
        );
    }

    /// `join` mirrors `Role.join` in `lean/Causa/Owner.lean`: the
    /// stronger ceiling per capability, manage when either manages.
    #[test]
    fn join_is_the_stronger_capability_of_each() {
        let presets = [
            Role::personal(),
            Role::viewer(),
            Role::ingest(),
            Role::editor(),
            Role::admin(),
        ];
        for x in presets {
            for y in presets {
                let joined = x.join(y);
                assert!(joined.dominates(x) && joined.dominates(y));
                assert_eq!(joined, y.join(x));
                assert!(joined.write_ceiling().rank() <= joined.read_ceiling().rank());
            }
        }
        assert_eq!(Role::viewer().join(Role::admin()), Role::admin());
        assert_eq!(Role::editor().join(Role::viewer()), Role::editor());
        let both = Role::viewer().join(Role::ingest());
        assert!(both.works_goals());
        assert!(both.may_write(MemoryKind::Fact));
        assert!(!both.may_write(MemoryKind::Abstraction));
        assert!(!both.manages());
    }

    /// A member holding several relations in one group resolves to their
    /// join, in whichever order the resolver yields them. The storage
    /// resolver yields them in enum order, `admin` first: before the join, the
    /// last and weakest row won.
    #[test]
    fn several_relations_in_one_group_resolve_to_their_join() {
        let subject = UserId::new(uuid::Uuid::now_v7());
        let owner = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
        for rows in [
            [Role::admin(), Role::viewer()],
            [Role::viewer(), Role::admin()],
        ] {
            let roles = OwnerRoles::for_subject(subject, rows.map(|role| (owner, role))).unwrap();
            assert_eq!(roles.role_for(&owner), Some(Role::admin()));
        }
        let roles =
            OwnerRoles::for_subject(subject, [(owner, Role::ingest()), (owner, Role::viewer())])
                .unwrap();
        assert_eq!(
            roles.role_for(&owner),
            Some(Role::viewer().join(Role::ingest()))
        );
    }

    /// The entry lands in the map, a later whole answer replaces an earlier
    /// one, and the derived personal entry is untouched.
    #[test]
    fn a_group_role_folds_into_the_map() {
        let subject = UserId::new(uuid::Uuid::now_v7());
        let group = GroupId::new(uuid::Uuid::now_v7());
        let roles = OwnerRoles::for_subject(subject, [])
            .unwrap()
            .with_group_role(group, Role::viewer())
            .with_group_role(group, Role::editor());
        assert_eq!(roles.role_for(&OwnerId::from(group)), Some(Role::editor()));
        assert_eq!(
            roles.role_for(&OwnerId::from(subject)),
            Some(Role::personal())
        );
        let demoted = roles.with_group_role(group, Role::viewer());
        assert_eq!(
            demoted.role_for(&OwnerId::from(group)),
            Some(Role::viewer()),
            "a later answer after a demotion is not widened by the stale one"
        );
    }

    #[test]
    fn forwarded_owner_roles_use_only_their_declared_ceilings() {
        for (forwarding, role) in [
            (
                ForwarderRole::Viewer,
                Role::viewer().with_goals(GoalAccess::Reads),
            ),
            (ForwarderRole::Ingest, Role::ingest()),
            (
                ForwarderRole::Editor,
                Role::editor().with_goals(GoalAccess::Reads),
            ),
        ] {
            assert_eq!(forwarding.role(), role);
            assert!(!forwarding.role().manages());
            assert!(!forwarding.role().works_goals());
            assert!(!forwarding.role().administers());
        }
    }

    #[test]
    fn share_consent_matches_ledger_vectors() {
        use crate::verbs::decision::SpaceKind;
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../tests/ledger_vectors.json"))
                .expect("ledger vectors");
        let cases = vectors["Proxiima.OwnerAuthority.shareConsent"]
            .as_array()
            .expect("share consent table");
        assert_eq!(cases.len(), 8);
        for case in cases {
            let space = match case["in"][0].as_str().expect("space") {
                "personal" => SpaceKind::Personal,
                "group" => SpaceKind::Group,
                other => panic!("unknown space {other}"),
            };
            let write = [
                AccessCeiling::None,
                AccessCeiling::Fact,
                AccessCeiling::Abstraction,
                AccessCeiling::Perspective,
            ]
            .into_iter()
            .find(|ceiling| case["in"][1] == ceiling.as_str())
            .expect("a write ceiling");
            // Neither administration nor management changes the answer.
            let role = Role::new(AccessCeiling::Perspective, write).expect("a role");
            for role in [role, role.administering().managing()] {
                assert_eq!(case["out"], role.may_share_into(space), "{case}");
            }
        }
    }

    #[test]
    fn role_deserialization_rechecks_write_ceiling() {
        let valid = serde_json::json!({
            "read": "Perspective", "write": "Abstraction", "goals": "Works",
            "administers": false, "manage": false,
        });
        let role: Role = serde_json::from_value(valid).expect("valid role");
        assert_eq!(role.read_ceiling(), AccessCeiling::Perspective);
        assert!(role.works_goals());
        let invalid = serde_json::json!({
            "read": "Fact", "write": "Perspective", "goals": "None",
            "administers": false, "manage": false,
        });
        assert!(serde_json::from_value::<Role>(invalid).is_err());
    }

    /// Implements the eager method only: the per-group method it inherits is
    /// exactly the default under test.
    struct EagerOnlyAccess {
        roles: OwnerRoles,
    }

    #[async_trait]
    impl OwnerAccessPort for EagerOnlyAccess {
        async fn resolve_roles_for_subject(
            &self,
            _subject: UserId,
        ) -> Result<OwnerRoles, AccessError> {
            Ok(self.roles.clone())
        }
    }
}
