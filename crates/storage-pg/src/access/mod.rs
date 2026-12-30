mod authority;
pub(crate) mod cited_blobs;
pub mod fences;
pub mod owner_columns;
pub mod owner_registry;
pub(crate) mod role_columns;
pub mod scope_surfaces;
pub(crate) mod transfer;
pub mod upload_completion;
pub mod upload_keys;

pub use authority::{
    AuthorityTargets, DirectGroupMembership, DirectUserMembership, GroupContainment,
    PgAuthorityGroup, PgAuthorityPerson, PgAuthoritySession,
};
pub(crate) use authority::{registered_owner_held, stored_roles};
pub use proxiima_core::RegisteredOwner;
pub use transfer::PgGroupMoveTransaction;

use async_trait::async_trait;
use proxiima_core::{
    AccessError, GroupId, OwnerAccessPort, OwnerId, OwnerRoles, Role, StorageError, StorageRule,
    UserId,
};
use sqlx::{PgConnection, PgPool};

/// Stable Postgres-backed [`OwnerAccessPort`] adapter for embedding hosts.
///
/// Wraps the resolved membership projection so hosts resolve `(iss, sub) ->
/// OwnerRoles` through this exported adapter instead of hand-rolling the
/// raw membership SQL.
#[derive(Clone)]
pub struct PgOwnerAccessResolver {
    pool: PgPool,
    platform: crate::PgPlatformScope,
}

impl std::fmt::Debug for PgOwnerAccessResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgOwnerAccessResolver")
            .finish_non_exhaustive()
    }
}

impl PgOwnerAccessResolver {
    #[must_use]
    pub fn new(pool: PgPool, platform: crate::PgPlatformScope) -> Self {
        Self { pool, platform }
    }

    #[must_use]
    pub fn pool(&self) -> PgPool {
        self.pool.clone()
    }

    /// The person or group registered as `owner`.
    ///
    /// The probe uses this resolver's validated platform authority, so owner
    /// RLS cannot hide a registered owner from a forwarding policy.
    ///
    /// # Errors
    ///
    /// [`AccessError::Unavailable`] when the probe fails.
    pub async fn registered_owner(
        &self,
        owner: OwnerId,
    ) -> Result<Option<RegisteredOwner>, AccessError> {
        let mut tx = self
            .platform
            .begin()
            .await
            .map_err(|error| AccessError::Unavailable(error.to_string()))?;
        let result = authority::owner_kind(&mut tx, owner)
            .await
            .map_err(|err| AccessError::Unavailable(err.to_string()));
        tx.rollback().await.ok();
        result
    }
}

impl PgOwnerAccessResolver {
    /// Register `owner` as what they are, in a transaction of its own. An id
    /// the store already holds stays what it is, a person the owner erase
    /// removed stays removed, and a member of a group becomes no group: read
    /// [`Self::registered_owner`] for the outcome.
    ///
    /// # Errors
    ///
    /// [`AccessError::Unavailable`] when the write fails.
    pub async fn register_owner(&self, owner: RegisteredOwner) -> Result<(), AccessError> {
        match self.try_register(owner).await {
            // `Proxiima.OwnerAuthority.registerOwner`,
            // `Proxiima.ErasureExport.removedOwnerOrder`.
            Ok(())
            | Err(
                StorageError::Conflict(_)
                | StorageError::Refused {
                    rule: StorageRule::OwnerRemoved | StorageRule::OwnerHasPersonMemberships,
                    ..
                },
            ) => Ok(()),
            Err(error) => Err(AccessError::Unavailable(error.to_string())),
        }
    }

    async fn try_register(&self, owner: RegisteredOwner) -> Result<(), StorageError> {
        let mut tx = self.platform.begin().await?;
        // The fence comes before the kind lock both registrations take
        // (`Proxiima.SchemaEvolution.eraseFenceOrder`).
        fences::lock_owner_fence_shared_tx(&mut tx, &owner.into()).await?;
        match owner {
            RegisteredOwner::Personal(user) => {
                owner_registry::ensure_owner_row(&mut tx, &user.into()).await?;
            }
            RegisteredOwner::Group(group) => {
                owner_registry::register_group(&mut tx, group).await?;
            }
        }
        tx.commit().await.map_err(crate::map_err)
    }
}

#[async_trait]
impl OwnerAccessPort for PgOwnerAccessResolver {
    async fn resolve_roles_for_subject(&self, subject: UserId) -> Result<OwnerRoles, AccessError> {
        let mut tx = self
            .platform
            .begin()
            .await
            .map_err(|error| AccessError::Unavailable(error.to_string()))?;
        let result = roles_for_subject(&mut tx, subject).await;
        tx.rollback().await.ok();
        result
    }

    /// One probe on the membership primary key instead of the member's whole
    /// enumeration, folded through the same [`OwnerRoles::for_subject`] path
    /// the eager map uses — so the answer is byte-identical to the default
    /// method's and bounded by one group however many the subject belongs
    /// to.
    async fn resolve_group_role(
        &self,
        subject: UserId,
        group: GroupId,
    ) -> Result<Option<Role>, AccessError> {
        let mut tx = self
            .platform
            .begin()
            .await
            .map_err(|error| AccessError::Unavailable(error.to_string()))?;
        let result = group_role(&mut tx, subject, group).await;
        tx.rollback().await.ok();
        result
    }
}

/// Every role `subject` holds, resolved on the caller's connection.
///
/// The connection-taking form of [`OwnerAccessPort::resolve_roles_for_subject`]
/// for a host that already holds a transaction (a platform-scoped one from
/// [`crate::PgPlatformScope::begin`], or an owner-scoped one): it runs the
/// query [`PgOwnerAccessResolver`] runs and folds it through
/// [`OwnerRoles::for_subject`], so several relations in one group give their
/// join and a Personal owner is only ever the subject's own, derived by the
/// kernel rules. Pass a `Transaction` as `&mut *tx`.
///
/// It does not begin, commit or roll back, and sets no scope: it reads what the
/// connection's scope lets it read, which is every group on a platform-scoped
/// transaction. The owner registry is read the same way: an owner scope that
/// does not admit the subject's own id hides the row that refuses a
/// group-registered subject, so resolve on a platform-scoped transaction. A
/// row inserted earlier in the same open transaction is visible. There is no
/// bool probe: ask for the role and use [`Role::manages`] or its ceilings,
/// because a membership bit does not authorize a write
/// (`Causa.Authorization` `may_write`).
///
/// # Errors
///
/// Returns [`AccessError::Unavailable`] when the read cannot complete,
/// [`AccessError::InvalidRow`] when a fetched row cannot be decoded, or
/// [`AccessError::SubjectIsGroup`] when `subject` is registered as a group.
pub async fn roles_for_subject(
    conn: &mut PgConnection,
    subject: UserId,
) -> Result<OwnerRoles, AccessError> {
    resolve_subject_roles(conn, subject, None).await
}

async fn resolve_subject_roles(
    conn: &mut PgConnection,
    subject: UserId,
    group: Option<GroupId>,
) -> Result<OwnerRoles, AccessError> {
    match owner_columns::resolve_subject_membership(&mut *conn, subject, group)
        .await
        .map_err(|error| match error {
            owner_columns::SubjectMembershipError::Read(error) => {
                AccessError::Unavailable(error.to_string())
            }
            owner_columns::SubjectMembershipError::InvalidRow(error) => {
                AccessError::InvalidRow(error.to_string())
            }
        })? {
        owner_columns::SubjectMemberships::Group => Err(AccessError::SubjectIsGroup(subject)),
        owner_columns::SubjectMemberships::Person(memberships) => OwnerRoles::for_subject(
            subject,
            memberships
                .into_iter()
                .map(|(group, role)| (OwnerId::from(group), role)),
        ),
    }
}

/// The role `subject` holds in `group`, resolved on the caller's connection;
/// `None` when the subject holds no relation there.
///
/// The connection-taking form of [`OwnerAccessPort::resolve_group_role`], with
/// the same contract as [`roles_for_subject`]: one probe on the membership
/// primary key, the relations folded through [`OwnerRoles::for_subject`] (their
/// join), no transaction control, and only the rows the connection's scope can
/// see.
///
/// The probe is typed on [`GroupId`]: a Personal owner is derived by the
/// kernel rules, never resolved, so it cannot be asked.
///
/// ```no_run
/// # async fn probe(
/// #     conn: &mut sqlx::PgConnection,
/// #     user: proxiima_core::UserId,
/// #     group: proxiima_core::GroupId,
/// # ) {
/// let _ = proxiima_storage_pg::group_role(conn, user, group).await;
/// # }
/// ```
///
/// ```compile_fail
/// # async fn probe(
/// #     conn: &mut sqlx::PgConnection,
/// #     user: proxiima_core::UserId,
/// # ) {
/// let personal = OwnerId::from(user);
/// let _ = proxiima_storage_pg::group_role(conn, user, personal).await;
/// # }
/// ```
///
/// # Errors
///
/// Returns [`AccessError::Unavailable`] when the read cannot complete,
/// [`AccessError::InvalidRow`] when a fetched row cannot be decoded, or
/// [`AccessError::SubjectIsGroup`] when `subject` is registered as a group.
pub async fn group_role(
    conn: &mut PgConnection,
    subject: UserId,
    group: GroupId,
) -> Result<Option<Role>, AccessError> {
    let owner = OwnerId::from(group);
    let roles = resolve_subject_roles(conn, subject, Some(group)).await?;
    Ok(roles.role_for(&owner))
}

/// The relations `subject` holds directly, resolved on the caller's connection:
/// one [`DirectGroupMembership`] per membership row, in group and relation
/// order.
///
/// Unlike [`group_role`], nothing is inherited from a parent group and the
/// relations of one group are not folded into their join. Unlike
/// [`PgAuthorityPerson::direct_groups`](crate::PgAuthorityPerson::direct_groups),
/// no authority session is opened, so no fence is taken and nothing waits for
/// another connection's membership edit. It does not begin, commit or roll
/// back, and sets no scope: it reads what the connection's scope lets it read,
/// and a row written earlier in the same open transaction is visible. Pass a
/// `Transaction` as `&mut *tx`. The answer is a fact, not an authorization
/// witness; a write is authorized by the role ([`group_role`]).
///
/// # Errors
///
/// Returns [`AccessError::Resolution`] when the query fails.
pub async fn direct_group_relations(
    conn: &mut PgConnection,
    subject: UserId,
) -> Result<Vec<DirectGroupMembership>, AccessError> {
    authority::direct_groups_of(conn, subject)
        .await
        .map_err(|err| resolution_error(&err))
}

/// The direct parent of `group` and its edge relation, on the caller's connection.
///
/// Returns `None` when no parent edge is visible, including an unattached or
/// absent group. Like [`direct_group_relations`], it takes no membership fence,
/// controls no transaction and sets no scope. It reads only rows admitted by
/// the connection's scope and snapshot, including the caller's uncommitted
/// changes. Pass a `Transaction` as `&mut *tx`.
///
/// The result is a display fact, not an authorization witness. Committing
/// operations use [`PgAuthorityGroup::parent`] under their authority session's
/// fences instead.
///
/// # Errors
///
/// Returns [`AccessError::Resolution`] when the query fails.
pub async fn group_parent(
    conn: &mut PgConnection,
    group: GroupId,
) -> Result<Option<DirectGroupMembership>, AccessError> {
    authority::parent_of(conn, group)
        .await
        .map_err(|err| resolution_error(&err))
}

/// [`direct_group_relations`] of many subjects in one statement: an entry per subject, empty when
/// it holds no row, each in group and relation order.
///
/// Like its single-subject sibling, it takes no membership fence, controls no transaction and sets
/// no scope: it reads what the connection's scope and snapshot admit, including the caller's
/// uncommitted rows. Pass a `Transaction` as `&mut *tx`. The answer is a display fact, not an
/// authorization witness.
///
/// # Errors
///
/// Returns [`AccessError::Resolution`] when the query fails.
pub async fn direct_group_relations_of(
    conn: &mut PgConnection,
    subjects: &[UserId],
) -> Result<std::collections::BTreeMap<UserId, Vec<DirectGroupMembership>>, AccessError> {
    authority::direct_groups_of_many(conn, subjects)
        .await
        .map_err(|err| resolution_error(&err))
}

/// [`group_parent`] of many groups in one statement: the direct parent edge of each group that has
/// one. An unattached or absent group has no entry.
///
/// Like its single-group sibling, it takes no membership fence, controls no transaction and sets
/// no scope, and its answer is a display fact, not an authorization witness. Pass a `Transaction`
/// as `&mut *tx`.
///
/// # Errors
///
/// Returns [`AccessError::Resolution`] when the query fails.
pub async fn group_parents(
    conn: &mut PgConnection,
    groups: &[GroupId],
) -> Result<std::collections::BTreeMap<GroupId, DirectGroupMembership>, AccessError> {
    authority::parents_of_many(conn, groups)
        .await
        .map_err(|err| resolution_error(&err))
}

fn resolution_error(err: &StorageError) -> AccessError {
    AccessError::Resolution(err.to_string())
}
