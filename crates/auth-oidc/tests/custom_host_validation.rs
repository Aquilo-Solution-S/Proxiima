//! Custom-host compile/example coverage for the validation-only API.
//!
//! Proves a custom host can validate two OIDC audiences, branch
//! on which one accepted the token, resolve roles itself, and construct
//! `AuthzContext::server_resolved(...).with_tool_scope(...)` — all built on
//! `OidcTokenValidator`/`ValidatedOidcClaims`, with no
//! `OidcAuthConfig { owner, .. }` anywhere in this file (that field no
//! longer exists on `OidcAuthConfig`; this file compiling is part of the
//! proof).
//!
//! Stock authenticators retain the verified claim map on the authenticated
//! context, so a host or Spiice reads application claims without bearer access.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::KeySize;
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::DecodingKey;
use proxiima_auth_oidc::{
    AllowedSubjects, OidcAuthConfig, OidcAuthenticator, OidcBinding, OidcBindingSet, OidcClaimMap,
    OidcRoleShape, OidcRoleShaper, OidcTokenValidator, StaticJwksResolver, ValidatedOidcToken,
};
use proxiima_core::{
    AccessError, ActionName, AuthError, AuthPath, AuthProvenance, Authenticator, AuthzContext,
    Credentials, GroupId, MemoryKind, OwnerAccessPort, OwnerId, OwnerRoles, Role, ScopeKey,
    ToolName, ToolScope, UserId, WriterAttribution,
};
use serde::Serialize;
use uuid::Uuid;

const ISSUER: &str = "https://issuer.example";
const AGENT_AUD: &str = "centauri-agent";
const OWNER_AUD: &str = "centauri-owner";
const KID: &str = "k1";

fn key(text: &str) -> ScopeKey {
    ScopeKey::parse(text).expect("a scope key")
}

/// The call gate's question, asked in the spelling the tests read best.
fn allows_leaf(scope: &ToolScope, tool: &str, action: &str) -> bool {
    scope.allows_action(
        &ToolName::parse(tool).expect("a tool name"),
        &ActionName::parse(action).expect("an action name"),
    )
}

struct TestKeys {
    signing: RsaKeyPair,
    decoding: DecodingKey,
}

#[derive(Debug, Serialize)]
struct TestClaims {
    sub: String,
    iss: String,
    aud: String,
    exp: u64,
}

fn test_keys() -> TestKeys {
    let signing = RsaKeyPair::generate(KeySize::Rsa2048).expect("generate test RSA key");
    let decoding = DecodingKey::from_rsa_der(signing.public_key().as_ref());
    TestKeys { signing, decoding }
}

fn token(keys: &TestKeys, issuer: &str, audience: &str, sub: &str, exp: u64) -> String {
    let claims = TestClaims {
        sub: sub.to_owned(),
        iss: issuer.to_owned(),
        aud: audience.to_owned(),
        exp,
    };
    signed_claims(keys, &claims, "JWT")
}

fn signed_claims(keys: &TestKeys, claims: &impl Serialize, typ: &str) -> String {
    let header = serde_json::json!({"alg": "RS256", "kid": KID, "typ": typ});
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).expect("serialize header")),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).expect("serialize claims"))
    );
    let mut signature = vec![0; keys.signing.public_modulus_len()];
    keys.signing
        .sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            signing_input.as_bytes(),
            &mut signature,
        )
        .expect("sign jwt");
    format!("{}.{}", signing_input, URL_SAFE_NO_PAD.encode(signature))
}

fn future_exp() -> u64 {
    jsonwebtoken::get_current_timestamp() + 3_600
}

/// Static in-memory `OwnerAccessPort`: the custom host's own role
/// resolution, unrelated to the Postgres adapter under
/// `proxiima_storage_pg`.
struct StaticOwnerAccess {
    group: GroupId,
}

#[async_trait]
impl OwnerAccessPort for StaticOwnerAccess {
    async fn resolve_roles_for_subject(&self, subject: UserId) -> Result<OwnerRoles, AccessError> {
        OwnerRoles::for_subject(subject, [(OwnerId::from(self.group), Role::editor())])
    }
}

/// A minimal Centauri-style host authenticator: two `OidcTokenValidator`s
/// sharing one JWKS resolver, branching on which one accepts the token,
/// resolving roles through its own `OwnerAccessPort`, and narrowing the
/// agent's tool scope. Built entirely on the validation-only API — no
/// `OidcAuthConfig { owner, .. }` anywhere.
struct TwoAudienceHost {
    agent_validator: OidcTokenValidator,
    owner_validator: OidcTokenValidator,
    owner_access: Arc<dyn OwnerAccessPort>,
}

impl TwoAudienceHost {
    fn new(
        keys: Arc<dyn proxiima_auth_oidc::KeyResolver>,
        owner_access: Arc<dyn OwnerAccessPort>,
    ) -> Self {
        let agent_config = OidcAuthConfig {
            issuer: ISSUER.to_owned(),
            jwks_uri: None,
            audience: AGENT_AUD.to_owned(),
            allowed_subjects: AllowedSubjects::Everyone,
            leeway_secs: 0,
        };
        let owner_config = OidcAuthConfig {
            issuer: ISSUER.to_owned(),
            jwks_uri: None,
            audience: OWNER_AUD.to_owned(),
            allowed_subjects: AllowedSubjects::Everyone,
            leeway_secs: 0,
        };
        Self {
            agent_validator: OidcTokenValidator::new(agent_config, keys.clone())
                .expect("valid agent oidc config"),
            owner_validator: OidcTokenValidator::new(owner_config, keys)
                .expect("valid owner oidc config"),
            owner_access,
        }
    }

    async fn authenticate(&self, token: &str) -> Result<AuthzContext, AuthError> {
        if let Ok(claims) = self.agent_validator.validate(token).await {
            let subject = UserId::of_login(&claims.issuer, &claims.subject);
            let roles = self
                .owner_access
                .resolve_roles_for_subject(subject)
                .await
                .map_err(|_| AuthError::InvalidCredentials)?;
            return Ok(AuthzContext::server_resolved(roles, AuthPath::HostBearer)
                .with_expires_at(Some(claims.expires_at))
                .with_tool_scope(ToolScope::Palette(vec![key("core_goal:set")])));
        }
        if let Ok(claims) = self.owner_validator.validate(token).await {
            let subject = UserId::of_login(&claims.issuer, &claims.subject);
            return Ok(AuthzContext::for_subject(subject, AuthPath::HostBearer)
                .with_expires_at(Some(claims.expires_at))
                .with_tool_scope(ToolScope::All));
        }
        Err(AuthError::InvalidCredentials)
    }
}

fn resolver(decoding: DecodingKey) -> Arc<dyn proxiima_auth_oidc::KeyResolver> {
    Arc::new(StaticJwksResolver::new(HashMap::from([(
        KID.to_owned(),
        Arc::new(decoding),
    )])))
}

#[tokio::test]
async fn agent_audience_resolves_narrowed_tool_scope() {
    let keys = test_keys();
    let group = GroupId::new(Uuid::now_v7());
    let host = TwoAudienceHost::new(
        resolver(keys.decoding.clone()),
        Arc::new(StaticOwnerAccess { group }),
    );
    let token = token(&keys, ISSUER, AGENT_AUD, "agent-service-user", future_exp());

    let ctx = host
        .authenticate(&token)
        .await
        .expect("agent authenticates");

    assert_eq!(ctx.auth_path(), AuthProvenance::HostBearer);
    assert!(ctx.may_write(
        &OwnerId::from(group),
        proxiima_core::MemoryKind::Perspective
    ));
    assert!(allows_leaf(ctx.tool_scope(), "core_goal", "set"));
    assert!(!ctx.tool_scope().allows(&key("core_membership")));
    assert!(!allows_leaf(
        ctx.tool_scope(),
        "core_transfer",
        "transfer_to_owner"
    ));
}

#[tokio::test]
async fn owner_audience_resolves_full_tool_scope() {
    let keys = test_keys();
    let group = GroupId::new(Uuid::now_v7());
    let host = TwoAudienceHost::new(
        resolver(keys.decoding.clone()),
        Arc::new(StaticOwnerAccess { group }),
    );
    let token = token(&keys, ISSUER, OWNER_AUD, "heinrich", future_exp());

    let ctx = host
        .authenticate(&token)
        .await
        .expect("owner authenticates");

    assert_eq!(ctx.tool_scope(), &ToolScope::All);
}

#[tokio::test]
async fn unknown_audience_is_rejected_by_both_validators() {
    let keys = test_keys();
    let group = GroupId::new(Uuid::now_v7());
    let host = TwoAudienceHost::new(
        resolver(keys.decoding.clone()),
        Arc::new(StaticOwnerAccess { group }),
    );
    let token = token(&keys, ISSUER, "some-other-api", "anyone", future_exp());

    let err = host
        .authenticate(&token)
        .await
        .expect_err("neither validator accepts an unknown audience");
    assert_eq!(err, AuthError::InvalidCredentials);
}

// ------------------------------------- trusted model provenance at the edge

const RUNNER_SUB: &str = "agent-service-user";
const RUNNER_MODEL: &str = "acme/runner-v3";

/// A host that runs configured agents: the stock authenticator says who a
/// login is, and the host adds which of its runners that login is. Nothing on
/// the wire decides it. A runner has no space it starts in: it names one.
struct RunnerHost(OidcAuthenticator);

#[async_trait]
impl Authenticator for RunnerHost {
    async fn authenticate(&self, creds: &Credentials) -> Result<AuthzContext, AuthError> {
        let context = self.0.authenticate(creds).await?;
        if context.subject() != UserId::of_login(ISSUER, RUNNER_SUB) {
            return Ok(context);
        }
        context
            .with_trusted_model_id(RUNNER_MODEL)
            .map(AuthzContext::without_default_owner)
            .map_err(|_| AuthError::InvalidCredentials)
    }
}

/// The runner a host names reaches the engine bound to the `AuthzContext`, the
/// value spiices read through `ctx.caller()`, and another login gets none.
#[tokio::test]
async fn a_host_names_the_runner_a_login_is() {
    let keys = test_keys();
    let group = GroupId::new(Uuid::now_v7());
    let config = OidcAuthConfig {
        issuer: ISSUER.to_owned(),
        jwks_uri: None,
        audience: AGENT_AUD.to_owned(),
        allowed_subjects: AllowedSubjects::Everyone,
        leeway_secs: 0,
    };
    let access = Arc::new(StaticOwnerAccess { group });
    let host = RunnerHost(
        OidcAuthenticator::new(config, resolver(keys.decoding.clone()), access)
            .expect("valid oidc config"),
    );
    for (login, model) in [(RUNNER_SUB, Some(RUNNER_MODEL)), ("heinrich", None)] {
        let token = token(&keys, ISSUER, AGENT_AUD, login, future_exp());
        let ctx = host
            .authenticate(&Credentials::Bearer(token))
            .await
            .expect("the login authenticates");
        assert_eq!(ctx.trusted_model_id(), model, "{login}");
        let person = UserId::of_login(ISSUER, login);
        assert_eq!(ctx.subject(), person);
        assert_eq!(
            ctx.default_owner(),
            model.is_none().then_some(OwnerId::from(person)),
            "{login}"
        );
        // Owner narrowing is the last thing the edge does before dispatch.
        let narrowed = ctx
            .narrowed_to_owner(OwnerId::from(group))
            .expect("editor narrows to the group owner");
        assert_eq!(narrowed.trusted_model_id(), model, "{login}");
    }
}

/// A custom host that shapes its own context binds no model identity unless
/// it says so — `TwoAudienceHost` above never calls
/// `with_trusted_model_id`, so neither of its audiences certifies a model.
#[tokio::test]
async fn a_custom_host_that_binds_nothing_certifies_nothing() {
    let keys = test_keys();
    let group = GroupId::new(Uuid::now_v7());
    let host = TwoAudienceHost::new(
        resolver(keys.decoding.clone()),
        Arc::new(StaticOwnerAccess { group }),
    );

    for audience in [AGENT_AUD, OWNER_AUD] {
        let token = token(&keys, ISSUER, audience, "anyone", future_exp());
        let ctx = host.authenticate(&token).await.expect("authenticates");
        assert_eq!(ctx.trusted_model_id(), None, "audience {audience}");
    }
}

const FORWARDING_AUDIENCE: &str = "proxiima-forwarded";
const FORWARDING_SUBJECT: &str = "forwarder-subject";
const ORDINARY_SUBJECT: &str = "ordinary-subject";
const UNAVAILABLE_POLICY_SUBJECT: &str = "unavailable-policy-subject";

fn forwarding_subject() -> UserId {
    UserId::of_login(ISSUER, FORWARDING_SUBJECT)
}

fn ordinary_subject() -> UserId {
    UserId::of_login(ISSUER, ORDINARY_SUBJECT)
}

fn unavailable_policy_subject() -> UserId {
    UserId::of_login(ISSUER, UNAVAILABLE_POLICY_SUBJECT)
}

#[derive(Debug)]
struct ForwardingOwnerAccess;

#[async_trait]
impl OwnerAccessPort for ForwardingOwnerAccess {
    fn is_forwarder(&self, subject: UserId) -> Result<bool, AccessError> {
        if subject == unavailable_policy_subject() {
            return Err(AccessError::Resolution("policy unavailable".to_owned()));
        }
        Ok(subject == forwarding_subject())
    }

    async fn resolve_roles_for_subject(&self, subject: UserId) -> Result<OwnerRoles, AccessError> {
        assert_ne!(
            subject,
            forwarding_subject(),
            "forwarding does not enumerate roles"
        );
        assert_ne!(
            subject,
            unavailable_policy_subject(),
            "a failed policy resolves no roles"
        );
        OwnerRoles::for_subject(subject, [])
    }

    async fn resolve_forwarded_owner_role(
        &self,
        _subject: UserId,
        _owner: OwnerId,
    ) -> Result<Option<proxiima_core::access::ForwardedOwner>, AccessError> {
        panic!("the forwarded owner is resolved only after request owner agreement")
    }
}

fn forwarding_config(audience: &str) -> OidcAuthConfig {
    OidcAuthConfig {
        issuer: ISSUER.to_owned(),
        jwks_uri: None,
        audience: audience.to_owned(),
        // The forwarder comes in because the host's policy names it.
        allowed_subjects: AllowedSubjects::Only(
            [ORDINARY_SUBJECT, UNAVAILABLE_POLICY_SUBJECT]
                .map(str::to_owned)
                .into(),
        ),
        leeway_secs: 0,
    }
}

fn forwarding_authenticator(keys: &TestKeys) -> OidcAuthenticator {
    OidcAuthenticator::new(
        forwarding_config(FORWARDING_AUDIENCE),
        resolver(keys.decoding.clone()),
        Arc::new(ForwardingOwnerAccess),
    )
    .expect("forwarding authenticator")
}

fn forwarding_bindings(keys: &TestKeys, shape: OidcRoleShape) -> OidcBindingSet {
    let access: Arc<dyn OwnerAccessPort> = Arc::new(ForwardingOwnerAccess);
    OidcBindingSet::new([
        OidcBinding::with_role_shape(
            forwarding_config(FORWARDING_AUDIENCE),
            resolver(keys.decoding.clone()),
            access.clone(),
            shape,
        )
        .expect("forwarding binding"),
        OidcBinding::new(
            forwarding_config("proxiima-other-audience"),
            resolver(keys.decoding.clone()),
            access,
        )
        .expect("other audience binding"),
    ])
    .expect("forwarding binding set")
}

fn forwarding_authenticators(keys: &TestKeys) -> [(&'static str, Arc<dyn Authenticator>); 2] {
    [
        ("single", Arc::new(forwarding_authenticator(keys))),
        (
            "bindings",
            Arc::new(forwarding_bindings(keys, OidcRoleShape::ServerResolved)),
        ),
    ]
}

fn forwarded_writer() -> WriterAttribution {
    WriterAttribution {
        by: Uuid::from_u128(201),
        via: Some(Uuid::from_u128(202)),
    }
}

fn forwarding_claims(owner: Option<serde_json::Value>) -> serde_json::Value {
    let mut claims = serde_json::json!({
        "iss": ISSUER,
        "aud": FORWARDING_AUDIENCE,
        "sub": FORWARDING_SUBJECT,
        "exp": future_exp(),
        "by": forwarded_writer().by,
        "via": forwarded_writer().via,
        "read": "perspective",
        "goals": "works",
    });
    if let Some(owner) = owner {
        claims["owner"] = owner;
    }
    claims
}

fn ordinary_claims(application: serde_json::Value) -> serde_json::Value {
    let mut claims = forwarding_claims(None);
    claims["sub"] = serde_json::json!(ORDINARY_SUBJECT);
    claims["application"] = application;
    claims
}

#[tokio::test]
async fn stock_authentication_keeps_each_requests_claims_through_owner_narrowing() {
    let keys = test_keys();
    let mut absent = ordinary_claims(serde_json::Value::Null);
    absent.as_object_mut().unwrap().remove("application");
    let requests = [
        ordinary_claims(serde_json::json!({
            "label": "first", "groups": ["one", "two"], "enabled": true, "limit": 3,
        })),
        ordinary_claims(serde_json::json!({"label": "second"})),
        absent,
    ];
    for (path, authenticator) in forwarding_authenticators(&keys) {
        let mut retained = Vec::new();
        for claims in &requests {
            let credentials = Credentials::Bearer(signed_claims(&keys, claims, "JWT"));
            let context = proxiima_core::authenticate(authenticator.as_ref(), &credentials)
                .await
                .expect("an ordinary login authenticates");
            assert_eq!(context.verified_claims(), claims.as_object(), "{path}");
            let narrowed = context
                .narrowed_to_owner(OwnerId::from(ordinary_subject()))
                .expect("the subject may select its own owner");
            assert_eq!(narrowed.verified_claims(), claims.as_object(), "{path}");
            retained.push(narrowed);
        }
        for (context, claims) in retained.iter().zip(&requests) {
            assert_eq!(context.verified_claims(), claims.as_object(), "{path}");
        }
        assert_eq!(
            retained[2].verified_claims().unwrap().get("application"),
            None,
            "a later request does not inherit an earlier application's value: {path}",
        );
    }
}

#[tokio::test]
async fn overlapping_stock_requests_keep_separate_verified_claims() {
    let keys = test_keys();
    for (path, authenticator) in forwarding_authenticators(&keys) {
        let both_authenticated = Arc::new(tokio::sync::Barrier::new(2));
        let request = |claims: serde_json::Value| {
            let credentials = Credentials::Bearer(signed_claims(&keys, &claims, "JWT"));
            let authenticator = authenticator.clone();
            let both_authenticated = both_authenticated.clone();
            async move {
                let context = proxiima_core::authenticate(authenticator.as_ref(), &credentials)
                    .await
                    .expect("an ordinary login authenticates");
                // Both contexts exist before either reads its retained request claims.
                both_authenticated.wait().await;
                assert_eq!(context.verified_claims(), claims.as_object(), "{path}");
            }
        };
        tokio::join!(
            request(ordinary_claims(serde_json::json!({"label": "first"}))),
            request(ordinary_claims(serde_json::json!({"label": "second"}))),
        );
    }
}

#[tokio::test]
async fn forwarded_owner_remains_pending_in_single_and_multiple_bindings() {
    let keys = test_keys();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let claims = forwarding_claims(Some(serde_json::json!(owner)));
    let bearer = Credentials::Bearer(signed_claims(&keys, &claims, "JWT"));
    for (path, authenticator) in forwarding_authenticators(&keys) {
        let context = proxiima_core::authenticate(authenticator.as_ref(), &bearer)
            .await
            .expect("a verified owner claim authenticates");
        assert_eq!(context.verified_claims(), claims.as_object(), "{path}");
        assert_eq!(context.subject(), forwarding_subject(), "{path}");
        assert_eq!(
            context.principal(),
            OwnerId::from(forwarding_subject()),
            "{path}"
        );
        assert_eq!(context.verified_forwarded_owner(), Some(owner), "{path}");
        assert_eq!(
            context.verified_forwarded_reach(),
            Some(proxiima_core::ForwardedReach::WHOLE),
            "{path}"
        );
        assert_eq!(context.writer(), forwarded_writer(), "{path}");
        assert_eq!(
            context.owner_scope().unwrap().writer(),
            forwarded_writer(),
            "{path}"
        );
        assert!(context.expires_at().is_some(), "{path}");
        assert!(
            context.readable_owners(MemoryKind::Fact).is_empty(),
            "{path}"
        );
        assert!(
            context.writable_owners(MemoryKind::Fact).is_empty(),
            "{path}"
        );
        assert!(context.role_for_owner(&owner).is_none(), "{path}");
        assert!(
            context
                .owner_scope()
                .expect("core seals authentication")
                .readable_owners(MemoryKind::Fact)
                .is_empty(),
            "{path}"
        );
    }
}

#[tokio::test]
async fn forwarded_owner_requires_a_plain_uuid_claim() {
    let keys = test_keys();
    let owner = Uuid::now_v7();
    let invalid = [
        None,
        Some(serde_json::Value::Null),
        Some(serde_json::json!(42)),
        Some(serde_json::json!(true)),
        Some(serde_json::json!({"id": owner})),
        Some(serde_json::json!([owner])),
        Some(serde_json::json!("not-an-owner")),
        Some(serde_json::json!(owner.simple().to_string())),
        Some(serde_json::json!(format!("personal:{owner}"))),
        Some(serde_json::json!(owner.urn().to_string())),
    ];
    for (path, authenticator) in forwarding_authenticators(&keys) {
        for owner in &invalid {
            let claims = forwarding_claims(owner.clone());
            let bearer = Credentials::Bearer(signed_claims(&keys, &claims, "JWT"));
            assert_eq!(
                authenticator.authenticate(&bearer).await,
                Err(AuthError::InvalidCredentials),
                "{path}: {owner:?}"
            );
        }
    }
}

/// `owner_kind` says what the owner is, and a word it does not know
/// authenticates nobody.
#[tokio::test]
async fn a_forwarded_owner_is_what_the_token_says() {
    let keys = test_keys();
    let owner = Uuid::now_v7();
    let with_kind = |kind: Option<serde_json::Value>| {
        let mut claims = forwarding_claims(Some(serde_json::json!(owner)));
        if let Some(kind) = kind {
            claims["owner_kind"] = kind;
        }
        Credentials::Bearer(signed_claims(&keys, &claims, "JWT"))
    };
    let context = |owner: proxiima_core::ClaimedOwner| {
        AuthzContext::from_verified_forwarded_owner(
            forwarding_subject(),
            owner,
            proxiima_core::ForwardedReach::WHOLE,
            forwarded_writer(),
        )
    };
    let person = context(UserId::new(owner).into());
    let group = context(GroupId::new(owner).into());
    let unstated = context(OwnerId::new(owner).into());
    assert!(!person.same_forwarding_claim(&group));
    assert!(!person.same_forwarding_claim(&unstated));
    assert!(!group.same_forwarding_claim(&unstated));
    for (path, authenticator) in forwarding_authenticators(&keys) {
        for (kind, claimed) in [
            (Some("person"), &person),
            (Some("group"), &group),
            (None, &unstated),
        ] {
            let got = authenticator
                .authenticate(&with_kind(kind.map(Into::into)))
                .await
                .expect("a signed owner");
            assert!(got.same_forwarding_claim(claimed), "{path}: {kind:?}");
        }
        for kind in [
            serde_json::Value::Null,
            serde_json::json!("Person"),
            serde_json::json!("robot"),
            serde_json::json!(true),
            serde_json::json!(["person"]),
        ] {
            assert_eq!(
                authenticator
                    .authenticate(&with_kind(Some(kind.clone())))
                    .await,
                Err(AuthError::InvalidCredentials),
                "{path}: {kind}"
            );
        }
    }
}

/// `Proxiima.Authentication.forwardedReadLimit` and
/// `Proxiima.Authentication.forwardedGoalLimit`: the read ceiling and the
/// Goal access are required claims, each naming one word; nothing else
/// authenticates.
#[tokio::test]
async fn forwarded_owner_requires_its_reach_claims() {
    use proxiima_core::{AccessCeiling, ForwardedReach, GoalAccess};
    let keys = test_keys();
    let valid = forwarding_claims(Some(serde_json::json!(Uuid::now_v7())));
    let whole = ForwardedReach::WHOLE;
    let reads = [
        ("none", AccessCeiling::None),
        ("fact", AccessCeiling::Fact),
        ("abstraction", AccessCeiling::Abstraction),
        ("perspective", AccessCeiling::Perspective),
    ]
    .map(|(word, read)| ("read", word, ForwardedReach { read, ..whole }));
    let goals = [
        ("none", GoalAccess::None),
        ("reads", GoalAccess::Reads),
        ("works", GoalAccess::Works),
    ]
    .map(|(word, goals)| ("goals", word, ForwardedReach { goals, ..whole }));
    for (path, authenticator) in forwarding_authenticators(&keys) {
        for (claim, word, reach) in reads.into_iter().chain(goals) {
            let mut claims = valid.clone();
            claims[claim] = serde_json::json!(word);
            let context = proxiima_core::authenticate(
                authenticator.as_ref(),
                &Credentials::Bearer(signed_claims(&keys, &claims, "JWT")),
            )
            .await
            .expect("a signed reach");
            assert_eq!(context.verified_forwarded_reach(), Some(reach), "{path}");
        }
        for claim in ["read", "goals"] {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(claim);
            let mut invalid = vec![missing];
            for value in [
                serde_json::Value::Null,
                serde_json::json!(1),
                serde_json::json!("Perspective"),
                serde_json::json!("Works"),
                serde_json::json!("everything"),
                serde_json::json!(["fact"]),
            ] {
                let mut claims = valid.clone();
                claims[claim] = value;
                invalid.push(claims);
            }
            for claims in invalid {
                assert_eq!(
                    authenticator
                        .authenticate(&Credentials::Bearer(signed_claims(&keys, &claims, "JWT")))
                        .await,
                    Err(AuthError::InvalidCredentials),
                    "{path}: {claim}={}",
                    claims[claim]
                );
            }
        }
    }
}

#[tokio::test]
async fn forwarded_writer_requires_by_and_a_present_nullable_via() {
    let keys = test_keys();
    let valid = forwarding_claims(Some(serde_json::json!(Uuid::now_v7())));
    for (path, authenticator) in forwarding_authenticators(&keys) {
        for via in [
            serde_json::Value::Null,
            serde_json::json!(forwarded_writer().via.unwrap()),
        ] {
            let mut claims = valid.clone();
            claims["via"] = via;
            let context = proxiima_core::authenticate(
                authenticator.as_ref(),
                &Credentials::Bearer(signed_claims(&keys, &claims, "JWT")),
            )
            .await
            .expect("a signed direct or session writer");
            let writer = WriterAttribution {
                by: forwarded_writer().by,
                via: if claims["via"].is_null() {
                    None
                } else {
                    forwarded_writer().via
                },
            };
            assert_eq!(context.writer(), writer, "{path}");
            assert_eq!(context.owner_scope().unwrap().writer(), writer, "{path}");
            assert_eq!(
                context.principal(),
                OwnerId::from(forwarding_subject()),
                "{path}"
            );
        }
        let mut invalid = Vec::new();
        for field in ["by", "via"] {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(field);
            invalid.push(missing);
            for value in [
                serde_json::json!(17),
                serde_json::json!(true),
                serde_json::json!([]),
                serde_json::json!({ "id": Uuid::now_v7() }),
                serde_json::json!("not-a-uuid"),
                serde_json::json!(Uuid::now_v7().simple().to_string()),
                serde_json::json!(Uuid::now_v7().urn().to_string()),
            ] {
                let mut claims = valid.clone();
                claims[field] = value;
                invalid.push(claims);
            }
        }
        let mut null_by = valid.clone();
        null_by["by"] = serde_json::Value::Null;
        invalid.push(null_by);
        for claims in invalid {
            assert_eq!(
                authenticator
                    .authenticate(&Credentials::Bearer(signed_claims(&keys, &claims, "JWT")))
                    .await,
                Err(AuthError::InvalidCredentials),
                "{path}: by={}, via={}",
                claims["by"],
                claims["via"]
            );
        }
    }
}

#[tokio::test]
async fn forwarded_owner_claim_is_ignored_for_an_ordinary_subject() {
    let keys = test_keys();
    let claimed_owner = OwnerId::new(Uuid::now_v7());
    let own_space = OwnerId::from(ordinary_subject());
    assert_ne!(claimed_owner, own_space);
    for (path, authenticator) in forwarding_authenticators(&keys) {
        for owner in [
            serde_json::json!(claimed_owner.into_inner()),
            serde_json::Value::Null,
            serde_json::json!(42),
        ] {
            let mut claims = forwarding_claims(Some(owner));
            claims["sub"] = serde_json::json!(ORDINARY_SUBJECT);
            let context = authenticator
                .authenticate(&Credentials::Bearer(signed_claims(&keys, &claims, "JWT")))
                .await
                .expect("an ordinary subject ignores the owner claim");
            assert_eq!(context.subject(), ordinary_subject(), "{path}");
            assert_eq!(context.verified_forwarded_owner(), None, "{path}");
            assert_eq!(context.default_owner(), None, "{path}");
            assert_eq!(
                context.writer(),
                WriterAttribution {
                    by: ordinary_subject().into_inner(),
                    via: None,
                },
                "{path}"
            );
            assert_eq!(
                context.readable_owners(MemoryKind::Fact),
                vec![own_space],
                "{path}"
            );
        }
    }
}

#[tokio::test]
async fn ordinary_writer_ignores_forwarded_attribution_claims() {
    let keys = test_keys();
    for (path, authenticator) in forwarding_authenticators(&keys) {
        for value in [
            serde_json::Value::Null,
            serde_json::json!(42),
            serde_json::json!(Uuid::now_v7()),
        ] {
            let mut claims = forwarding_claims(None);
            claims["sub"] = serde_json::json!(ORDINARY_SUBJECT);
            claims["by"] = value.clone();
            claims["via"] = value;
            let context = proxiima_core::authenticate(
                authenticator.as_ref(),
                &Credentials::Bearer(signed_claims(&keys, &claims, "JWT")),
            )
            .await
            .expect("ordinary claims do not attest a forwarded writer");
            let direct = WriterAttribution {
                by: ordinary_subject().into_inner(),
                via: None,
            };
            assert_eq!(context.writer(), direct, "{path}");
            assert_eq!(context.owner_scope().unwrap().writer(), direct, "{path}");
        }
    }
}

#[tokio::test]
async fn forwarded_owner_policy_failure_refuses_without_resolving_roles() {
    let keys = test_keys();
    let mut claims = forwarding_claims(Some(serde_json::json!(Uuid::now_v7())));
    claims["sub"] = serde_json::json!(UNAVAILABLE_POLICY_SUBJECT);
    let bearer = Credentials::Bearer(signed_claims(&keys, &claims, "JWT"));
    for (path, authenticator) in forwarding_authenticators(&keys) {
        assert_eq!(
            authenticator.authenticate(&bearer).await,
            Err(AuthError::InvalidCredentials),
            "{path}"
        );
    }
}

#[tokio::test]
async fn forwarded_owner_still_requires_valid_token_credentials() {
    let keys = test_keys();
    let other_keys = test_keys();
    let valid = forwarding_claims(Some(serde_json::json!(Uuid::now_v7())));
    for (path, authenticator) in forwarding_authenticators(&keys) {
        for (field, value) in [
            ("iss", serde_json::json!("https://other-issuer.example")),
            ("aud", serde_json::json!("unconfigured-audience")),
            ("sub", serde_json::json!("unlisted-subject")),
            ("exp", serde_json::json!(1)),
            ("nbf", serde_json::json!(future_exp())),
        ] {
            let mut claims = valid.clone();
            claims[field] = value;
            assert_eq!(
                authenticator
                    .authenticate(&Credentials::Bearer(signed_claims(&keys, &claims, "JWT")))
                    .await,
                Err(AuthError::InvalidCredentials),
                "{path}: {field}"
            );
        }
        assert_eq!(
            authenticator
                .authenticate(&Credentials::Bearer(signed_claims(
                    &other_keys,
                    &valid,
                    "JWT"
                )))
                .await,
            Err(AuthError::InvalidCredentials),
            "{path}: wrong signing key"
        );
    }
    let authenticator = forwarding_authenticator(&keys).require_access_token_typ();
    assert_eq!(
        authenticator
            .authenticate(&Credentials::Bearer(signed_claims(&keys, &valid, "JWT")))
            .await,
        Err(AuthError::InvalidCredentials)
    );
    assert!(
        authenticator
            .authenticate(&Credentials::Bearer(signed_claims(&keys, &valid, "at+jwt")))
            .await
            .is_ok()
    );
}

#[derive(Debug, Clone, Copy)]
enum ForwardingShape {
    Preserve,
    Clear,
    Change,
    /// Keeps everything and calls the owner a person, which the token does not.
    CallPerson,
    ChangeWriter,
    /// Keeps the owner, the writer and the roles, and claims the whole reach.
    WidenReach,
    Grant,
}

impl OidcRoleShaper for ForwardingShape {
    fn shape(
        &self,
        context: AuthzContext,
        _token: &ValidatedOidcToken<OidcClaimMap>,
    ) -> Result<AuthzContext, AuthError> {
        let subject = context.subject();
        let owner = context.verified_forwarded_owner().expect("verified owner");
        let context = match self {
            Self::Preserve => {
                context.with_tool_scope(ToolScope::Palette(vec![key("host_forwarded")]))
            }
            Self::Clear => AuthzContext::for_subject(subject, AuthPath::HostBearer),
            Self::Change => AuthzContext::from_verified_forwarded_owner(
                subject,
                OwnerId::from(UserId::new(Uuid::now_v7())),
                proxiima_core::ForwardedReach::WHOLE,
                context.writer(),
            ),
            Self::WidenReach => AuthzContext::from_verified_forwarded_owner(
                subject,
                owner,
                proxiima_core::ForwardedReach::WHOLE,
                context.writer(),
            ),
            Self::CallPerson => AuthzContext::from_verified_forwarded_owner(
                subject,
                owner.as_user(),
                context.verified_forwarded_reach().expect("verified reach"),
                context.writer(),
            ),
            Self::ChangeWriter => context
                .with_attested_writer(WriterAttribution {
                    by: Uuid::now_v7(),
                    via: None,
                })
                .expect("pending binding"),
            Self::Grant => AuthzContext::for_subject_with_role(
                subject,
                [(owner, Role::editor())],
                AuthPath::HostBearer,
            ),
        };
        context
            .with_publication_extensions(
                proxiima_core::publication::PublicationExtensions::new()
                    .with("forwarding", "verified")
                    .expect("valid publication extension"),
            )
            .map_err(|_| AuthError::InvalidCredentials)
    }
}

#[tokio::test]
async fn forwarded_owner_host_shaping_preserves_the_pending_binding() {
    let keys = test_keys();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let bearer = Credentials::Bearer(signed_claims(
        &keys,
        &forwarding_claims(Some(serde_json::json!(owner))),
        "JWT",
    ));
    let bindings = forwarding_bindings(
        &keys,
        OidcRoleShape::Host(Arc::new(ForwardingShape::Preserve)),
    );
    let context = bindings
        .authenticate(&bearer)
        .await
        .expect("narrowing shape");
    assert_eq!(context.verified_forwarded_owner(), Some(owner));
    assert_eq!(context.subject(), forwarding_subject());
    assert_eq!(context.writer(), forwarded_writer());
    assert_eq!(
        context.publication_extensions().get("forwarding"),
        Some(&proxiima_core::publication::ExtensionValue::from(
            "verified"
        ))
    );
    assert!(
        context.expires_at().is_some(),
        "expiry is clamped to the token"
    );
    assert!(context.tool_scope().allows(&key("host_forwarded")));
    assert!(!context.tool_scope().allows(&key("other_tool")));
    assert!(context.readable_owners(MemoryKind::Fact).is_empty());
    for shape in [
        ForwardingShape::Clear,
        ForwardingShape::Change,
        ForwardingShape::CallPerson,
        ForwardingShape::ChangeWriter,
        ForwardingShape::Grant,
    ] {
        let bindings = forwarding_bindings(&keys, OidcRoleShape::Host(Arc::new(shape)));
        assert_eq!(
            bindings.authenticate(&bearer).await,
            Err(AuthError::InvalidCredentials),
            "{shape:?}"
        );
    }
    // A shape that changes only the claimed reach widens it, and is refused.
    let mut narrow = forwarding_claims(Some(serde_json::json!(owner)));
    narrow["goals"] = serde_json::json!("none");
    let narrow = Credentials::Bearer(signed_claims(&keys, &narrow, "JWT"));
    let kept = forwarding_bindings(
        &keys,
        OidcRoleShape::Host(Arc::new(ForwardingShape::Preserve)),
    )
    .authenticate(&narrow)
    .await
    .expect("narrowing shape");
    assert_eq!(
        kept.verified_forwarded_reach().map(|reach| reach.goals),
        Some(proxiima_core::GoalAccess::None)
    );
    assert_eq!(
        forwarding_bindings(
            &keys,
            OidcRoleShape::Host(Arc::new(ForwardingShape::WidenReach)),
        )
        .authenticate(&narrow)
        .await,
        Err(AuthError::InvalidCredentials)
    );
    let bindings = forwarding_bindings(
        &keys,
        OidcRoleShape::ServerResolvedWithToolScope(ToolScope::Palette(vec![key("host_forwarded")])),
    );
    let context = bindings
        .authenticate(&bearer)
        .await
        .expect("static scope shape");
    assert_eq!(context.verified_forwarded_owner(), Some(owner));
    assert!(context.tool_scope().allows(&key("host_forwarded")));
    assert!(!context.tool_scope().allows(&key("other_tool")));
}
