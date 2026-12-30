use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use proxiima_core::{
    AccessError, AuthError, AuthPath, Engine, ErrorCode, ForwarderRole, GetGraphReadRequest,
    GroupId, MemoryKind, OwnerId, OwnerRoles, RegisteredOwner, Relation, Role, ScopeKey,
    SpiiceRegistry, ToolScope, UserId,
};

fn fake_owner() -> OwnerId {
    OwnerId::from(fake_user())
}

fn fake_user() -> UserId {
    UserId::new(uuid::Uuid::now_v7())
}

fn fake_group_owner() -> OwnerId {
    OwnerId::from(GroupId::new(uuid::Uuid::now_v7()))
}

type TestAuthz = AuthzContext;

fn host_owner_context(owner: OwnerId) -> TestAuthz {
    AuthzContext::single_owner(&owner, AuthPath::HostBearer)
}

fn host_group_context(subject: UserId, group_owner: OwnerId, role: Role) -> TestAuthz {
    AuthzContext::for_subject_with_role(subject, [(group_owner, role)], AuthPath::HostBearer)
}

struct StubHostAuth {
    result: Result<AuthzContext, AuthError>,
}

#[async_trait]
impl Authenticator for StubHostAuth {
    async fn authenticate(&self, _creds: &Credentials) -> Result<AuthzContext, AuthError> {
        self.result.clone()
    }
}

struct ReexpansionProbe {
    subject: UserId,
    other: OwnerId,
}

#[async_trait]
impl OwnerAccessPort for ReexpansionProbe {
    async fn resolve_roles_for_subject(&self, subject: UserId) -> Result<OwnerRoles, AccessError> {
        OwnerRoles::for_subject(subject, [])
    }

    async fn resolve_group_role(
        &self,
        subject: UserId,
        group: GroupId,
    ) -> Result<Option<Role>, AccessError> {
        Ok(
            (subject == self.subject && OwnerId::from(group) == self.other)
                .then_some(Role::admin()),
        )
    }
}

struct ForwardedOwnerAccess {
    subject: UserId,
    owner: OwnerId,
    role: ForwarderRole,
    target_probes: AtomicU64,
    membership_probes: AtomicU64,
}

impl ForwardedOwnerAccess {
    fn new(subject: UserId, owner: OwnerId) -> Self {
        Self {
            subject,
            owner,
            role: ForwarderRole::Viewer,
            target_probes: AtomicU64::new(0),
            membership_probes: AtomicU64::new(0),
        }
    }
}

#[async_trait]
impl OwnerAccessPort for ForwardedOwnerAccess {
    async fn resolve_roles_for_subject(&self, subject: UserId) -> Result<OwnerRoles, AccessError> {
        OwnerRoles::for_subject(subject, [])
    }

    fn is_forwarder(&self, subject: UserId) -> Result<bool, AccessError> {
        Ok(subject == self.subject)
    }

    async fn resolve_forwarded_owner_role(
        &self,
        subject: UserId,
        owner: OwnerId,
    ) -> Result<Option<proxiima_core::ForwardedOwner>, AccessError> {
        self.target_probes.fetch_add(1, Ordering::SeqCst);
        Ok((subject == self.subject && owner == self.owner)
            .then_some(proxiima_core::ForwardedOwner::Person(self.role)))
    }

    async fn resolve_group_role(
        &self,
        _subject: UserId,
        _group: GroupId,
    ) -> Result<Option<Role>, AccessError> {
        self.membership_probes.fetch_add(1, Ordering::SeqCst);
        Ok(Some(Role::admin()))
    }
}

#[tokio::test]
async fn forwarded_owner_missing_claim_refuses_own_eager_and_membership_authority() {
    let subject = fake_user();
    let eager = fake_group_owner();
    let membership = fake_group_owner();
    let access = Arc::new(ForwardedOwnerAccess::new(subject, eager));
    let contexts = [
        (
            AuthzContext::for_subject(subject, AuthPath::HostBearer),
            OwnerId::from(subject),
        ),
        (host_group_context(subject, eager, Role::admin()), eager),
        (
            AuthzContext::for_subject(subject, AuthPath::HostBearer),
            membership,
        ),
    ];

    for (context, selected) in contexts {
        let auth = EdgeAuth::headless()
            .with_host(Arc::new(StubHostAuth {
                result: Ok(context),
            }))
            .with_owner_access(access.clone());
        assert!(auth.resolve("host-token", selected).await.is_err());
    }
    assert_eq!(access.target_probes.load(Ordering::SeqCst), 0);
    assert_eq!(access.membership_probes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn forwarded_owner_resolves_exact_policy_role_and_preserves_authenticated_identity() {
    let subject = fake_user();
    let expires_at = SystemTime::now() + Duration::from_hours(1);
    let scope = ToolScope::Palette(vec![]);
    for owner in [fake_owner(), fake_group_owner()] {
        let access = Arc::new(ForwardedOwnerAccess::new(subject, owner));
        let authz = AuthzContext::from_verified_forwarded_owner(
            subject,
            owner,
            proxiima_core::ForwardedReach::WHOLE,
            proxiima_core::WriterAttribution {
                by: uuid::Uuid::now_v7(),
                via: None,
            },
        )
        .with_expires_at(Some(expires_at))
        .with_tool_scope(scope.clone())
        .with_trusted_model_id("acme/runner-v3")
        .unwrap();
        let auth = EdgeAuth::headless()
            .with_host(Arc::new(StubHostAuth { result: Ok(authz) }))
            .with_owner_access(access.clone());

        let ctx = auth.resolve("host-token", owner).await.unwrap();
        assert_eq!(ctx.owner, owner);
        assert_eq!(ctx.authz.subject(), subject);
        assert_eq!(ctx.authz.principal(), OwnerId::from(subject));
        assert_eq!(ctx.authz.verified_forwarded_owner(), Some(owner));
        assert_eq!(
            ctx.authz.role_for_owner(&owner),
            Some(ForwarderRole::Viewer.role())
        );
        assert_eq!(
            ctx.authz.readable_owners(MemoryKind::Perspective),
            vec![owner]
        );
        assert!(!ctx.authz.can_access_owner(&OwnerId::from(subject)));
        assert_eq!(ctx.authz.expires_at(), Some(expires_at));
        assert_eq!(ctx.authz.tool_scope(), &scope);
        assert_eq!(ctx.authz.trusted_model_id(), Some("acme/runner-v3"));
        assert_eq!(access.target_probes.load(Ordering::SeqCst), 1);
        assert_eq!(access.membership_probes.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn forwarded_owner_selection_mismatch_refuses_before_target_probe() {
    let subject = fake_user();
    let claimed = fake_owner();
    let access = Arc::new(ForwardedOwnerAccess::new(subject, claimed));
    let auth = EdgeAuth::headless()
        .with_host(Arc::new(StubHostAuth {
            result: Ok(AuthzContext::from_verified_forwarded_owner(
                subject,
                claimed,
                proxiima_core::ForwardedReach::WHOLE,
                proxiima_core::WriterAttribution {
                    by: uuid::Uuid::now_v7(),
                    via: None,
                },
            )),
        }))
        .with_owner_access(access.clone());

    for selected in [OwnerId::from(subject), fake_group_owner(), fake_owner()] {
        assert!(auth.resolve("host-token", selected).await.is_err());
    }
    assert_eq!(access.target_probes.load(Ordering::SeqCst), 0);
    assert_eq!(access.membership_probes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn forwarded_owner_requires_registered_owner_and_configured_port_subject() {
    let subject = fake_user();
    let owner = fake_owner();
    let authz = AuthzContext::from_verified_forwarded_owner(
        subject,
        owner,
        proxiima_core::ForwardedReach::WHOLE,
        proxiima_core::WriterAttribution {
            by: uuid::Uuid::now_v7(),
            via: None,
        },
    );
    let without_port = EdgeAuth::headless().with_host(Arc::new(StubHostAuth {
        result: Ok(authz.clone()),
    }));
    assert!(without_port.resolve("host-token", owner).await.is_err());

    for access in [
        ForwardedOwnerAccess::new(subject, fake_owner()),
        ForwardedOwnerAccess::new(fake_user(), owner),
    ] {
        let auth = EdgeAuth::headless()
            .with_host(Arc::new(StubHostAuth {
                result: Ok(authz.clone()),
            }))
            .with_owner_access(Arc::new(access));
        assert!(auth.resolve("host-token", owner).await.is_err());
    }
}

/// A registry that starts empty and takes every owner a call registers.
#[derive(Default)]
struct EmptyRegistry(std::sync::Mutex<Vec<RegisteredOwner>>);

#[async_trait]
impl OwnerAccessPort for EmptyRegistry {
    async fn resolve_roles_for_subject(&self, subject: UserId) -> Result<OwnerRoles, AccessError> {
        OwnerRoles::for_subject(subject, [])
    }

    fn is_forwarder(&self, _subject: UserId) -> Result<bool, AccessError> {
        Ok(true)
    }

    async fn resolve_forwarded_owner_role(
        &self,
        _subject: UserId,
        owner: OwnerId,
    ) -> Result<Option<proxiima_core::ForwardedOwner>, AccessError> {
        let held = self.0.lock().unwrap();
        let held = held.iter().find(|held| OwnerId::from(**held) == owner);
        Ok(Some(match held {
            None => proxiima_core::ForwardedOwner::Unregistered,
            Some(RegisteredOwner::Personal(_)) => {
                proxiima_core::ForwardedOwner::Person(ForwarderRole::Editor)
            }
            Some(RegisteredOwner::Group(_)) => {
                proxiima_core::ForwardedOwner::Group(ForwarderRole::Editor)
            }
        }))
    }

    async fn register_forwarded_owner(
        &self,
        _subject: UserId,
        owner: RegisteredOwner,
    ) -> Result<(), AccessError> {
        self.0.lock().unwrap().push(owner);
        Ok(())
    }
}

/// `Proxiima.OwnerAuthority.forwardedRegistration`: the owner is registered
/// before the call's work, once, and the owner erase registers nobody.
#[tokio::test]
async fn a_forwarded_call_registers_a_new_owner_and_the_owner_erase_does_not() {
    let person = fake_user();
    let group = GroupId::new(uuid::Uuid::now_v7());
    for (claimed, registered) in [
        (
            proxiima_core::ClaimedOwner::from(person),
            RegisteredOwner::Personal(person),
        ),
        (group.into(), RegisteredOwner::Group(group)),
    ] {
        let owner = claimed.owner();
        let access = Arc::new(EmptyRegistry::default());
        let auth = EdgeAuth::headless()
            .with_host(Arc::new(StubHostAuth {
                result: Ok(AuthzContext::from_verified_forwarded_owner(
                    fake_user(),
                    claimed,
                    proxiima_core::ForwardedReach::WHOLE,
                    proxiima_core::WriterAttribution {
                        by: uuid::Uuid::now_v7(),
                        via: None,
                    },
                )),
            }))
            .with_owner_access(access.clone());

        let erase = auth.resolve_unbound("host-token".into()).await.unwrap();
        assert!(matches!(
            auth.bind_erase_caller(erase, owner).await,
            Ok(EraseCaller::Unregistered(_))
        ));
        assert_eq!(*access.0.lock().unwrap(), []);
        for _ in 0..2 {
            let ctx = auth.resolve("host-token", owner).await.unwrap();
            assert_eq!(
                ctx.authz.role_for_owner(&owner),
                Some(ForwarderRole::Editor.role())
            );
            assert_eq!(*access.0.lock().unwrap(), [registered]);
        }
    }
}

#[tokio::test]
async fn edge_keeps_exact_caller_keys_separate_from_the_served_surface() {
    let owner = fake_owner();
    let caller_scope = ToolScope::Palette(vec![ScopeKey::parse("host_write").unwrap()]);
    let served = ServedSurface::Palette(Vec::new());
    let auth = EdgeAuth::headless()
        .with_host(Arc::new(StubHostAuth {
            result: Ok(host_owner_context(owner).with_tool_scope(caller_scope.clone())),
        }))
        .with_served_surface(served.clone())
        .with_served_surface(ServedSurface::All);
    let ctx = auth.resolve("host-token", owner).await.unwrap();
    assert_eq!(ctx.authz.tool_scope(), &caller_scope);
    assert_eq!(ctx.authz.served_surface(), &served);
    assert!(ctx.authz.can_access_owner(&owner));
}

#[tokio::test]
async fn edge_cannot_widen_a_hosts_existing_served_restriction() {
    let owner = fake_owner();
    let served = ServedSurface::Palette(vec![ScopeKey::parse("host_write").unwrap()]);
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth {
        result: Ok(host_owner_context(owner).with_served_surface(served.clone())),
    }));
    let ctx = auth.resolve("host-token", owner).await.unwrap();
    assert_eq!(ctx.authz.served_surface(), &served);
    assert_eq!(ctx.authz.tool_scope(), &ToolScope::All);
}

#[tokio::test]
async fn host_material_fails_closed_without_host_authenticator() {
    let auth = EdgeAuth::headless();
    assert!(
        auth.resolve("some-opaque-host-token", fake_owner())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn resolve_preserves_temporary_host_authentication_failure() {
    let edge = EdgeAuth::headless().with_host(Arc::new(StubHostAuth {
        result: Err(AuthError::Unavailable),
    }));
    assert_eq!(
        edge.resolve("host-token", fake_owner()).await.unwrap_err(),
        AuthError::Unavailable
    );
}

#[tokio::test]
async fn host_path_accepts_host_bearer_scoped_to_owner() {
    let owner = fake_owner();
    let authz = host_owner_context(owner);
    assert!(
        authz.owner_scope().is_none(),
        "raw compatibility context is not sealed"
    );
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth { result: Ok(authz) }));

    let ctx = auth
        .resolve("host-token", owner)
        .await
        .expect("host resolves");
    assert_eq!(ctx.authz.auth_path(), AuthProvenance::HostBearer);
    assert_eq!(ctx.owner, owner);
    assert!(
        ctx.authz.owner_scope().is_some(),
        "authenticated edge context is sealed"
    );
}

#[tokio::test]
async fn host_path_accepts_resolved_host_context_for_configured_owner() {
    let owner = fake_owner();
    let authz = host_owner_context(owner);
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth { result: Ok(authz) }));

    let ctx = auth
        .resolve("host-token", owner)
        .await
        .expect("host resolves");
    assert_eq!(ctx.owner, owner);
    assert!(ctx.authz.can_access_owner(&owner));
}

#[tokio::test]
async fn host_context_without_configured_owner_role_is_rejected() {
    let owner = fake_group_owner();
    let authz = AuthzContext::for_subject(fake_user(), AuthPath::HostBearer);
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth { result: Ok(authz) }));

    assert!(auth.resolve("host-token", owner).await.is_err());
}

#[tokio::test]
async fn preconfined_host_context_cannot_reexpand_through_owner_access() {
    let owner = fake_group_owner();
    let other = fake_group_owner();
    let subject = fake_user();
    let authz = host_group_context(subject, owner, Role::admin())
        .narrowed_to_owner(owner)
        .expect("fixture creates an explicitly confined context");
    let auth = EdgeAuth::headless()
        .with_host(Arc::new(StubHostAuth { result: Ok(authz) }))
        .with_owner_access(Arc::new(ReexpansionProbe { subject, other }));

    let selected = auth
        .resolve("host-token", owner)
        .await
        .expect("the already selected owner remains usable");
    assert!(selected.authz.can_access_owner(&owner));
    assert!(!selected.authz.can_access_owner(&other));
    assert!(
        auth.resolve("host-token", other).await.is_err(),
        "owner access must not re-expand a preconfined credential"
    );
}

#[tokio::test]
async fn owner_scoped_ops_deny_host_context_after_role_narrowing() {
    let owner = fake_group_owner();
    let other = fake_group_owner();
    let subject = fake_user();
    let authz = host_group_context(subject, other, Role::admin());
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth { result: Ok(authz) }));
    let ctx = auth
        .resolve("host-token", other)
        .await
        .expect("host resolves");
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        proxiima_core::StoragePorts::rejecting_for_tests(),
    );

    let err = engine
        .get_graph(&ctx.authz, &GetGraphReadRequest { owner })
        .await
        .expect_err("configured owner role must not widen to another owner");

    assert_eq!(err.code, ErrorCode::Forbidden);
}

#[tokio::test]
async fn host_binding_preserves_roles_and_explicit_narrowing_confines() {
    let owner = fake_group_owner();
    let other = fake_group_owner();
    let subject = fake_user();
    let authz = AuthzContext::for_subject_with_role(
        subject,
        [(owner, Role::admin()), (other, Role::admin())],
        AuthPath::HostBearer,
    );
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth { result: Ok(authz) }));

    let ctx = auth
        .resolve("host-token", owner)
        .await
        .expect("host resolves");
    assert!(ctx.authz.can_access_owner(&owner));
    assert!(
        ctx.authz.can_access_owner(&other),
        "binding the session default must retain the credential's other owner roles"
    );
    let narrowed = ctx
        .authz
        .clone()
        .narrowed_to_owner(owner)
        .expect("the selected owner remains attenuable");
    assert!(
        !narrowed.can_access_owner(&other),
        "explicit attenuation must still confine the context"
    );
}

#[tokio::test]
async fn host_principal_cannot_narrow_to_unauthorized_personal_or_group() {
    let authorized = fake_group_owner();
    let unauthorized_group = fake_group_owner();
    let unauthorized_personal = fake_owner();
    let subject = fake_user();
    let authz = host_group_context(subject, authorized, Role::editor());
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth { result: Ok(authz) }));

    assert!(
        auth.resolve("host-token", unauthorized_group)
            .await
            .is_err()
    );
    assert!(
        auth.resolve("host-token", unauthorized_personal)
            .await
            .is_err()
    );
    let selected = auth
        .resolve("host-token", authorized)
        .await
        .expect("authorized group narrows");
    assert_eq!(selected.authz.subject(), subject);
    assert!(
        selected
            .authz
            .clone()
            .narrowed_to_owner(authorized)
            .is_some()
    );
    assert!(selected.authz.can_access_owner(&OwnerId::from(subject)));
    assert!(!selected.authz.can_access_owner(&unauthorized_group));
}

#[tokio::test]
async fn host_claiming_system_path_is_rejected() {
    let owner = fake_owner();
    let authz =
        AuthzContext::unsealed_system_for_tests(OwnerRoles::empty_for_subject(owner.as_user()));
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth { result: Ok(authz) }));
    assert!(auth.resolve("host-token", owner).await.is_err());
}

#[tokio::test]
async fn host_identity_without_owner_access_is_rejected() {
    let owner = fake_owner();
    let stranger = fake_owner();
    let authz = host_owner_context(stranger);
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth { result: Ok(authz) }));
    assert!(auth.resolve("host-token", owner).await.is_err());
}

/// Host-resolved boundary: a subject with no role at all on the
/// deployment-configured owner is rejected at resolve, not later at an
/// engine call. Same fail-closed shape as
/// `host_context_without_configured_owner_role_is_rejected`, restated
/// against the `server_resolved` vocabulary the default OIDC path now
/// always produces.
#[tokio::test]
async fn host_resolved_user_without_role_on_configured_owner_is_rejected() {
    let owner = fake_group_owner();
    let authz = AuthzContext::for_subject(fake_user(), AuthPath::HostBearer);
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth { result: Ok(authz) }));

    assert!(auth.resolve("host-token", owner).await.is_err());
}

/// A host-resolved subject with only `Viewer` on the configured group
/// owner resolves (viewer is a real role), but a manage-only engine
/// operation on that owner must still fail.
#[tokio::test]
async fn host_resolved_user_with_viewer_role_cannot_manage_group() {
    let owner = fake_group_owner();
    let subject = fake_user();
    let authz = host_group_context(subject, owner, Role::viewer());
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth { result: Ok(authz) }));

    let ctx = auth
        .resolve("host-token", owner)
        .await
        .expect("viewer role on the configured owner still resolves");
    assert!(ctx.authz.can_access_owner(&owner));

    let group = owner.as_group();
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        proxiima_core::StoragePorts::rejecting_for_tests(),
    );
    let err = engine
        .add_member(&ctx.authz, group, fake_user().into(), Relation::Editor)
        .await
        .expect_err("viewer role must not be able to manage group membership");

    assert_eq!(err.code, ErrorCode::Forbidden);
}

/// The edge carries authenticated model provenance through unchanged.
/// It has no slot of its own to hold — or to contradict — it.
#[tokio::test]
async fn a_hosts_trusted_model_id_survives_edge_resolution() {
    let owner = fake_owner();
    let authz = host_owner_context(owner)
        .with_trusted_model_id("acme/runner-v3")
        .expect("a well-formed runner id binds");
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth { result: Ok(authz) }));

    let ctx = auth
        .resolve("host-token", owner)
        .await
        .expect("host resolves");

    assert_eq!(ctx.authz.trusted_model_id(), Some("acme/runner-v3"));
}

#[tokio::test]
async fn a_host_that_binds_no_model_identity_yields_none() {
    let owner = fake_owner();
    let auth = EdgeAuth::headless().with_host(Arc::new(StubHostAuth {
        result: Ok(host_owner_context(owner)),
    }));

    let ctx = auth
        .resolve("host-token", owner)
        .await
        .expect("host resolves");

    assert_eq!(ctx.authz.trusted_model_id(), None);
}
