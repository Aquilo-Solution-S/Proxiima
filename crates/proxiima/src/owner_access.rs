//! The one owner-access port a served runtime resolves roles through.
//!
//! The MCP edge's membership and verified-owner resolution, the
//! delegation service, and an environment-built OIDC authenticator all ask
//! the same [`OwnerAccessPort`]: the host's own
//! ([`crate::RuntimeBuilder::owner_access`]) or the runtime's Postgres
//! resolver, optionally under a [`ForwarderPolicy`].

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use proxiima_core::{
    AccessError, ForwardedOwner, ForwarderRole, GroupId, OwnerAccessPort, OwnerId, OwnerRoles,
    Role, Setting, UserId,
};
use proxiima_storage_pg::RegisteredOwner;

use crate::ProxiimaError;
use crate::settings::{
    PROXIIMA_FORWARDER_ROLE as FORWARDER_ROLE, PROXIIMA_FORWARDER_SUBJECTS as FORWARDER_SUBJECTS,
    PROXIIMA_OIDC_ISSUER as ISSUER,
};

/// Trusted forwarder subjects and their fixed role for a verified owner claim.
///
/// The edge verifies the credential's owner claim and request selection
/// before asking for one registered owner's role. Personal and Group owners
/// are both supported. The answer is the policy ceiling alone: memberships
/// do not raise it. Ordinary role resolution still delegates to the wrapped
/// port, so delegation never sees policy authority as a membership.
///
/// The role may not manage Groups: a forwarder that could administer any
/// Group it names could make itself, or anyone, a member of every one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwarderPolicy {
    subjects: BTreeSet<UserId>,
    role: ForwarderRole,
}

impl ForwarderPolicy {
    /// # Errors
    ///
    /// [`ProxiimaError::Config`] when `subjects` is empty.
    pub fn new(
        subjects: impl IntoIterator<Item = UserId>,
        role: ForwarderRole,
    ) -> Result<Self, ProxiimaError> {
        let subjects: BTreeSet<UserId> = subjects.into_iter().collect();
        if subjects.is_empty() {
            return Err(ProxiimaError::Config(
                "a forwarder policy needs at least one subject".into(),
            ));
        }
        Ok(Self { subjects, role })
    }

    #[must_use]
    pub fn is_forwarder(&self, subject: UserId) -> bool {
        self.subjects.contains(&subject)
    }

    #[must_use]
    pub const fn role(&self) -> Role {
        self.role.role()
    }

    /// `inner` with this policy answering verified-owner probes for its
    /// subjects, limited to owners `owners` holds as registered, or takes when
    /// a call for a new one comes in.
    #[must_use]
    pub fn wrap(
        self,
        inner: Arc<dyn OwnerAccessPort>,
        owners: Arc<dyn OwnerRegistry>,
    ) -> Arc<dyn OwnerAccessPort> {
        Arc::new(ForwarderOwnerAccess {
            policy: self,
            inner,
            owners,
        })
    }
}

/// The authoritative owner registry's one answer the forwarder policy needs.
#[async_trait]
pub trait OwnerRegistry: Send + Sync {
    /// The person or group registered under this id.
    ///
    /// # Errors
    ///
    /// [`AccessError::Unavailable`] when the registry cannot be read.
    async fn registered_owner(
        &self,
        owner: OwnerId,
    ) -> Result<Option<RegisteredOwner>, AccessError>;

    /// Register an owner the registry does not hold, as what a forwarder's
    /// credential says they are ([`OwnerAccessPort::register_forwarded_owner`]).
    /// The default registers nobody.
    ///
    /// # Errors
    ///
    /// [`AccessError::Unavailable`] when the registry cannot be written.
    async fn register_owner(&self, _owner: RegisteredOwner) -> Result<(), AccessError> {
        Ok(())
    }
}

#[async_trait]
impl OwnerRegistry for proxiima_storage_pg::PgOwnerAccessResolver {
    async fn registered_owner(
        &self,
        owner: OwnerId,
    ) -> Result<Option<RegisteredOwner>, AccessError> {
        Self::registered_owner(self, owner).await
    }

    async fn register_owner(&self, owner: RegisteredOwner) -> Result<(), AccessError> {
        Self::register_owner(self, owner).await
    }
}

/// What stands for every login in a list of them.
pub(crate) const EVERYONE: &str = "*";

/// The comma-separated logins `setting` names, each one exact `sub`.
pub(crate) fn logins<C: FromIterator<String>>(
    setting: &Setting,
    raw: &str,
) -> Result<C, ProxiimaError> {
    let mut logins = raw
        .split(',')
        .map(str::trim)
        .filter(|login| !login.is_empty())
        .peekable();
    // An empty list would refuse every token without a word.
    if logins.peek().is_none() {
        return Err(ProxiimaError::Config(format!("{setting} names no login")));
    }
    logins
        .map(|login| match login {
            EVERYONE => Err(ProxiimaError::Config(format!(
                "{setting} lists {EVERYONE} beside or in place of single logins"
            ))),
            login => Ok(login.to_owned()),
        })
        .collect()
}

/// `PROXIIMA_FORWARDER_SUBJECTS` (comma-separated logins of
/// `PROXIIMA_OIDC_ISSUER`) and `PROXIIMA_FORWARDER_ROLE`
/// (`viewer` | `ingest` | `editor`). Both or neither.
pub(crate) fn forwarder_from_lookup(
    lookup: &(impl proxiima_core::EnvLookup + ?Sized),
) -> Result<Option<ForwarderPolicy>, ProxiimaError> {
    match (
        FORWARDER_SUBJECTS.read_source(lookup),
        FORWARDER_ROLE.read_source(lookup),
    ) {
        (None, None) => Ok(None),
        (Some(_), None) => Err(ProxiimaError::Config(format!(
            "{FORWARDER_SUBJECTS} set without {FORWARDER_ROLE}"
        ))),
        (None, Some(_)) => Err(ProxiimaError::Config(format!(
            "{FORWARDER_ROLE} set without {FORWARDER_SUBJECTS}"
        ))),
        (Some(subjects), Some(role)) => {
            let issuer = ISSUER.read_source(lookup).ok_or_else(|| {
                ProxiimaError::Config(format!("{FORWARDER_SUBJECTS} set without {ISSUER}"))
            })?;
            let subjects = logins::<Vec<_>>(&FORWARDER_SUBJECTS, &subjects)?
                .into_iter()
                .map(|login| UserId::of_login(&issuer, &login));
            let role = match role.to_ascii_lowercase().as_str() {
                "viewer" => ForwarderRole::Viewer,
                "ingest" => ForwarderRole::Ingest,
                "editor" => ForwarderRole::Editor,
                other => {
                    // `Proxiima.Authentication.ForwardingRole`.
                    return Err(ProxiimaError::Config(format!(
                        "{FORWARDER_ROLE} must be viewer, ingest, or editor, got {other:?}"
                    )));
                }
            };
            ForwarderPolicy::new(subjects, role).map(Some)
        }
    }
}

struct ForwarderOwnerAccess {
    policy: ForwarderPolicy,
    inner: Arc<dyn OwnerAccessPort>,
    owners: Arc<dyn OwnerRegistry>,
}

#[async_trait]
impl OwnerAccessPort for ForwarderOwnerAccess {
    async fn resolve_roles_for_subject(&self, subject: UserId) -> Result<OwnerRoles, AccessError> {
        self.inner.resolve_roles_for_subject(subject).await
    }

    fn is_forwarder(&self, subject: UserId) -> Result<bool, AccessError> {
        Ok(self.policy.is_forwarder(subject))
    }

    async fn resolve_forwarded_owner_role(
        &self,
        subject: UserId,
        owner: OwnerId,
    ) -> Result<Option<ForwardedOwner>, AccessError> {
        if !self.policy.is_forwarder(subject) {
            return Ok(None);
        }
        // `Proxiima.Authentication.forwardingChecks` (`.registeredOwner`).
        Ok(Some(match self.owners.registered_owner(owner).await? {
            Some(RegisteredOwner::Personal(_)) => ForwardedOwner::Person(self.policy.role),
            Some(RegisteredOwner::Group(_)) => ForwardedOwner::Group(self.policy.role),
            None => ForwardedOwner::Unregistered,
        }))
    }

    async fn register_forwarded_owner(
        &self,
        subject: UserId,
        owner: RegisteredOwner,
    ) -> Result<(), AccessError> {
        if self.policy.is_forwarder(subject) {
            self.owners.register_owner(owner).await?;
        }
        Ok(())
    }

    async fn resolve_group_role(
        &self,
        subject: UserId,
        group: GroupId,
    ) -> Result<Option<Role>, AccessError> {
        self.inner.resolve_group_role(subject, group).await
    }
}

/// An owner-access port whose target exists only after storage boots.
///
/// The environment OIDC authenticator is built while configuration
/// resolves — before any pool — yet must resolve roles through the port the
/// edge uses. Nothing authenticates before the listener serves, and the
/// runtime binds the port before serving, so an unbound call is a wiring
/// fault and refuses.
#[derive(Clone, Default)]
pub(crate) struct LateOwnerAccess {
    target: Arc<OnceLock<Arc<dyn OwnerAccessPort>>>,
}

impl LateOwnerAccess {
    /// Bind the target. A second bind is ignored: the first boot's port is
    /// the one every holder already resolved through.
    pub(crate) fn bind(&self, target: Arc<dyn OwnerAccessPort>) {
        let _ = self.target.set(target);
    }

    fn target(&self) -> Result<&Arc<dyn OwnerAccessPort>, AccessError> {
        self.target.get().ok_or_else(|| {
            AccessError::Resolution("owner access is not bound before the runtime booted".into())
        })
    }
}

impl std::fmt::Debug for LateOwnerAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LateOwnerAccess")
            .field("bound", &self.target.get().is_some())
            .finish()
    }
}

#[async_trait]
impl OwnerAccessPort for LateOwnerAccess {
    async fn resolve_roles_for_subject(&self, subject: UserId) -> Result<OwnerRoles, AccessError> {
        self.target()?.resolve_roles_for_subject(subject).await
    }

    fn is_forwarder(&self, subject: UserId) -> Result<bool, AccessError> {
        self.target()?.is_forwarder(subject)
    }

    async fn resolve_forwarded_owner_role(
        &self,
        subject: UserId,
        owner: OwnerId,
    ) -> Result<Option<ForwardedOwner>, AccessError> {
        self.target()?
            .resolve_forwarded_owner_role(subject, owner)
            .await
    }

    async fn register_forwarded_owner(
        &self,
        subject: UserId,
        owner: RegisteredOwner,
    ) -> Result<(), AccessError> {
        self.target()?
            .register_forwarded_owner(subject, owner)
            .await
    }

    async fn resolve_group_role(
        &self,
        subject: UserId,
        group: GroupId,
    ) -> Result<Option<Role>, AccessError> {
        self.target()?.resolve_group_role(subject, group).await
    }
}

#[cfg(test)]
mod tests {
    use proxiima_core::env_from_pairs as lookup;
    use proxiima_core::{OwnerId, OwnerRoles};

    use super::*;

    const FORWARDER_SUBJECTS: &str = super::FORWARDER_SUBJECTS.name();
    const FORWARDER_ROLE: &str = super::FORWARDER_ROLE.name();

    #[derive(Debug)]
    struct Members(OwnerRoles);

    #[async_trait]
    impl OwnerAccessPort for Members {
        async fn resolve_roles_for_subject(
            &self,
            subject: UserId,
        ) -> Result<OwnerRoles, AccessError> {
            Ok(if self.0.subject() == subject {
                self.0.clone()
            } else {
                OwnerRoles::empty_for_subject(subject)
            })
        }
    }

    /// A registry holding the listed owners and every owner it was given.
    struct Registered(std::sync::Mutex<Vec<RegisteredOwner>>);

    impl Registered {
        fn new(owners: Vec<RegisteredOwner>) -> Self {
            Self(owners.into())
        }
    }

    #[async_trait]
    impl OwnerRegistry for Registered {
        async fn registered_owner(
            &self,
            owner: OwnerId,
        ) -> Result<Option<RegisteredOwner>, AccessError> {
            let held = self.0.lock().unwrap();
            Ok(held
                .iter()
                .copied()
                .find(|held| OwnerId::from(*held) == owner))
        }

        async fn register_owner(&self, owner: RegisteredOwner) -> Result<(), AccessError> {
            self.0.lock().unwrap().push(owner);
            Ok(())
        }
    }

    struct Unavailable;

    #[async_trait]
    impl OwnerRegistry for Unavailable {
        async fn registered_owner(
            &self,
            _owner: OwnerId,
        ) -> Result<Option<RegisteredOwner>, AccessError> {
            Err(AccessError::Resolution("owner registry unavailable".into()))
        }
    }

    #[tokio::test]
    async fn a_forwarded_owner_gets_only_the_policy_ceiling_even_with_admin_membership() {
        let forwarder = UserId::new(uuid::Uuid::now_v7());
        let member = UserId::new(uuid::Uuid::now_v7());
        let group = GroupId::new(uuid::Uuid::now_v7());
        let port = ForwarderPolicy::new([forwarder], ForwarderRole::Editor)
            .unwrap()
            .wrap(
                Arc::new(Members(
                    OwnerRoles::for_subject(forwarder, [(OwnerId::from(group), Role::admin())])
                        .unwrap(),
                )),
                Arc::new(Registered::new(vec![RegisteredOwner::Group(group)])),
            );

        assert!(port.is_forwarder(forwarder).unwrap());
        assert!(!port.is_forwarder(member).unwrap());
        let policy_role = port
            .resolve_forwarded_owner_role(forwarder, OwnerId::from(group))
            .await
            .unwrap()
            .expect("registered owner gets the configured policy role");
        let ForwardedOwner::Group(policy_role) = policy_role else {
            panic!("a registered group is forwarded as a group: {policy_role:?}")
        };
        assert_eq!(policy_role, ForwarderRole::Editor);
        assert!(!policy_role.role().manages());
        assert_eq!(
            port.resolve_group_role(forwarder, group).await.unwrap(),
            Some(Role::admin()),
            "ordinary membership resolution delegates unchanged"
        );
        assert_eq!(
            port.resolve_group_role(member, group).await.unwrap(),
            None,
            "a non-forwarder still resolves only its own ordinary memberships"
        );
        assert_eq!(
            port.resolve_forwarded_owner_role(member, OwnerId::from(group))
                .await
                .unwrap(),
            None,
            "an unconfigured subject receives no forwarding authority"
        );
        assert_eq!(
            port.resolve_roles_for_subject(forwarder)
                .await
                .unwrap()
                .role_for(&OwnerId::from(group)),
            Some(Role::admin()),
            "the eager membership map does not join the policy role"
        );
    }

    #[tokio::test]
    async fn verified_personal_and_group_owners_are_supported_without_creating_memberships() {
        let forwarder = UserId::new(uuid::Uuid::now_v7());
        let user = UserId::new(uuid::Uuid::now_v7());
        let group = GroupId::new(uuid::Uuid::now_v7());
        let port = ForwarderPolicy::new([forwarder], ForwarderRole::Editor)
            .unwrap()
            .wrap(
                Arc::new(Members(OwnerRoles::for_subject(forwarder, []).unwrap())),
                Arc::new(Registered::new(vec![
                    RegisteredOwner::Personal(user),
                    RegisteredOwner::Group(group),
                ])),
            );

        for (owner, registered) in [
            (
                OwnerId::from(user),
                ForwardedOwner::Person(ForwarderRole::Editor),
            ),
            (
                OwnerId::from(group),
                ForwardedOwner::Group(ForwarderRole::Editor),
            ),
        ] {
            assert_eq!(
                port.resolve_forwarded_owner_role(forwarder, owner)
                    .await
                    .unwrap(),
                Some(registered)
            );
            assert!(
                port.resolve_roles_for_subject(forwarder)
                    .await
                    .unwrap()
                    .role_for(&owner)
                    .is_none(),
                "the eager map supplies no policy role to delegation"
            );
        }
        assert_eq!(
            port.resolve_group_role(forwarder, OwnerId::from(user).as_group())
                .await
                .unwrap(),
            None,
            "the ordinary group probe does not create personal-owner authority"
        );
        assert_eq!(
            port.resolve_forwarded_owner_role(forwarder, OwnerId::new(uuid::Uuid::now_v7()))
                .await
                .unwrap(),
            Some(ForwardedOwner::Unregistered),
            "an owner the authoritative registry never saw is unregistered, at no role"
        );
        assert_eq!(
            port.resolve_group_role(forwarder, group).await.unwrap(),
            None,
            "a registered group does not become a policy membership"
        );
    }

    #[tokio::test]
    async fn only_a_forwarder_registers_an_owner_through_every_wrapper() {
        let forwarder = UserId::new(uuid::Uuid::now_v7());
        let person = UserId::new(uuid::Uuid::now_v7());
        let policy = ForwarderPolicy::new([forwarder], ForwarderRole::Editor).unwrap();
        let late = LateOwnerAccess::default();
        late.bind(policy.wrap(
            Arc::new(Members(OwnerRoles::for_subject(forwarder, []).unwrap())),
            Arc::new(Registered::new(Vec::new())),
        ));
        for (subject, held) in [
            (person, ForwardedOwner::Unregistered),
            (forwarder, ForwardedOwner::Person(ForwarderRole::Editor)),
        ] {
            late.register_forwarded_owner(subject, RegisteredOwner::Personal(person))
                .await
                .unwrap();
            assert_eq!(
                late.resolve_forwarded_owner_role(forwarder, person.into())
                    .await
                    .unwrap(),
                Some(held),
                "registered by {subject:?}"
            );
        }
    }

    #[tokio::test]
    async fn registry_failure_refuses_forwarding_without_affecting_policy_or_memberships() {
        let forwarder = UserId::new(uuid::Uuid::now_v7());
        let other = UserId::new(uuid::Uuid::now_v7());
        let group = GroupId::new(uuid::Uuid::now_v7());
        let port = ForwarderPolicy::new([forwarder], ForwarderRole::Viewer)
            .unwrap()
            .wrap(
                Arc::new(Members(OwnerRoles::for_subject(forwarder, []).unwrap())),
                Arc::new(Unavailable),
            );
        assert!(port.is_forwarder(forwarder).unwrap());
        assert!(!port.is_forwarder(other).unwrap());
        assert!(matches!(
            port.resolve_forwarded_owner_role(forwarder, OwnerId::from(group))
                .await,
            Err(AccessError::Resolution(_))
        ));
        assert_eq!(
            port.resolve_forwarded_owner_role(other, OwnerId::from(group))
                .await
                .unwrap(),
            None,
            "an unconfigured subject never triggers a target-owner lookup"
        );
        assert_eq!(
            port.resolve_group_role(forwarder, group).await.unwrap(),
            None
        );
    }

    #[test]
    fn policy_configuration_accepts_closed_roles_and_refuses_empty_subjects() {
        let forwarder = UserId::new(uuid::Uuid::now_v7());
        for role in [
            ForwarderRole::Viewer,
            ForwarderRole::Ingest,
            ForwarderRole::Editor,
        ] {
            let policy = ForwarderPolicy::new([forwarder], role).unwrap();
            assert_eq!(policy.role(), role.role());
            assert!(!policy.role().manages());
        }
        assert!(ForwarderPolicy::new([], ForwarderRole::Viewer).is_err());
    }

    #[test]
    fn the_env_policy_is_both_or_neither_and_never_admin() {
        const ISSUER: &str = "https://issuer.example";
        let issuer = (super::ISSUER.name(), ISSUER);
        let named = |logins| (FORWARDER_SUBJECTS, logins);
        let role = |role| (FORWARDER_ROLE, role);
        assert!(forwarder_from_lookup(&lookup(&[issuer])).unwrap().is_none());
        let policy = forwarder_from_lookup(&lookup(&[
            issuer,
            named("home, second-home"),
            role("Editor"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(policy.role(), ForwarderRole::Editor.role());
        for (at, login, forwards) in [
            (ISSUER, "home", true),
            (ISSUER, "second-home", true),
            (ISSUER, "a-person", false),
            ("https://another.example", "home", false),
        ] {
            assert_eq!(
                policy.is_forwarder(UserId::of_login(at, login)),
                forwards,
                "{login} at {at}"
            );
        }
        for pairs in [
            vec![issuer, named("home")],
            vec![issuer, role("viewer")],
            vec![issuer, named("home"), role("admin")],
            vec![issuer, named(" , "), role("viewer")],
            vec![issuer, named("*"), role("viewer")],
            vec![named("home"), role("viewer")],
        ] {
            assert!(
                forwarder_from_lookup(&lookup(&pairs)).is_err(),
                "{pairs:?} must be refused"
            );
        }
    }

    #[tokio::test]
    async fn an_unbound_late_port_refuses() {
        let late = LateOwnerAccess::default();
        let subject = UserId::new(uuid::Uuid::now_v7());
        let group = GroupId::new(uuid::Uuid::now_v7());
        let owner = OwnerId::from(group);
        assert!(late.resolve_roles_for_subject(subject).await.is_err());
        assert!(late.resolve_group_role(subject, group).await.is_err());
        assert!(late.is_forwarder(subject).is_err());
        assert!(
            late.resolve_forwarded_owner_role(subject, owner)
                .await
                .is_err()
        );
        late.bind(
            ForwarderPolicy::new([subject], ForwarderRole::Ingest)
                .unwrap()
                .wrap(
                    Arc::new(Members(OwnerRoles::for_subject(subject, []).unwrap())),
                    Arc::new(Registered::new(vec![RegisteredOwner::Group(group)])),
                ),
        );
        assert!(late.resolve_roles_for_subject(subject).await.is_ok());
        assert!(late.is_forwarder(subject).unwrap());
        assert_eq!(
            late.resolve_forwarded_owner_role(subject, owner)
                .await
                .unwrap(),
            Some(ForwardedOwner::Group(ForwarderRole::Ingest))
        );
        assert_eq!(late.resolve_group_role(subject, group).await.unwrap(), None);
    }
}
