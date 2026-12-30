use super::*;
use crate::MAX_OPERATOR_LABEL_CHARS;
use crate::access::Role;
use crate::protocol::tool as protocol_tool;
use crate::protocol::{action as protocol_action, resource as protocol_resource};
use crate::{GroupId, UserId};
use futures_util::StreamExt;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;
use tokio::time;

#[test]
fn served_surface_admission_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../tests/ledger_vectors.json")).unwrap();
    let read_key = key("read_key");
    for row in vectors["Proxiima.Operations.servedRead"]
        .as_array()
        .unwrap()
    {
        let declaration = KeyDeclaration::shared(
            row["in"][0]
                .as_bool()
                .unwrap()
                .then_some(ToolEffect::ReadOnly),
        );
        let surface = if row["in"][1].as_bool().unwrap() {
            ServedSurface::Palette(vec![read_key.clone()])
        } else {
            ServedSurface::Palette(Vec::new())
        };
        assert_eq!(
            surface.admits(&read_key, declaration),
            row["out"].as_bool().unwrap(),
            "{row}"
        );
    }
}

fn forwarded_writer() -> WriterAttribution {
    WriterAttribution {
        by: uuid::Uuid::from_u128(101),
        via: Some(uuid::Uuid::from_u128(102)),
    }
}

fn owner() -> OwnerId {
    OwnerId::from(UserId::new(uuid::Uuid::now_v7()))
}

fn claims() -> serde_json::Map<String, serde_json::Value> {
    serde_json::json!({
        "iss": "https://issuer.example",
        "sub": "subject",
        "application": {"request": "claim-value", "enabled": true}
    })
    .as_object()
    .expect("claim fixture is an object")
    .clone()
}

#[test]
fn writer_attribution_requires_by_and_explicit_nullable_via() {
    let by = uuid::Uuid::now_v7();
    let via = uuid::Uuid::now_v7();
    for via in [None, Some(via)] {
        let writer = WriterAttribution { by, via };
        let json = serde_json::to_value(writer).unwrap();
        assert_eq!(json, serde_json::json!({ "by": by, "via": via }));
        assert_eq!(
            serde_json::from_value::<WriterAttribution>(json).unwrap(),
            writer
        );
    }
    for invalid in [
        serde_json::json!({ "by": by }),
        serde_json::json!({ "via": null }),
        serde_json::json!({ "by": null, "via": null }),
        serde_json::json!({ "by": "not-a-uuid", "via": null }),
        serde_json::json!({ "by": by, "via": "not-a-uuid" }),
        serde_json::json!({ "by": by, "via": 17 }),
    ] {
        assert!(
            serde_json::from_value::<WriterAttribution>(invalid.clone()).is_err(),
            "{invalid}"
        );
    }
}

#[tokio::test]
async fn writer_is_sealed_once_and_preserved_by_narrowing_and_revalidation() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let context = AuthzContext::for_subject_with_role(
        subject,
        [(group, Role::editor())],
        AuthPath::HostBearer,
    );
    assert_eq!(
        context.writer(),
        WriterAttribution {
            by: subject.into_inner(),
            via: None
        }
    );
    let writer = forwarded_writer();
    let context = context.with_attested_writer(writer).unwrap();
    let sealed = authenticate(
        &VerifiedAuthenticator { context },
        &Credentials::Bearer("verified".into()),
    )
    .await
    .unwrap();
    assert_eq!(sealed.writer(), writer);
    assert_eq!(sealed.owner_scope().unwrap().writer(), writer);
    let narrowed = sealed.clone().narrowed_to_owner(group).unwrap();
    assert_eq!(narrowed.writer(), writer);
    assert_eq!(narrowed.owner_scope().unwrap().writer(), writer);
    assert_eq!(narrowed.identity.writer, writer);
    assert_eq!(narrowed.subject(), subject);
    assert_eq!(narrowed.principal(), OwnerId::from(subject));
    assert!(
        sealed
            .with_attested_writer(WriterAttribution {
                by: uuid::Uuid::now_v7(),
                via: None,
            })
            .is_none()
    );
}

/// No bearer, no authenticator: the runtime's witness alone mints a
/// System context whose owner scope is sealed like an authenticated one.
#[test]
fn a_system_context_is_sealed_from_the_witness_without_a_bearer() {
    let authority = SystemAuthority::issue().0;
    let subject = UserId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let roles = OwnerRoles::for_subject(subject, [(group, Role::admin())]).expect("roles");

    let context = AuthzContext::for_system(&authority, roles);

    assert_eq!(context.auth_path(), AuthProvenance::System);
    assert_eq!(context.subject(), subject);
    let writer = WriterAttribution {
        by: subject.into_inner(),
        via: None,
    };
    assert_eq!(context.writer(), writer);
    assert_eq!(context.owner_scope().unwrap().writer(), writer);
    assert!(context.owner_scope().is_some(), "the owner scope is sealed");
    assert!(context.may_write(&group, MemoryKind::Fact));
    assert!(
        !context.can_access_owner(&OwnerId::from(GroupId::new(uuid::Uuid::now_v7()))),
        "no owner beyond the roles it was given"
    );
}

/// The witness seals a writer the host attested into a System context, and
/// that writer cannot be replaced after the seal.
#[test]
fn a_system_context_seals_the_writer_the_host_attested() {
    let authority = SystemAuthority::issue().0;
    let subject = UserId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let roles = OwnerRoles::for_subject(subject, [(group, Role::ingest())]).expect("roles");
    let writer = WriterAttribution {
        by: uuid::Uuid::now_v7(),
        via: Some(uuid::Uuid::now_v7()),
    };

    let context = AuthzContext::for_system_with_writer(&authority, roles, writer);

    assert_eq!(context.auth_path(), AuthProvenance::System);
    assert_eq!(context.subject(), subject);
    assert_eq!(context.writer(), writer);
    assert_eq!(context.owner_scope().unwrap().writer(), writer);
    assert!(context.may_write(&group, MemoryKind::Fact));
    assert!(
        context
            .clone()
            .with_attested_writer(WriterAttribution {
                by: subject.into_inner(),
                via: None,
            })
            .is_none(),
        "a sealed System context takes no other writer"
    );
}

/// What a resolver or hook is shown of a sealed context keeps its subject,
/// writer, roles and provenance, and loses only the seal
/// (`Proxiima.ErasureExport.shownRoute`).
#[test]
fn a_shown_context_loses_only_the_seal() {
    let (authority, binding) = SystemAuthority::issue();
    let subject = UserId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let roles = OwnerRoles::for_subject(subject, [(group, Role::admin())]).expect("roles");
    let writer = WriterAttribution {
        by: uuid::Uuid::now_v7(),
        via: Some(uuid::Uuid::now_v7()),
    };
    let sealed = AuthzContext::for_system_with_writer(&authority, roles, writer);

    let shown = sealed.shown();

    assert_eq!(sealed.system_hold(&binding), Some(SystemHold::Witness));
    assert_eq!(shown.system_hold(&binding), None, "the seal is gone");
    assert_eq!(shown.auth_path(), AuthProvenance::System);
    assert_eq!(shown.subject(), subject);
    assert_eq!(shown.role_for_owner(&group), Some(Role::admin()));
    assert_eq!(shown.writer(), writer);
    assert_eq!(shown.owner_scope().map(OwnerScope::writer), Some(writer));
    let mut unsealed = sealed.clone();
    unsealed.system_seal = None;
    assert_eq!(*shown, unsealed, "nothing but the seal differs");
}

/// A context sealer seals what the witness would, writer and roles alike,
/// under its own hold: its engine's write gate takes the seal and its
/// owner-inverse lanes do not (`Proxiima.Authentication.systemHoldGrants`),
/// another engine sees no seal, and a resolver or hook is shown it without
/// one.
#[test]
fn a_context_sealer_seals_as_the_witness_under_its_own_hold() {
    let (authority, binding) = SystemAuthority::issue();
    let (_, foreign) = SystemAuthority::issue();
    let subject = UserId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let roles = OwnerRoles::for_subject(subject, [(group, Role::ingest())]).expect("roles");
    let writer = WriterAttribution {
        by: uuid::Uuid::now_v7(),
        via: Some(uuid::Uuid::now_v7()),
    };
    let sealer = authority.context_sealer();

    let from_sealer = sealer.for_system_with_writer(roles.clone(), writer);
    let from_witness = AuthzContext::for_system_with_writer(&authority, roles.clone(), writer);

    assert_eq!(
        from_sealer.system_hold(&binding),
        Some(SystemHold::ContextSealer)
    );
    assert_eq!(
        from_sealer.system_hold(&foreign),
        None,
        "another engine's binding"
    );
    let mut as_witness = from_sealer.clone();
    as_witness.system_seal = from_witness.system_seal.clone();
    assert_eq!(as_witness, from_witness, "nothing but the hold differs");
    assert!(
        from_sealer
            .clone()
            .with_attested_writer(WriterAttribution {
                by: subject.into_inner(),
                via: None,
            })
            .is_none(),
        "a sealed System context takes no other writer"
    );
    assert_eq!(from_sealer.shown().system_hold(&binding), None);
    assert_eq!(
        sealer.for_system(roles.clone()),
        sealer.for_system_with_writer(
            roles,
            WriterAttribution {
                by: subject.into_inner(),
                via: None,
            },
        ),
        "without a writer it writes as its subject"
    );
}

#[test]
fn insecure_single_owner_scope_cannot_expand_beyond_its_owner() {
    // With bare owner ids the synthetic subject's own id *is* the owner,
    // so the old "same uuid, other kind" owner no longer exists; the
    // property kept is that the scope reaches no owner but its own.
    let authority = SystemAuthority::issue().0;
    let group_id = GroupId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(group_id);
    let personal = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
    let context = AuthzContext::for_insecure_single_owner(&authority, group);

    assert_eq!(context.auth_path(), AuthProvenance::HostBearer);
    assert_eq!(context.readable_owners(MemoryKind::Fact), vec![group]);
    assert_eq!(context.writable_owners(MemoryKind::Fact), vec![group]);
    let scope = context.owner_scope().expect("sealed single-owner scope");
    assert_eq!(scope.readable_owners(MemoryKind::Fact), vec![group]);
    assert_eq!(scope.writable_owners(MemoryKind::Fact), vec![group]);
    assert_eq!(
        context.writer(),
        WriterAttribution {
            by: group.into_inner(),
            via: None
        }
    );
    assert_eq!(scope.writer(), context.writer());
    assert!(!context.can_access_owner(&personal));
    assert!(!scope.may_write(&personal, MemoryKind::Fact));
    assert!(
        scope
            .add_group_role(GroupId::new(uuid::Uuid::now_v7()), Role::admin())
            .is_none()
    );
    assert!(context.clone().narrowed_to_owner(personal).is_none());
    assert!(context.narrowed_to_owner(group).is_some());
}

fn receiver_stream<T: Send + 'static>(
    receiver: mpsc::UnboundedReceiver<T>,
) -> impl Stream<Item = T> + Send {
    futures_util::stream::unfold(receiver, |mut receiver| async {
        receiver.recv().await.map(|item| (item, receiver))
    })
}

#[test]
fn single_owner_context_is_owner_accessible() {
    let o = owner();
    let ctx = AuthzContext::single_owner(&o, AuthPath::HostBearer);

    assert_eq!(ctx.auth_path, AuthProvenance::HostBearer);
    assert!(ctx.may_write(&o, MemoryKind::Fact));
    assert!(ctx.can_access_owner(&o));
    assert!(ctx.expires_at().is_none());
    assert!(ctx.owner_scope().is_none());
}

struct VerifiedAuthenticator {
    context: AuthzContext,
}

#[async_trait]
impl Authenticator for VerifiedAuthenticator {
    async fn authenticate(&self, _creds: &Credentials) -> Result<AuthzContext, AuthError> {
        Ok(self.context.clone())
    }
}

struct ForwardedOwnerAccess {
    subject: UserId,
    owner: OwnerId,
    role: crate::ForwarderRole,
    registered: bool,
    probes: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl OwnerAccessPort for ForwardedOwnerAccess {
    async fn resolve_roles_for_subject(
        &self,
        _subject: UserId,
    ) -> Result<OwnerRoles, crate::AccessError> {
        panic!("forwarding must not enumerate memberships")
    }

    fn is_forwarder(&self, subject: UserId) -> Result<bool, crate::AccessError> {
        Ok(subject == self.subject)
    }

    async fn resolve_forwarded_owner_role(
        &self,
        subject: UserId,
        owner: OwnerId,
    ) -> Result<Option<crate::ForwardedOwner>, crate::AccessError> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        Ok(
            (subject == self.subject && owner == self.owner && self.registered)
                .then_some(crate::ForwardedOwner::Person(self.role)),
        )
    }
}

/// The registry's one answer for whatever owner a forwarder names.
struct Registry(crate::ForwardedOwner);

#[async_trait]
impl OwnerAccessPort for Registry {
    async fn resolve_roles_for_subject(
        &self,
        subject: UserId,
    ) -> Result<OwnerRoles, crate::AccessError> {
        OwnerRoles::for_subject(subject, [])
    }

    fn is_forwarder(&self, _subject: UserId) -> Result<bool, crate::AccessError> {
        Ok(true)
    }

    async fn resolve_forwarded_owner_role(
        &self,
        _subject: UserId,
        _owner: OwnerId,
    ) -> Result<Option<crate::ForwardedOwner>, crate::AccessError> {
        Ok(Some(self.0))
    }
}

/// One request for each row of the ledger, and for a delegated sign-in as for
/// a person's own.
#[tokio::test]
async fn own_space_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../tests/ledger_vectors.json")).unwrap();
    let rows = |name: &str| {
        vectors[&format!("Proxiima.OwnerAuthority.{name}")]
            .as_array()
            .unwrap()
            .clone()
    };
    let subject = UserId::new(uuid::Uuid::now_v7());
    let elsewhere = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let mut seen = 0;
    for row in rows("ownSpace") {
        let in_scope = row["in"][1].as_bool().unwrap();
        for writes in [true, false] {
            let role = if writes {
                Role::editor()
            } else {
                Role::viewer()
            };
            let claimed = OwnerId::new(uuid::Uuid::now_v7());
            let forwarded = async |registered| {
                let pending = AuthzContext::from_verified_forwarded_owner(
                    subject,
                    claimed,
                    crate::ForwardedReach::WHOLE,
                    forwarded_writer(),
                )
                .seal_verified_scope();
                match pending
                    .bind_forwarded_owner(&Registry(registered), claimed)
                    .await
                    .unwrap()
                {
                    // Before the claim is bound the request has no role.
                    ForwardedBinding::Registered(_) if !in_scope => pending,
                    ForwardedBinding::Registered(bound) => bound,
                    ForwardedBinding::Unregistered(_) => panic!("the registry holds the owner"),
                }
            };
            let ceiling = if writes {
                crate::ForwarderRole::Editor
            } else {
                crate::ForwarderRole::Viewer
            };
            let requests = match row["in"][0].as_str().unwrap() {
                "principal" => [AuthPath::HostBearer, AuthPath::Delegated]
                    .map(|path| {
                        let space = if in_scope { subject.into() } else { elsewhere };
                        AuthzContext::server_resolved(
                            OwnerRoles::scoped_to(subject, space, role),
                            path,
                        )
                    })
                    .to_vec(),
                "forwardedPerson" => {
                    vec![forwarded(crate::ForwardedOwner::Person(ceiling)).await]
                }
                "forwardedGroup" => vec![forwarded(crate::ForwardedOwner::Group(ceiling)).await],
                other => panic!("unknown request {other}"),
            };
            for request in requests {
                let own = request.own_space();
                let named = match own.map(OwnSpace::owner) {
                    None => "none",
                    Some(owner) if owner == OwnerId::from(subject) => "ofPrincipal",
                    Some(owner) if owner == claimed => "ofForwardedPerson",
                    Some(owner) => panic!("a stranger's space {owner}"),
                };
                assert_eq!(row["out"], named, "{row}");
                let case = serde_json::json!([named, writes]);
                let expected = rows("writesOwnSpace")
                    .into_iter()
                    .find(|row| row["in"] == case)
                    .unwrap();
                assert_eq!(
                    expected["out"],
                    own.is_some_and(OwnSpace::is_writable),
                    "{expected}"
                );
                seen += 1;
            }
        }
    }
    assert_eq!(seen, 16);
}

/// A registry that holds no owner or one, and remembers whom a call registered.
struct GrowingRegistry {
    held: std::sync::Mutex<Option<crate::ForwardedOwner>>,
    registered: std::sync::Mutex<Vec<crate::RegisteredOwner>>,
    /// Whether it takes the owners it is given.
    takes: bool,
    /// How long it looks for an owner.
    lookup: Duration,
}

impl GrowingRegistry {
    fn new(held: Option<crate::ForwardedOwner>, takes: bool) -> Self {
        Self {
            held: held.into(),
            registered: std::sync::Mutex::default(),
            takes,
            lookup: Duration::ZERO,
        }
    }
}

#[async_trait]
impl OwnerAccessPort for GrowingRegistry {
    async fn resolve_roles_for_subject(
        &self,
        subject: UserId,
    ) -> Result<OwnerRoles, crate::AccessError> {
        OwnerRoles::for_subject(subject, [])
    }

    fn is_forwarder(&self, _subject: UserId) -> Result<bool, crate::AccessError> {
        Ok(true)
    }

    async fn resolve_forwarded_owner_role(
        &self,
        _subject: UserId,
        _owner: OwnerId,
    ) -> Result<Option<crate::ForwardedOwner>, crate::AccessError> {
        tokio::time::sleep(self.lookup).await;
        let held = *self.held.lock().unwrap();
        Ok(Some(held.unwrap_or(crate::ForwardedOwner::Unregistered)))
    }

    async fn register_forwarded_owner(
        &self,
        _subject: UserId,
        owner: crate::RegisteredOwner,
    ) -> Result<(), crate::AccessError> {
        self.registered.lock().unwrap().push(owner);
        if self.takes {
            let editor = crate::ForwarderRole::Editor;
            *self.held.lock().unwrap() = Some(match owner {
                crate::RegisteredOwner::Personal(_) => crate::ForwardedOwner::Person(editor),
                crate::RegisteredOwner::Group(_) => crate::ForwardedOwner::Group(editor),
            });
        }
        Ok(())
    }
}

/// Replays `Proxiima.OwnerAuthority.forwardedRegistration`: a call registers
/// an owner nobody holds as what the credential says, and works for what the
/// registry holds then.
#[tokio::test]
async fn forwarded_registration_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../tests/ledger_vectors.json")).unwrap();
    let rows = vectors["Proxiima.OwnerAuthority.forwardedRegistration"]
        .as_array()
        .unwrap();
    assert_eq!(rows.len(), 9);
    let editor = crate::ForwarderRole::Editor;
    for row in rows {
        let held = match &row["in"][0] {
            state if state == "unregistered" => None,
            state if state["registered"][0] == "personal" => {
                Some(crate::ForwardedOwner::Person(editor))
            }
            state if state["registered"][0] == "group" => {
                Some(crate::ForwardedOwner::Group(editor))
            }
            state => panic!("unknown state {state}"),
        };
        let owner = OwnerId::new(uuid::Uuid::now_v7());
        let claimed: ClaimedOwner = match row["in"][1].as_str().unwrap() {
            "person" => owner.as_user().into(),
            "group" => owner.as_group().into(),
            "unstated" => owner.into(),
            kind => panic!("unknown kind {kind}"),
        };
        let expected = match row["out"].as_str() {
            Some("admit") => vec![crate::RegisteredOwner::Personal(owner.as_user())],
            Some("createGroup") => vec![crate::RegisteredOwner::Group(owner.as_group())],
            None => Vec::new(),
            Some(registration) => panic!("unknown registration {registration}"),
        };
        let pending = AuthzContext::from_verified_forwarded_owner(
            UserId::new(uuid::Uuid::now_v7()),
            claimed,
            crate::ForwardedReach::WHOLE,
            forwarded_writer(),
        )
        .seal_verified_scope();
        for takes in [true, false] {
            let port = GrowingRegistry::new(held, takes);
            let bound = pending.admit_forwarded_owner(&port, owner).await;
            assert_eq!(*port.registered.lock().unwrap(), expected, "{row}");
            let Some(now) = *port.held.lock().unwrap() else {
                assert_eq!(bound, Err(AuthError::InvalidCredentials), "{row}");
                continue;
            };
            let bound = bound.unwrap();
            assert!(bound.same_forwarding_claim(&pending), "{row}");
            assert_eq!(bound.role_for_owner(&owner), Some(editor.role()), "{row}");
            assert_eq!(
                bound.own_space().map(OwnSpace::owner),
                matches!(now, crate::ForwardedOwner::Person(_)).then_some(owner),
                "{row}"
            );
        }
        // A binding alone, as the owner erase makes it, registers nobody.
        let port = GrowingRegistry::new(held, true);
        pending.bind_forwarded_owner(&port, owner).await.unwrap();
        assert_eq!(*port.registered.lock().unwrap(), [], "{row}");
    }
}

/// Another owner than the claim's, and a credential that has expired or expires
/// while the registry looks, register nobody.
#[tokio::test]
async fn a_refused_forwarded_call_registers_nobody() {
    let person = UserId::new(uuid::Uuid::now_v7());
    let pending = AuthzContext::from_verified_forwarded_owner(
        UserId::new(uuid::Uuid::now_v7()),
        person,
        crate::ForwardedReach::WHOLE,
        forwarded_writer(),
    )
    .seal_verified_scope();
    let expired = pending
        .clone()
        .with_expires_at(Some(SystemTime::UNIX_EPOCH));
    let expiring = pending
        .clone()
        .with_expires_at(Some(SystemTime::now() + Duration::from_millis(100)));
    let elsewhere = OwnerId::new(uuid::Uuid::now_v7());
    for (context, owner, lookup) in [
        (&pending, elsewhere, Duration::ZERO),
        (&expired, person.into(), Duration::ZERO),
        (&expiring, person.into(), Duration::from_millis(150)),
    ] {
        let mut port = GrowingRegistry::new(None, true);
        port.lookup = lookup;
        assert!(context.admit_forwarded_owner(&port, owner).await.is_err());
        assert_eq!(*port.registered.lock().unwrap(), []);
    }
}

/// Replays `Proxiima.OwnerAuthority.handsOver` for a request of each kind that
/// writes in the space it acts for.
#[tokio::test]
async fn hands_over_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../tests/ledger_vectors.json")).unwrap();
    let rows = vectors["Proxiima.OwnerAuthority.handsOver"]
        .as_array()
        .unwrap();
    assert_eq!(rows.len(), 6);
    for row in rows {
        let subject = UserId::new(uuid::Uuid::now_v7());
        let claimed = OwnerId::new(uuid::Uuid::now_v7());
        let forwarded = async |registered| {
            let pending = AuthzContext::from_verified_forwarded_owner(
                subject,
                claimed,
                crate::ForwardedReach::WHOLE,
                forwarded_writer(),
            )
            .seal_verified_scope();
            match pending
                .bind_forwarded_owner(&Registry(registered), claimed)
                .await
                .unwrap()
            {
                ForwardedBinding::Registered(bound) => (bound, claimed),
                ForwardedBinding::Unregistered(_) => panic!("the registry holds the owner"),
            }
        };
        let ceiling = crate::ForwarderRole::Editor;
        let (request, space) = match row["in"][0].as_str().unwrap() {
            "principal" => (
                AuthzContext::for_subject(subject, AuthPath::HostBearer),
                subject.into(),
            ),
            "forwardedPerson" => forwarded(crate::ForwardedOwner::Person(ceiling)).await,
            "forwardedGroup" => forwarded(crate::ForwardedOwner::Group(ceiling)).await,
            other => panic!("unknown request {other}"),
        };
        let request = if row["in"][1].as_bool().unwrap() {
            request.narrowed_to_owner(space).unwrap()
        } else {
            request
        };
        let expected = row["out"].as_bool().unwrap().then_some(space);
        assert_eq!(request.hands_over_from(), expected, "{row}");
    }
}

#[test]
fn group_goal_work_follows_membership_not_the_memory_write_ceiling() {
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let member = |role| {
        AuthzContext::for_subject_with_role(
            UserId::new(uuid::Uuid::now_v7()),
            [(group, role)],
            AuthPath::HostBearer,
        )
    };
    let viewer = member(Role::viewer());
    assert!(viewer.may_run_tool(&group, OwnerAccess::GoalWork));
    assert!(!viewer.may_run_tool(&group, OwnerAccess::Write));
    assert!(!viewer.may_write(&group, MemoryKind::Fact));
    assert!(!viewer.may_write(&group, MemoryKind::Perspective));
    assert!(member(Role::admin()).may_work_goals(&group));
    assert!(!member(Role::ingest()).may_work_goals(&group));
    let delegated = AuthzContext::for_subject_with_role(
        UserId::new(uuid::Uuid::now_v7()),
        [(group, Role::viewer())],
        AuthPath::Delegated,
    );
    assert!(
        !delegated.may_work_goals(&group),
        "a delegated request works Goals only where it administers"
    );
    let outsider = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    assert!(!viewer.may_work_goals(&outsider));
    assert!(!member(Role::admin()).may_work_goals(&outsider));
}

#[tokio::test]
async fn forwarded_owner_scope_is_exact_and_keeps_the_forwarding_identity() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let stranger = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
    let unrelated = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let expires = SystemTime::now() + Duration::from_mins(1);
    for owner in [OwnerId::from(subject), stranger] {
        for forwarding_role in [
            crate::ForwarderRole::Viewer,
            crate::ForwarderRole::Ingest,
            crate::ForwarderRole::Editor,
        ] {
            let role = forwarding_role.role();
            let port = ForwardedOwnerAccess {
                subject,
                owner,
                role: forwarding_role,
                registered: true,
                probes: std::sync::atomic::AtomicUsize::new(0),
            };
            let pending = AuthzContext::from_verified_forwarded_owner(
                subject,
                owner,
                crate::ForwardedReach::WHOLE,
                forwarded_writer(),
            )
            .with_expires_at(Some(expires))
            .with_tool_scope(ToolScope::Palette(Vec::new()))
            .with_trusted_model_id("trusted-forwarder-model")
            .unwrap();
            assert!(pending.readable_owners(MemoryKind::Fact).is_empty());
            assert!(!pending.can_access_owner(&OwnerId::from(subject)));
            assert!(
                pending
                    .clone()
                    .with_host_resolved_role(unrelated.as_group(), Role::admin())
                    .is_none()
            );
            assert!(
                registered(&pending, &port, owner).await.is_none(),
                "unsealed claims grant nothing"
            );
            let sealed = authenticate(
                &VerifiedAuthenticator { context: pending },
                &Credentials::Bearer("verified".into()),
            )
            .await
            .unwrap();
            assert!(registered(&sealed, &port, unrelated).await.is_none());
            assert_eq!(
                port.probes.load(Ordering::SeqCst),
                0,
                "selection mismatch must precede target lookup"
            );
            let bound = registered(&sealed, &port, owner).await.unwrap();
            assert_eq!(port.probes.load(Ordering::SeqCst), 1);
            assert_eq!(bound.subject(), subject);
            assert_eq!(bound.writer(), forwarded_writer());
            assert_eq!(bound.identity.writer, forwarded_writer());
            assert_eq!(bound.principal(), OwnerId::from(subject));
            assert_eq!(bound.verified_forwarded_owner(), Some(owner));
            assert_eq!(bound.role_for_owner(&owner), Some(role));
            assert!(!bound.may_work_goals(&owner), "forwarding works no Goals");
            assert_eq!(bound.expires_at(), Some(expires));
            assert_eq!(bound.trusted_model_id(), Some("trusted-forwarder-model"));
            assert_eq!(bound.tool_scope(), &ToolScope::Palette(Vec::new()));
            assert_eq!(bound.readable_owners(MemoryKind::Fact), [owner]);
            assert!(!bound.may_manage(&owner));
            for kind in MemoryKind::ALL {
                assert_eq!(bound.may_read(&owner, kind), role.may_read(kind));
                assert_eq!(bound.may_write(&owner, kind), role.may_write(kind));
                assert!(!bound.may_read(&unrelated, kind));
                assert!(!bound.may_write(&unrelated, kind));
            }
            if owner != OwnerId::from(subject) {
                assert!(!bound.may_read(&OwnerId::from(subject), MemoryKind::Fact));
            }
            assert!(bound.clone().narrowed_to_owner(unrelated).is_none());
            assert!(
                bound
                    .with_authenticated_group_role(&port, unrelated.as_group())
                    .await
                    .is_err()
            );
            let scope = bound.owner_scope().unwrap();
            assert_eq!(scope.subject(), subject);
            assert_eq!(scope.writer(), forwarded_writer());
            assert_eq!(scope.readable_owners(MemoryKind::Fact), [owner]);
            assert!(scope.managed_owners().is_empty());
        }
    }
}

/// `Proxiima.Authentication.forwardedReadLimit` and
/// `Proxiima.Authentication.forwardedGoalLimit`: the claimed reach lowers the
/// policy role's memory reach and its Goal access, and nothing else.
#[tokio::test]
async fn forwarded_owner_reads_no_further_than_its_claimed_reach() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let owner = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    for forwarding_role in [
        crate::ForwarderRole::Viewer,
        crate::ForwarderRole::Ingest,
        crate::ForwarderRole::Editor,
    ] {
        let policy = forwarding_role.role();
        for (read, goals) in [
            crate::AccessCeiling::None,
            crate::AccessCeiling::Fact,
            crate::AccessCeiling::Abstraction,
            crate::AccessCeiling::Perspective,
        ]
        .into_iter()
        .flat_map(|read| {
            [
                crate::GoalAccess::None,
                crate::GoalAccess::Reads,
                crate::GoalAccess::Works,
            ]
            .map(|goals| (read, goals))
        }) {
            let reach = crate::ForwardedReach { read, goals };
            let port = ForwardedOwnerAccess {
                subject,
                owner,
                role: forwarding_role,
                registered: true,
                probes: std::sync::atomic::AtomicUsize::new(0),
            };
            let sealed = authenticate(
                &VerifiedAuthenticator {
                    context: AuthzContext::from_verified_forwarded_owner(
                        subject,
                        owner,
                        reach,
                        forwarded_writer(),
                    ),
                },
                &Credentials::Bearer("verified".into()),
            )
            .await
            .unwrap();
            let bound = registered(&sealed, &port, owner).await;
            for kind in MemoryKind::ALL {
                assert_eq!(
                    bound
                        .as_ref()
                        .is_some_and(|bound| bound.may_read(&owner, kind)),
                    policy.may_read(kind) && read.allows(kind),
                    "{forwarding_role:?} at {reach:?} reading {kind:?}"
                );
                assert!(
                    !bound
                        .as_ref()
                        .is_some_and(|bound| bound.may_write(&owner, kind) && !read.allows(kind)),
                    "{forwarding_role:?} at {reach:?} writing {kind:?}"
                );
            }
            if let Some(bound) = bound {
                assert_eq!(
                    bound.may_read_goals(&owner),
                    policy.reads_goals() && goals != crate::GoalAccess::None,
                    "{forwarding_role:?} at {reach:?} reading Goals"
                );
                assert_eq!(bound.verified_forwarded_reach(), Some(reach));
            }
        }
    }
}

#[tokio::test]
async fn forwarded_owner_refuses_expiry_unknown_owners_and_unconfigured_subjects() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
    let port = ForwardedOwnerAccess {
        subject,
        owner,
        role: crate::ForwarderRole::Editor,
        registered: false,
        probes: std::sync::atomic::AtomicUsize::new(0),
    };
    let expired = AuthzContext::from_verified_forwarded_owner(
        subject,
        owner,
        crate::ForwardedReach::WHOLE,
        forwarded_writer(),
    )
    .with_expires_at(Some(SystemTime::UNIX_EPOCH))
    .seal_verified_scope();
    assert!(registered(&expired, &port, owner).await.is_none());
    let unconfigured = AuthzContext::from_verified_forwarded_owner(
        UserId::new(uuid::Uuid::now_v7()),
        owner,
        crate::ForwardedReach::WHOLE,
        forwarded_writer(),
    )
    .seal_verified_scope();
    assert!(registered(&unconfigured, &port, owner).await.is_none());
    assert_eq!(port.probes.load(Ordering::SeqCst), 0);
    let unknown = AuthzContext::from_verified_forwarded_owner(
        subject,
        owner,
        crate::ForwardedReach::WHOLE,
        forwarded_writer(),
    )
    .seal_verified_scope();
    assert!(registered(&unknown, &port, owner).await.is_none());
    assert_eq!(port.probes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn forwarded_owner_binding_cannot_extend_the_sealed_expiry() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
    let port = ForwardedOwnerAccess {
        subject,
        owner,
        role: crate::ForwarderRole::Editor,
        registered: true,
        probes: std::sync::atomic::AtomicUsize::new(0),
    };
    let sealed_expiry = SystemTime::now() + Duration::from_mins(2);
    let pending = AuthzContext::from_verified_forwarded_owner(
        subject,
        owner,
        crate::ForwardedReach::WHOLE,
        forwarded_writer(),
    )
    .with_expires_at(Some(sealed_expiry))
    .seal_verified_scope();
    let earlier = sealed_expiry - Duration::from_mins(1);
    for (changed, expected) in [
        (None, sealed_expiry),
        (Some(sealed_expiry + Duration::from_mins(1)), sealed_expiry),
        (Some(earlier), earlier),
    ] {
        let bound = registered(&pending.clone().with_expires_at(changed), &port, owner)
            .await
            .unwrap();
        assert_eq!(bound.expires_at(), Some(expected));
        assert_eq!(bound.owner_scope().unwrap().expires_at(), Some(expected));
        assert_eq!(
            bound.clone().narrowed_to_owner(owner).unwrap().expires_at(),
            Some(expected)
        );
    }
    let expired = pending.with_expires_at(Some(SystemTime::UNIX_EPOCH));
    assert!(registered(&expired, &port, owner).await.is_none());
    assert_eq!(port.probes.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn only_core_authentication_seals_an_owner_scope() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let context = AuthzContext::for_subject_with_role(
        subject,
        [(group, Role::editor())],
        AuthPath::HostBearer,
    );
    assert!(context.owner_scope().is_none());

    let verified = authenticate(
        &VerifiedAuthenticator { context },
        &Credentials::Bearer("opaque".to_string()),
    )
    .await
    .expect("the trusted authenticator succeeds");
    let scope = verified.owner_scope().expect("authentication seals scope");
    assert!(scope.may_write(&group, MemoryKind::Fact));
    assert!(
        verified
            .clone()
            .with_host_resolved_role(GroupId::new(uuid::Uuid::now_v7()), Role::admin())
            .is_none()
    );
    let narrowed = verified
        .narrowed_to_owner(group)
        .expect("authorized group remains selectable");
    assert_eq!(
        narrowed
            .owner_scope()
            .expect("scope survives")
            .readable_owners(MemoryKind::Fact),
        vec![group]
    );
}

#[test]
fn resolved_subject_context_gets_role_ceilings() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let roles = OwnerRoles::for_subject(subject, [(group, Role::editor())]).unwrap();

    let ctx = AuthzContext::server_resolved(roles, AuthPath::HostBearer);

    assert_eq!(ctx.subject(), subject);
    assert!(ctx.may_administer(&OwnerId::from(subject)));
    assert!(ctx.may_write(&group, MemoryKind::Perspective));
    assert!(ctx.may_work_goals(&group));
    assert!(!ctx.may_administer(&group));
    assert!(!ctx.may_manage(&group));

    let readable = ctx.readable_owners(MemoryKind::Perspective);
    assert_eq!(readable.len(), 2, "own personal owner plus the one group");
    assert!(readable.contains(&OwnerId::from(subject)));
    assert!(readable.contains(&group));
    assert!(ctx.may_read_goals(&OwnerId::from(subject)) && ctx.may_read_goals(&group));
}

/// A bound read set keeps the wider roles it was bound with, and never
/// outlives the context's deadline.
#[test]
fn the_bound_reader_follows_the_contexts_deadline() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let bound = AuthzContext::for_subject_with_role(
        subject,
        [(group, Role::editor())],
        AuthPath::HostBearer,
    )
    .with_expires_at(Some(SystemTime::now() + Duration::from_mins(5)))
    .seal_verified_scope()
    .with_read_set(crate::ReadSet::default())
    .unwrap();
    let narrowed = bound.narrowed_to_owner(group).unwrap();

    let reads = narrowed.bound_reads();
    let reader = reads.reader().expect("bound on a sealed context");
    assert!(reader.may_read(&OwnerId::from(subject), MemoryKind::Fact));
    assert!(reader.may_read(&group, MemoryKind::Fact));

    let expired = narrowed.with_expires_at(Some(SystemTime::UNIX_EPOCH));
    let reads = expired.bound_reads();
    let reader = reads.reader().expect("still bound");
    assert!(reader.is_expired());
    assert!(!reader.may_read(&group, MemoryKind::Fact));
}

/// Roles, accessible owners and expiry answer from one state: a
/// narrowed context agrees with its sealed scope on all three, and an
/// expired one answers nothing anywhere.
#[test]
fn roles_accessible_owners_and_expiry_answer_from_one_state() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let personal = OwnerId::from(subject);
    let deadline = SystemTime::now() + Duration::from_mins(5);
    let sealed = AuthzContext::for_subject_with_role(
        subject,
        [(group, Role::editor())],
        AuthPath::HostBearer,
    )
    .with_expires_at(Some(deadline))
    .seal_verified_scope();

    let narrowed = sealed.clone().narrowed_to_owner(group).unwrap();
    let scope = narrowed.owner_scope().unwrap();
    assert_eq!(narrowed.expires_at(), Some(deadline));
    assert_eq!(scope.expires_at(), Some(deadline));
    assert_eq!(narrowed.accessible_owners().collect::<Vec<_>>(), [group]);
    assert!(narrowed.can_access_owner(&group) && !narrowed.can_access_owner(&personal));
    assert_eq!(narrowed.role_for_owner(&personal), None);
    assert_eq!(scope.role_for_owner(&personal), None);

    let expired = sealed.with_expires_at(Some(SystemTime::UNIX_EPOCH));
    let scope = expired.owner_scope().unwrap();
    for owner in [&group, &personal] {
        assert!(!expired.may_read(owner, MemoryKind::Fact), "{owner:?}");
        assert!(!expired.may_write(owner, MemoryKind::Fact), "{owner:?}");
        assert!(!expired.can_access_owner(owner), "{owner:?}");
        assert_eq!(expired.role_for_owner(owner), None, "{owner:?}");
        assert!(!scope.may_read(owner, MemoryKind::Fact), "{owner:?}");
    }
    assert!(expired.accessible_owners().next().is_none());
    assert!(expired.clone().narrowed_to_owner(group).is_none());
}

/// The forwarder shape: a subject whose resolved map carries no Group
/// at all is still narrowed to one party, on a role the host resolved
/// for that party alone. The role is folded into the map and the one
/// narrowing path reads it — the same path that refused the owner a
/// moment earlier, when the map did not carry it.
#[test]
fn a_host_resolved_role_narrows_to_exactly_that_owner() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let group_id = GroupId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(group_id);
    let roles = OwnerRoles::for_subject(subject, []).unwrap();
    let ctx = AuthzContext::server_resolved(roles, AuthPath::HostBearer);

    assert!(
        ctx.clone().narrowed_to_owner(group).is_none(),
        "the eager map has no role for this group"
    );

    let with_role = ctx
        .with_host_resolved_role(group_id, Role::editor())
        .expect("a host-resolved Group role folds into the map");
    assert!(
        with_role.can_access_owner(&group),
        "the accessible set is recomputed from the extended map"
    );
    let narrowed = with_role
        .narrowed_to_owner(group)
        .expect("the one narrowing path now finds the role");

    assert_eq!(narrowed.subject(), subject);
    assert_eq!(narrowed.auth_path(), AuthProvenance::HostBearer);
    assert_eq!(narrowed.role_for_owner(&group), Some(Role::editor()));
    assert!(narrowed.may_write(&group, MemoryKind::Perspective));
    assert!(!narrowed.may_administer(&group));
    assert_eq!(
        narrowed.readable_owners(MemoryKind::Perspective),
        vec![group],
        "the narrowed set is exactly the one party"
    );
    assert!(narrowed.can_access_owner(&group));
    assert!(
        !narrowed.can_access_owner(&OwnerId::from(subject)),
        "accessible principals are recomputed from the narrowed roles"
    );
}

/// One request, one party: narrowing again for the next party starts
/// from the authenticated context, and neither narrowing can see the
/// other's owner.
#[test]
fn each_host_resolved_narrowing_sees_only_its_own_party() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let first_id = GroupId::new(uuid::Uuid::now_v7());
    let second_id = GroupId::new(uuid::Uuid::now_v7());
    let first = OwnerId::from(first_id);
    let second = OwnerId::from(second_id);
    let ctx = AuthzContext::server_resolved(
        OwnerRoles::for_subject(subject, []).unwrap(),
        AuthPath::HostBearer,
    );

    let to_first = ctx
        .clone()
        .with_host_resolved_role(first_id, Role::editor())
        .and_then(|ctx| ctx.narrowed_to_owner(first))
        .expect("first party resolves");
    let to_second = ctx
        .with_host_resolved_role(second_id, Role::viewer())
        .and_then(|ctx| ctx.narrowed_to_owner(second))
        .expect("second party resolves");

    assert!(to_first.can_access_owner(&first) && !to_first.can_access_owner(&second));
    assert!(to_second.can_access_owner(&second) && !to_second.can_access_owner(&first));
    assert!(!to_second.may_write(&second, MemoryKind::Fact));
}

/// Personal owners are a kernel rule, not a membership row: no resolved
/// role can reach the map for one (the fold is typed on `GroupId`), so
/// a stranger's personal owner stays refused and the subject's own
/// still narrows through the one path, to `personal`, whatever Group
/// roles were folded in beside it.
#[test]
fn a_host_resolved_role_never_authorizes_a_foreign_personal_owner() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let stranger = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
    let ctx = AuthzContext::server_resolved(
        OwnerRoles::for_subject(subject, []).unwrap(),
        AuthPath::HostBearer,
    )
    .with_host_resolved_role(GroupId::new(uuid::Uuid::now_v7()), Role::admin())
    .expect("a Group role folds");

    assert!(ctx.clone().narrowed_to_owner(stranger).is_none());

    let own = ctx
        .narrowed_to_owner(OwnerId::from(subject))
        .expect("the subject's own personal owner narrows");
    assert_eq!(
        own.role_for_owner(&OwnerId::from(subject)),
        Some(Role::personal())
    );
    assert!(!own.may_manage(&OwnerId::from(subject)));
}

/// A role is folded in before authentication seals the context; a sealed
/// context takes none.
#[test]
fn a_sealed_context_takes_no_host_resolved_role() {
    let group = GroupId::new(uuid::Uuid::now_v7());
    let sealed = crate::test_fixtures::authenticated_context(AuthzContext::for_subject(
        UserId::new(uuid::Uuid::now_v7()),
        AuthPath::HostBearer,
    ));

    assert!(
        sealed
            .with_host_resolved_role(group, Role::admin())
            .is_none()
    );
}

/// A default selects among the owners the context already carries; it
/// can never name one the map lacks, so it cannot grant anything.
#[test]
fn a_default_owner_must_be_one_the_context_carries() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let tenant = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let elsewhere = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let roles = OwnerRoles::for_subject(subject, [(tenant, Role::editor())]).unwrap();
    let ctx = AuthzContext::server_resolved(roles, AuthPath::HostBearer);
    assert_eq!(ctx.default_owner(), None);

    for carried in [tenant, OwnerId::from(subject)] {
        let named = ctx.clone().with_default_owner(carried).expect("carried");
        assert_eq!(named.default_owner(), Some(carried));
    }
    assert!(ctx.clone().with_default_owner(elsewhere).is_none());
    assert!(
        ctx.with_default_owner(OwnerId::from(UserId::new(uuid::Uuid::now_v7())))
            .is_none(),
        "another subject's personal owner is never carried"
    );
}

/// A narrowed context is bound to one owner; a default left on it would
/// name an owner the context can no longer act for.
#[test]
fn narrowing_drops_the_default() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let tenant = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let roles = OwnerRoles::for_subject(subject, [(tenant, Role::editor())]).unwrap();
    let ctx = AuthzContext::server_resolved(roles, AuthPath::HostBearer)
        .with_default_owner(tenant)
        .expect("carried");

    let narrowed = ctx
        .clone()
        .narrowed_to_owner(OwnerId::from(subject))
        .expect("own personal owner");
    assert_eq!(narrowed.default_owner(), None);

    let cleared = ctx.without_default_owner();
    assert_eq!(cleared.default_owner(), None);
    assert!(cleared.role_for_owner(&tenant).is_some());
    assert!(cleared.role_for_owner(&OwnerId::from(subject)).is_some());
}

#[test]
fn contexts_carry_no_verified_claims_by_default() {
    let context = AuthzContext::single_owner(&owner(), AuthPath::HostBearer);
    assert_eq!(context.verified_claims(), None);
}

// `Proxiima.Authentication.verifiedContext`.
#[test]
fn verified_claims_survive_cloning_and_owner_narrowing() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let claims = claims();
    let context = AuthzContext::for_subject_with_role(
        subject,
        [(group, Role::editor())],
        AuthPath::HostBearer,
    )
    .with_verified_claims(claims.clone());
    assert_eq!(context.verified_claims(), Some(&claims));
    assert_eq!(context.clone().verified_claims(), Some(&claims));

    for owner in [group, OwnerId::from(subject)] {
        let narrowed = context
            .clone()
            .narrowed_to_owner(owner)
            .expect("owner role");
        assert_eq!(narrowed.verified_claims(), Some(&claims));
    }
}

#[test]
fn verified_claim_values_are_redacted_from_context_debug() {
    let context =
        AuthzContext::single_owner(&owner(), AuthPath::HostBearer).with_verified_claims(claims());
    let debug = format!("{context:?}");
    assert!(!debug.contains("claim-value"));
    assert!(!debug.contains("https://issuer.example"));
}

/// `trusted_model_id` is identity, not a capability: it must survive
/// every narrowing the edge performs between authentication and the
/// tool call, exactly like `subject`.
#[test]
fn a_trusted_model_id_survives_owner_narrowing_and_revalidation() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let group = OwnerId::from(GroupId::new(uuid::Uuid::now_v7()));
    let roles = OwnerRoles::for_subject(subject, [(group, Role::editor())]).unwrap();

    let ctx = AuthzContext::server_resolved(roles, AuthPath::HostBearer)
        .with_trusted_model_id("runner/pinned")
        .expect("a well-formed runner id binds");

    assert_eq!(ctx.trusted_model_id(), Some("runner/pinned"));
    assert_eq!(
        ctx.identity.trusted_model_id.as_deref(),
        Some("runner/pinned"),
        "a revalidated stream keeps the bound model identity"
    );

    let narrowed = ctx
        .clone()
        .narrowed_to_owner(group)
        .expect("editor narrows to the group owner");
    assert_eq!(narrowed.trusted_model_id(), Some("runner/pinned"));
    assert_eq!(narrowed.subject(), subject);

    let personal = ctx
        .narrowed_to_owner(OwnerId::from(subject))
        .expect("own personal owner narrows");
    assert_eq!(personal.trusted_model_id(), Some("runner/pinned"));
}

/// Nothing binds a model identity unless an authenticator says so: the
/// test constructors and the fail-closed context all leave it absent.
#[test]
fn contexts_carry_no_trusted_model_id_by_default() {
    let owner = owner();
    assert_eq!(
        AuthzContext::single_owner(&owner, AuthPath::HostBearer).trusted_model_id(),
        None
    );
    assert_eq!(
        AuthzContext::for_subject(UserId::new(uuid::Uuid::now_v7()), AuthPath::HostBearer)
            .trusted_model_id(),
        None
    );
}

/// The bound is applied where the value is bound, not where it is
/// later used: an authenticator that binds an unusable id learns at the
/// boundary that produced it, not on some later write.
#[test]
fn a_bound_trusted_model_id_is_trimmed_and_bounded() {
    let owner = owner();
    let base = || AuthzContext::single_owner(&owner, AuthPath::HostBearer);

    assert_eq!(
        base()
            .with_trusted_model_id("  runner/pinned  ")
            .expect("trims")
            .trusted_model_id(),
        Some("runner/pinned"),
        "one trim, at the boundary, so every later comparison is on the same string"
    );

    for blank in ["", "   "] {
        assert_eq!(
            base().with_trusted_model_id(blank).unwrap_err(),
            TrustedModelIdError::Blank
        );
    }

    assert!(
        base()
            .with_trusted_model_id("m".repeat(MAX_OPERATOR_LABEL_CHARS))
            .is_ok(),
        "the bound itself fits"
    );
    assert_eq!(
        base()
            .with_trusted_model_id("m".repeat(MAX_OPERATOR_LABEL_CHARS + 1))
            .unwrap_err(),
        TrustedModelIdError::TooLong {
            chars: MAX_OPERATOR_LABEL_CHARS + 1,
            max: MAX_OPERATOR_LABEL_CHARS,
        }
    );
}

/// There is no way to spell "clear it": the builder takes a `String`,
/// so no later step in a chain can drop provenance an authenticator
/// established.
#[test]
fn a_bound_trusted_model_id_cannot_be_cleared_by_a_later_builder_step() {
    let owner = owner();
    let ctx = AuthzContext::single_owner(&owner, AuthPath::HostBearer)
        .with_trusted_model_id("runner/pinned")
        .expect("binds")
        .with_tool_scope(ToolScope::Palette(Vec::new()))
        .with_expires_at(Some(SystemTime::UNIX_EPOCH));

    assert_eq!(ctx.trusted_model_id(), Some("runner/pinned"));
}

fn key(text: &str) -> ScopeKey {
    ScopeKey::parse(text).expect("a scope key")
}

fn tool(name: &str) -> ToolName {
    ToolName::parse(name).expect("a tool name")
}

fn action(name: &str) -> ActionName {
    ActionName::parse(name).expect("an action name")
}

fn palette(ids: &[&str]) -> ToolScope {
    ToolScope::Palette(ids.iter().map(|id| key(id)).collect())
}

#[test]
fn palette_scope_allows_and_denies() {
    let scope = palette(&[protocol_resource::MEMORY]);

    assert!(scope.allows(&key(protocol_resource::MEMORY)));
    assert!(!scope.allows(&key(protocol_action::CORE_GOAL_SET)));
}

#[test]
fn deployment_admits_declared_reads_but_callers_require_exact_keys() {
    let empty = ServedSurface::Palette(Vec::new());
    let search_key = key(protocol_tool::CORE_SEARCH_MEMORIES);
    let read = KeyDeclaration::shared(Some(ToolEffect::ReadOnly));
    let owner_read = KeyDeclaration {
        audience: ToolAudience::Owner,
        ..read
    };
    assert!(empty.admits(&search_key, read));
    assert!(empty.admits(&search_key, owner_read));
    assert!(!empty.admits(&search_key, KeyDeclaration::UNDECLARED));
    assert!(!empty.admits(
        &search_key,
        KeyDeclaration::shared(Some(ToolEffect::Additive(Replay::Idempotent)))
    ));
    let holding = ServedSurface::Palette(vec![search_key.clone()]);
    assert!(holding.admits(&search_key, KeyDeclaration::UNDECLARED));
    assert!(holding.admits(&search_key, owner_read));
    let mut capabilities = CapabilitySet {
        tool_scope: palette(&[]),
        served_surface: empty,
    };
    for declaration in [read, owner_read, KeyDeclaration::UNDECLARED] {
        assert!(!capabilities.admits(&search_key, declaration));
    }
    capabilities.tool_scope = palette(&[
        protocol_tool::CORE_SEARCH_MEMORIES,
        protocol_resource::MEMORY,
    ]);
    assert!(capabilities.admits(&search_key, read));
    assert!(capabilities.admits(&search_key, owner_read));
    assert!(!capabilities.admits(&search_key, KeyDeclaration::UNDECLARED));
    assert!(capabilities.admits(&key(protocol_resource::MEMORY), read));
    assert!(!capabilities.admits(&key(protocol_resource::GRAPH), read));
}

#[test]
fn deployment_restrictions_survive_narrowing_and_cannot_be_reopened() {
    let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
    let surface = ServedSurface::Palette(vec![key(protocol_tool::CORE_REMEMBER)]);
    let context = AuthzContext::single_owner(&owner, AuthPath::HostBearer)
        .with_tool_scope(palette(&[protocol_tool::CORE_SEARCH_MEMORIES]))
        .with_served_surface(surface.clone())
        .with_served_surface(ServedSurface::All);
    assert_eq!(context.served_surface(), &surface);
    assert_eq!(
        context.capabilities().tool_scope,
        palette(&[protocol_tool::CORE_SEARCH_MEMORIES])
    );
    let narrowed = context
        .clone()
        .narrowed_to_owner(owner)
        .expect("the authenticated owner");
    assert_eq!(narrowed.capabilities(), context.capabilities());
    let disjoint = narrowed.with_served_surface(ServedSurface::Palette(vec![key(
        protocol_tool::CORE_FORGET,
    )]));
    assert_eq!(
        disjoint.served_surface(),
        &ServedSurface::Palette(Vec::new())
    );
    assert!(disjoint.capabilities().admits(
        &key(protocol_tool::CORE_SEARCH_MEMORIES),
        KeyDeclaration::shared(Some(ToolEffect::ReadOnly))
    ));
}

#[test]
fn allows_action_requires_leaf_scope_key() {
    let scope = palette(&[protocol_action::CORE_GOAL_SET]);

    assert!(scope.allows_action(&tool(protocol_tool::CORE_GOAL), &action("set")));
    assert!(!scope.allows_action(&tool(protocol_tool::CORE_GOAL), &action("pause")));
    assert!(!scope.allows(&key(protocol_tool::CORE_GOAL)));
}

#[test]
fn allows_group_advertisement_requires_a_leaf_key() {
    let leaf = palette(&[protocol_action::CORE_GOAL_SET]);
    let flat = palette(&[protocol_tool::CORE_GOAL]);
    let unrelated = palette(&[protocol_resource::MEMORY]);
    let goal = tool(protocol_tool::CORE_GOAL);

    assert!(ToolScope::All.allows_group_advertisement(&goal));
    assert!(leaf.allows_group_advertisement(&goal));
    assert!(!flat.allows_group_advertisement(&goal));
    assert!(!unrelated.allows_group_advertisement(&goal));
}

#[test]
fn flat_tool_advertisement_requires_the_exact_tool_id() {
    let exact = palette(&[protocol_tool::CORE_SEARCH_MEMORIES]);
    let bogus_leaf = palette(&[&format!("{}:unknown", protocol_tool::CORE_SEARCH_MEMORIES)]);
    let dispatcher_leaf = palette(&[protocol_action::CORE_GOAL_SET]);
    let search = tool(protocol_tool::CORE_SEARCH_MEMORIES);

    assert!(exact.allows_tool_advertisement(&search, false));
    assert!(!bogus_leaf.allows_tool_advertisement(&search, false));
    assert!(dispatcher_leaf.allows_tool_advertisement(&tool(protocol_tool::CORE_GOAL), true));
}

#[test]
fn tool_scope_intersect_only_narrows_never_widens() {
    let mem = palette(&[
        protocol_resource::MEMORY,
        protocol_tool::CORE_SEARCH_MEMORIES,
    ]);

    // `All` is the identity element in both positions.
    assert_eq!(ToolScope::All.intersect(&mem), mem);
    assert_eq!(mem.intersect(&ToolScope::All), mem);
    assert_eq!(ToolScope::All.intersect(&ToolScope::All), ToolScope::All);

    // One caller restriction cannot re-add keys another omitted.
    let caller = palette(&[protocol_resource::MEMORY, protocol_action::CORE_GOAL_SET]);
    let result = mem.intersect(&caller);
    assert!(result.allows(&key(protocol_resource::MEMORY)));
    assert!(!result.allows(&key(protocol_tool::CORE_SEARCH_MEMORIES))); // caller lacked it
    assert!(!result.allows(&key(protocol_action::CORE_GOAL_SET))); // the other restriction lacked it

    // Disjoint palettes intersect to empty (deny-all), never widening.
    assert_eq!(
        palette(&["a"]).intersect(&palette(&["b"])),
        ToolScope::Palette(Vec::new())
    );
}

/// Intersection is key equality: a bare dispatcher name holds none of its
/// leaves, so neither palette narrows the other through subsumption. The
/// order of the receiver is kept.
#[test]
fn intersect_is_key_equality_without_subsumption() {
    let bare = palette(&[protocol_tool::CORE_GOAL]);
    let leaves = palette(&[protocol_action::CORE_GOAL_SET]);

    assert_eq!(bare.intersect(&leaves), ToolScope::Palette(Vec::new()));
    assert_eq!(leaves.intersect(&bare), ToolScope::Palette(Vec::new()));

    let wide = palette(&["c", "a", "b"]);
    let narrow = palette(&["b", "c"]);
    assert_eq!(wide.intersect(&narrow), palette(&["c", "b"]));
}

/// Invocation, advertisement and delegation all require the same leaf.
#[test]
fn caller_invocation_advertisement_and_delegation_require_the_same_key() {
    // The questions, in the column order of the table below.
    const COLUMNS: [&str; 5] = [
        // `allows_action(core_goal, set)`: the call gate.
        "call",
        // `advertises_action(core_goal, set)`: `tools/list`.
        "advertise",
        // `covers_command(core_goal, Some(set))`: delegation of a leaf.
        "delegate a leaf",
        // `covers_command(core_search_memories, None)`: delegation of a
        // flat tool.
        "delegate a flat tool",
        // `allows_group_advertisement(core_goal)`: the dispatcher is
        // listed at all.
        "group",
    ];
    let goal = tool(protocol_tool::CORE_GOAL);
    let set = action("set");
    let search = tool(protocol_tool::CORE_SEARCH_MEMORIES);

    let table = [
        (
            "leaf",
            palette(&[protocol_action::CORE_GOAL_SET]),
            [true, true, true, false, true],
        ),
        (
            "bare dispatcher",
            palette(&[protocol_tool::CORE_GOAL]),
            [false; 5],
        ),
        (
            "flat tool",
            palette(&[protocol_tool::CORE_SEARCH_MEMORIES]),
            [false, false, false, true, false],
        ),
        (
            "resource key",
            palette(&[protocol_resource::MEMORY]),
            [false; 5],
        ),
        ("empty", palette(&[]), [false; 5]),
        ("all", ToolScope::All, [true; 5]),
    ];
    for (name, scope, expected) in &table {
        let actual = [
            scope.allows_action(&goal, &set),
            scope.advertises_action(&goal, &set),
            scope.covers_command(&goal, Some(&set)),
            scope.covers_command(&search, None),
            scope.allows_group_advertisement(&goal),
        ];
        for ((column, actual), expected) in COLUMNS.iter().zip(actual).zip(expected) {
            assert_eq!(actual, *expected, "{name}: {column}");
        }
    }
}

/// A resource named like a tool is still a resource: `resource:core_goal`
/// holds neither the tool `core_goal`, nor one of its leaves, nor a
/// dispatcher called `resource`.
#[test]
fn a_resource_key_is_never_a_tool_or_a_leaf() {
    let scope = palette(&["resource:core_goal"]);

    assert!(!scope.allows_group_advertisement(&tool(protocol_tool::CORE_GOAL)));
    assert!(!scope.allows(&key(protocol_tool::CORE_GOAL)));
    assert!(!scope.allows_group_advertisement(&tool("resource")));
    assert!(!scope.allows_action(&tool("resource"), &action("core_goal")));
    assert!(!scope.covers_command(&tool("resource"), Some(&action("core_goal"))));
}

/// An independent string model of exact caller keys, used by
/// [`typed_matching_equals_the_string_matchers`].
mod string_matchers {
    pub(super) fn allows(palette: &[&str], name: &str) -> bool {
        palette.contains(&name)
    }

    pub(super) fn allows_action(palette: &[&str], tool: &str, action: &str) -> bool {
        allows(palette, &format!("{tool}:{action}"))
    }

    pub(super) fn allows_group_advertisement(palette: &[&str], tool: &str) -> bool {
        let action_prefix = format!("{tool}:");
        palette
            .iter()
            .any(|entry| entry.starts_with(&action_prefix))
    }

    pub(super) fn allows_tool_advertisement(
        palette: &[&str],
        tool: &str,
        has_actions: bool,
    ) -> bool {
        if has_actions {
            allows_group_advertisement(palette, tool)
        } else {
            allows(palette, tool)
        }
    }

    /// `scope_permits_action`, the listing predicate.
    pub(super) fn advertises_action(palette: &[&str], tool: &str, action: &str) -> bool {
        allows_action(palette, tool, action)
    }

    /// `DelegatedAuthorityService::validate_scopes`' closure.
    pub(super) fn covers_command(palette: &[&str], tool: &str, action: Option<&str>) -> bool {
        match action {
            Some(action) => allows_action(palette, tool, action),
            None => allows(palette, tool),
        }
    }

    pub(super) fn intersect<'a>(a: &[&'a str], b: &[&str]) -> Vec<&'a str> {
        a.iter().copied().filter(|id| b.contains(id)).collect()
    }
}

/// Every palette over a vocabulary of canonical keys, asked every
/// question both ways: the typed answer equals the string answer. The
/// vocabulary mixes dispatcher, flat and resource spellings, including a
/// resource named like a dispatcher and a flat tool named `resource`.
/// Dispatcher queries leave out the name `resource`: it is the one name
/// whose leaf would spell a resource key, and the registry refuses a
/// dispatcher with it.
#[test]
fn typed_matching_equals_the_string_matchers() {
    const VOCABULARY: [&str; 11] = [
        "core_goal",
        "core_goal:set",
        "core_goal:pause",
        "other:set",
        "core_search_memories",
        "core_search_memories:unknown",
        "flat",
        "flat:unknown",
        "resource",
        "resource:memory",
        "resource:core_goal",
    ];
    const DISPATCHERS: [&str; 3] = ["core_goal", "other", "flat"];
    const ACTIONS: [&str; 3] = ["set", "pause", "unknown"];
    const FLAT: [&str; 4] = ["core_search_memories", "flat", "resource", "core_goal"];

    let from_mask = |mask: u32| -> Vec<&str> {
        VOCABULARY
            .iter()
            .enumerate()
            .filter(|(index, _)| mask & (1 << index) != 0)
            .map(|(_, id)| *id)
            .collect()
    };
    let typed = |ids: &[&str]| palette(ids);

    for mask in 0..(1u32 << VOCABULARY.len()) {
        let strings = from_mask(mask);
        let scope = typed(&strings);

        for name in VOCABULARY {
            assert_eq!(
                scope.allows(&key(name)),
                string_matchers::allows(&strings, name),
                "allows {name} in {strings:?}"
            );
        }
        for dispatcher in DISPATCHERS {
            let name = tool(dispatcher);
            assert_eq!(
                scope.allows_group_advertisement(&name),
                string_matchers::allows_group_advertisement(&strings, dispatcher),
                "group {dispatcher} in {strings:?}"
            );
            for has_actions in [true, false] {
                assert_eq!(
                    scope.allows_tool_advertisement(&name, has_actions),
                    string_matchers::allows_tool_advertisement(&strings, dispatcher, has_actions),
                    "tool advertisement {dispatcher} ({has_actions}) in {strings:?}"
                );
            }
            for leaf in ACTIONS {
                let act = action(leaf);
                assert_eq!(
                    scope.allows_action(&name, &act),
                    string_matchers::allows_action(&strings, dispatcher, leaf),
                    "call {dispatcher}:{leaf} in {strings:?}"
                );
                assert_eq!(
                    scope.advertises_action(&name, &act),
                    string_matchers::advertises_action(&strings, dispatcher, leaf),
                    "advertise {dispatcher}:{leaf} in {strings:?}"
                );
                assert_eq!(
                    scope.covers_command(&name, Some(&act)),
                    string_matchers::covers_command(&strings, dispatcher, Some(leaf)),
                    "delegate {dispatcher}:{leaf} in {strings:?}"
                );
            }
        }
        for flat in FLAT {
            assert_eq!(
                scope.covers_command(&tool(flat), None),
                string_matchers::covers_command(&strings, flat, None),
                "delegate {flat} in {strings:?}"
            );
        }
    }
}

/// `intersect` over every pair of palettes drawn from six keys keeps the
/// entries, and their order, that the string version kept.
#[test]
fn typed_intersect_equals_the_string_intersect() {
    const VOCABULARY: [&str; 6] = [
        "core_goal",
        "core_goal:set",
        "flat",
        "resource:memory",
        "other:set",
        "resource",
    ];
    let from_mask = |mask: u32| -> Vec<&str> {
        VOCABULARY
            .iter()
            .enumerate()
            .filter(|(index, _)| mask & (1 << index) != 0)
            .map(|(_, id)| *id)
            .collect()
    };
    for left in 0..(1u32 << VOCABULARY.len()) {
        for right in 0..(1u32 << VOCABULARY.len()) {
            let (left, right) = (from_mask(left), from_mask(right));
            assert_eq!(
                palette(&left).intersect(&palette(&right)),
                palette(&string_matchers::intersect(&left, &right)),
                "{left:?} and {right:?}"
            );
        }
    }
}

/// A request name that is no key is held by no palette, as no string in
/// a canonical palette equals it; `All` still allows it, at the gate.
#[test]
fn a_name_that_is_no_key_is_in_no_palette() {
    for text in [
        "",
        ":",
        "a:b:c",
        "a b",
        "core_goal:",
        ":set",
        "resource:",
        "a/b",
    ] {
        assert!(ScopeKey::parse(text).is_err(), "{text:?}");
        assert!(
            !string_matchers::allows(&["core_goal", "core_goal:set", "resource:memory"], text),
            "{text:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn expired_identity_terminates_at_deadline_but_non_expired_keeps_flowing() {
    let config = RevalidationConfig {
        max_stream_lifetime: Duration::from_mins(1),
    };
    let now = SystemTime::now();
    let (expired_sender, expired_receiver) = mpsc::unbounded_channel();
    let (live_sender, live_receiver) = mpsc::unbounded_channel();
    let mut expired_stream = revalidate_stream(
        receiver_stream(expired_receiver),
        Some(now + Duration::from_secs(10)),
        config,
    );
    let mut live_stream = revalidate_stream(
        receiver_stream(live_receiver),
        Some(now + Duration::from_mins(1)),
        config,
    );

    expired_sender.send(1).expect("receiver is alive");
    live_sender.send(10).expect("receiver is alive");
    assert_eq!(expired_stream.next().await, Some(1));
    assert_eq!(live_stream.next().await, Some(10));

    time::advance(Duration::from_secs(10)).await;
    live_sender.send(11).expect("receiver is alive");

    assert_eq!(expired_stream.next().await, None);
    assert_eq!(live_stream.next().await, Some(11));
}

#[tokio::test(start_paused = true)]
async fn max_lifetime_terminates_otherwise_valid_stream() {
    let config = RevalidationConfig {
        max_stream_lifetime: Duration::from_secs(10),
    };
    let (_sender, receiver) = mpsc::unbounded_channel::<u8>();
    let mut stream = revalidate_stream(receiver_stream(receiver), None, config);

    time::advance(Duration::from_secs(10)).await;

    assert_eq!(stream.next().await, None);
}

#[tokio::test(start_paused = true)]
async fn none_expiry_runs_until_max_lifetime() {
    let config = RevalidationConfig {
        max_stream_lifetime: Duration::from_secs(30),
    };
    let (sender, receiver) = mpsc::unbounded_channel();
    let mut stream = revalidate_stream(receiver_stream(receiver), None, config);

    time::advance(Duration::from_secs(20)).await;
    sender.send(1).expect("receiver is alive");
    assert_eq!(stream.next().await, Some(1));

    time::advance(Duration::from_secs(10)).await;
    assert_eq!(stream.next().await, None);
}

#[tokio::test(start_paused = true)]
async fn stream_closes_at_the_earliest_deadline() {
    let config = RevalidationConfig {
        max_stream_lifetime: Duration::from_secs(10),
    };
    for (expiry, cutoff) in [(None, 10), (Some(2), 2), (Some(20), 10)] {
        let (sender, receiver) = mpsc::unbounded_channel();
        let expiry = expiry.map(|secs| SystemTime::now() + Duration::from_secs(secs));
        let mut stream = revalidate_stream(receiver_stream(receiver), expiry, config);

        sender.send(1).expect("receiver is alive");
        sender.send(2).expect("receiver is alive");
        assert_eq!(stream.next().await, Some(1));
        time::advance(Duration::from_secs(cutoff)).await;
        assert_eq!(stream.next().await, Some(2));
        let mut cx = Context::from_waker(futures_util::task::noop_waker_ref());
        assert_eq!(stream.as_mut().poll_next(&mut cx), Poll::Ready(None));
        assert_eq!(stream.as_mut().poll_next(&mut cx), Poll::Ready(None));
    }
}

#[tokio::test(start_paused = true)]
async fn closing_stream_delivers_exactly_the_ready_frame_budget() {
    let mut stream = revalidate_stream(
        futures_util::stream::repeat(1),
        None,
        RevalidationConfig {
            max_stream_lifetime: Duration::from_secs(1),
        },
    );
    time::advance(Duration::from_secs(1)).await;

    for _ in 0..FINAL_READY_FRAMES {
        assert_eq!(stream.next().await, Some(1));
    }
    assert_eq!(stream.next().await, None);
}

#[tokio::test(start_paused = true)]
async fn closing_stream_ends_on_a_pending_source_poll() {
    let polled = Arc::new(AtomicBool::new(false));
    let source = futures_util::stream::poll_fn({
        let polled = Arc::clone(&polled);
        move |_| {
            polled.store(true, Ordering::Relaxed);
            Poll::<Option<u8>>::Pending
        }
    });
    let mut stream = revalidate_stream(
        source,
        None,
        RevalidationConfig {
            max_stream_lifetime: Duration::from_secs(1),
        },
    );
    time::advance(Duration::from_secs(1)).await;

    let mut cx = Context::from_waker(futures_util::task::noop_waker_ref());
    assert_eq!(stream.as_mut().poll_next(&mut cx), Poll::Ready(None));
    assert!(polled.load(Ordering::Relaxed));
}

#[tokio::test(start_paused = true)]
async fn stream_delivers_the_item_from_a_poll_that_reaches_the_deadline() {
    let lifetime = Duration::from_secs(1);
    let deadline = Instant::now() + lifetime;
    let source = futures_util::stream::poll_fn(move |cx| {
        // The first poll of advance moves the paused clock, then yields.
        let mut advance = std::pin::pin!(time::advance(lifetime));
        assert_eq!(advance.as_mut().poll(cx), Poll::Pending);
        assert_eq!(Instant::now(), deadline);
        Poll::Ready(Some(1))
    });
    let mut stream = revalidate_stream(
        source,
        None,
        RevalidationConfig {
            max_stream_lifetime: lifetime,
        },
    );

    assert_eq!(stream.next().await, Some(1));
}

#[test]
fn bound_publication_extensions_merge_and_never_overwrite() {
    let ctx = AuthzContext::for_subject(UserId::new(uuid::Uuid::now_v7()), AuthPath::HostBearer);
    assert!(ctx.publication_extensions().is_empty());

    let ctx = ctx
        .with_publication_extensions(
            PublicationExtensions::new()
                .with("workflowid", "wf-1")
                .expect("a workflow id is a legal attribute"),
        )
        .expect("the first binding takes");
    let ctx = ctx
        .with_publication_extensions(
            PublicationExtensions::new()
                .with("runid", "run-3")
                .expect("a run id is a legal attribute"),
        )
        .expect("a second binding merges");
    assert_eq!(
        ctx.publication_extensions()
            .iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        vec!["runid", "workflowid"]
    );

    let err = ctx
        .clone()
        .with_publication_extensions(
            PublicationExtensions::new()
                .with("runid", "run-4")
                .expect("bind"),
        )
        .expect_err("nothing may overwrite a bound attribute");
    assert!(matches!(
        err,
        PublicationExtensionsError::DuplicateName { .. }
    ));

    // Narrowing carries them; the identity handed to a revalidating
    // stream does not — they are run context, not identity material.
    let narrowed = ctx
        .clone()
        .narrowed_to_owner(OwnerId::from(ctx.identity.subject))
        .expect("a subject may narrow to itself");
    assert_eq!(narrowed.publication_extensions().len(), 2);
}

#[tokio::test]
async fn goal_principal_is_only_direct_unconfined_bearer() {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let direct = authenticate(
        &VerifiedAuthenticator {
            context: AuthzContext::for_subject(subject, AuthPath::HostBearer),
        },
        &Credentials::Bearer("verified".into()),
    )
    .await
    .expect("direct bearer");
    assert!(
        direct
            .owner_scope()
            .expect("sealed")
            .goal_principal()
            .is_some()
    );
    assert!(
        direct
            .clone()
            .narrowed_to_owner(OwnerId::from(subject))
            .expect("narrow")
            .owner_scope()
            .expect("sealed")
            .goal_principal()
            .is_none()
    );
    let authority = SystemAuthority::issue().0;
    let system = AuthzContext::for_system(
        &authority,
        OwnerRoles::for_subject(subject, []).expect("roles"),
    );
    assert!(
        system
            .owner_scope()
            .expect("sealed")
            .goal_principal()
            .is_none()
    );
    let insecure = AuthzContext::for_insecure_single_owner(&authority, OwnerId::from(subject));
    assert!(
        insecure
            .owner_scope()
            .expect("sealed")
            .goal_principal()
            .is_none()
    );
}

/// Bind `context` to `owner` through `port`: the context a registered
/// owner's binding gives, and none for an unregistered owner's.
async fn registered(
    context: &AuthzContext,
    port: &dyn OwnerAccessPort,
    owner: OwnerId,
) -> Option<AuthzContext> {
    match context.bind_forwarded_owner(port, owner).await {
        Ok(ForwardedBinding::Registered(context)) => Some(context),
        Ok(ForwardedBinding::Unregistered(_)) | Err(_) => None,
    }
}

/// `Proxiima.Goals.changeFactRead`: a certified read of another store's
/// goal-change Fact counts as read, so the write goes ahead, and is not kept
/// as a read pin; another memory read beside it is kept.
#[test]
fn another_stores_goal_change_read_is_read_but_not_kept() {
    let change = crate::MemoryId::new(crate::new_memory_uuid(1));
    let other = crate::MemoryId::new(crate::new_memory_uuid(1));
    let reads =
        crate::ReadSet::new([change, other].map(|memory| crate::ReadPin::OtherStore { memory }))
            .expect("two reads");
    let bound = BoundReadSet {
        reads,
        policy: ReadSetPolicy::Strict,
        reader: None,
        other_store: vec![
            crate::storage_ports::other_stores::ReadOrigin::goal_change_for_tests(
                change.into_inner(),
            ),
            crate::storage_ports::other_stores::ReadOrigin::for_tests(
                other.into_inner(),
                crate::verbs::query::EntityKind::Fact,
            ),
        ],
    };
    assert_eq!(bound.other_store_reads(), Ok(vec![other.into_inner()]));
}
