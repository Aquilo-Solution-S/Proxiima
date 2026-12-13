use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::KeySize;
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::DecodingKey;
use proxiima_core::{AccessError, AuthProvenance, GroupId, OwnerId, OwnerRoles, Role, UserId};
use serde::Serialize;
use uuid::Uuid;

use super::*;
use crate::keys::http_tests::{TEST_JWK_E, TEST_JWK_N, spawn_discovery_idp, spawn_mock_idp};
use crate::keys::{HttpJwksResolver, StaticJwksResolver, UnreachableKeys};

const ISSUER: &str = "https://issuer.example";
const AUDIENCE: &str = "proxiima-api";
const KID: &str = "k1";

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

fn token(keys: &TestKeys, kid: &str, issuer: &str, audience: &str, sub: &str, exp: u64) -> String {
    token_with_typ(keys, kid, issuer, audience, sub, exp, Some("JWT"))
}

fn token_with_typ(
    keys: &TestKeys,
    kid: &str,
    issuer: &str,
    audience: &str,
    sub: &str,
    exp: u64,
    typ: Option<&str>,
) -> String {
    let mut header = serde_json::json!({"alg": "RS256", "kid": kid});
    if let Some(typ) = typ {
        header["typ"] = serde_json::Value::String(typ.to_owned());
    }
    let claims = TestClaims {
        sub: sub.to_owned(),
        iss: issuer.to_owned(),
        aud: audience.to_owned(),
        exp,
    };
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).expect("serialize header")),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("serialize claims"))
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

/// Signs a token whose `nbf` is in the future (with a valid `exp`) so it is
/// not yet valid. Built directly (not via `token`) because [`TestClaims`]
/// carries no `nbf` field.
fn future_nbf_token(keys: &TestKeys) -> String {
    let now = jsonwebtoken::get_current_timestamp();
    let header = serde_json::json!({"alg": "RS256", "kid": KID, "typ": "JWT"});
    let claims = serde_json::json!({
        "sub": "subject-1",
        "iss": ISSUER,
        "aud": AUDIENCE,
        "exp": now + 3_600,
        "nbf": now + 1_800,
    });
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).expect("serialize header")),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).expect("serialize claims"))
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

fn config() -> OidcAuthConfig {
    OidcAuthConfig {
        issuer: ISSUER.to_owned(),
        jwks_uri: None,
        audience: AUDIENCE.to_owned(),
        allowed_subjects: None,
        leeway_secs: 0,
    }
}

fn resolver(kid: &str, decoding: DecodingKey) -> Arc<dyn KeyResolver> {
    Arc::new(StaticJwksResolver::new(HashMap::from([(
        kid.to_owned(),
        Arc::new(decoding),
    )])))
}

fn mapped_authenticator(
    config: OidcAuthConfig,
    kid: &str,
    decoding: DecodingKey,
    token_subject: &str,
    subject: UserId,
    roles: Vec<(OwnerId, Role)>,
) -> OidcAuthenticator {
    let mut map = OidcSubjectMap::new();
    map.insert(ISSUER, token_subject, subject).expect("insert");
    let owner_access: Arc<dyn OwnerAccessPort> = Arc::new(StaticOwnerAccess { subject, roles });
    OidcAuthenticator::new(config, resolver(kid, decoding), map, owner_access)
        .expect("valid oidc config")
}

/// In-memory `OwnerAccessPort` stub for tests: returns fixed roles for
/// one subject, `AccessError::Resolution` for anyone else.
struct StaticOwnerAccess {
    subject: UserId,
    roles: Vec<(OwnerId, Role)>,
}

#[async_trait]
impl OwnerAccessPort for StaticOwnerAccess {
    async fn resolve_roles_for_subject(&self, subject: UserId) -> Result<OwnerRoles, AccessError> {
        if subject != self.subject {
            return Err(AccessError::Resolution("unknown subject".into()));
        }
        OwnerRoles::for_subject(subject, self.roles.clone())
    }
}

#[tokio::test]
async fn accepted_token_uses_issuer_subject_map_and_owner_roles() {
    let keys = test_keys();
    let subject = UserId::new(Uuid::now_v7());
    let group = GroupId::new(Uuid::now_v7());
    let mut map = OidcSubjectMap::new();
    map.insert(ISSUER, "subject-1", subject).expect("insert");
    let owner_access: Arc<dyn OwnerAccessPort> = Arc::new(StaticOwnerAccess {
        subject,
        roles: vec![(OwnerId::from(group), Role::admin())],
    });
    let auth = OidcAuthenticator::new(
        config(),
        resolver(KID, keys.decoding.clone()),
        map,
        owner_access,
    )
    .expect("valid oidc config");
    let token = token(&keys, KID, ISSUER, AUDIENCE, "subject-1", future_exp());

    let ctx = auth
        .authenticate(&Credentials::Bearer(token))
        .await
        .expect("authenticate valid token");

    assert_eq!(ctx.auth_path(), AuthProvenance::HostBearer);
    assert_eq!(ctx.subject(), subject);
    assert!(ctx.may_manage(&OwnerId::from(group)));
    assert!(ctx.expires_at().is_some());
}

#[tokio::test]
async fn valid_token_with_unknown_issuer_subject_is_denied() {
    let keys = test_keys();
    let subject = UserId::new(Uuid::now_v7());
    let map = OidcSubjectMap::new(); // deliberately empty
    let owner_access: Arc<dyn OwnerAccessPort> = Arc::new(StaticOwnerAccess {
        subject,
        roles: Vec::new(),
    });
    let auth = OidcAuthenticator::new(
        config(),
        resolver(KID, keys.decoding.clone()),
        map,
        owner_access,
    )
    .expect("valid oidc config");
    let token = token(
        &keys,
        KID,
        ISSUER,
        AUDIENCE,
        "unmapped-subject",
        future_exp(),
    );

    assert_eq!(
        auth.authenticate(&Credentials::Bearer(token)).await,
        Err(AuthError::InvalidCredentials)
    );
}

#[tokio::test]
async fn validation_only_api_returns_claims_without_authz_context() {
    let keys = test_keys();
    let validator = OidcTokenValidator::new(config(), resolver(KID, keys.decoding.clone()))
        .expect("valid oidc config");
    let exp = future_exp();
    let token = token(&keys, KID, ISSUER, AUDIENCE, "subject-1", exp);

    let claims = validator.validate(&token).await.expect("validates");

    assert_eq!(claims.issuer, ISSUER);
    assert_eq!(claims.audience, AUDIENCE);
    assert_eq!(claims.subject, "subject-1");
    assert_eq!(claims.expires_at, UNIX_EPOCH + Duration::from_secs(exp));
}

#[tokio::test]
async fn access_token_typ_requirement_accepts_rfc9068_values_and_rejects_id_tokens() {
    let keys = test_keys();
    let validator = OidcTokenValidator::new(config(), resolver(KID, keys.decoding.clone()))
        .expect("valid oidc config")
        .require_access_token_typ();
    for typ in [
        "at+jwt",
        "AT+JWT",
        "application/at+jwt",
        "APPLICATION/AT+JWT",
    ] {
        let token = token_with_typ(
            &keys,
            KID,
            ISSUER,
            AUDIENCE,
            "subject-1",
            future_exp(),
            Some(typ),
        );
        validator
            .validate(&token)
            .await
            .expect("valid access token typ");
    }
    for typ in [Some("JWT"), None] {
        let token = token_with_typ(&keys, KID, ISSUER, AUDIENCE, "subject-1", future_exp(), typ);
        assert_eq!(
            validator.validate_with::<serde_json::Value>(&token).await,
            Err(OidcRejection::WrongTokenType)
        );
    }
}

#[tokio::test]
async fn access_token_typ_requirement_is_opt_in() {
    let keys = test_keys();
    let validator = OidcTokenValidator::new(config(), resolver(KID, keys.decoding.clone()))
        .expect("valid oidc config");
    for typ in [
        None,
        Some("JWT"),
        Some("jwt"),
        Some("at+jwt"),
        Some("application/at+jwt"),
    ] {
        let token = token_with_typ(&keys, KID, ISSUER, AUDIENCE, "subject-1", future_exp(), typ);
        validator
            .validate(&token)
            .await
            .expect("default remains compatible");
    }
}

/// A header that names another kind of token is refused whether or not
/// the access-token type is required.
#[tokio::test]
async fn a_typ_naming_another_kind_of_token_is_refused() {
    let keys = test_keys();
    let lenient = OidcTokenValidator::new(config(), resolver(KID, keys.decoding.clone()))
        .expect("valid oidc config");
    let strict = OidcTokenValidator::new(config(), resolver(KID, keys.decoding.clone()))
        .expect("valid oidc config")
        .require_access_token_typ();
    for typ in [
        "id_token+jwt",
        "logout+jwt",
        "dpop+jwt",
        "application/jwt",
        "at+jwt ",
        "",
    ] {
        let token = token_with_typ(
            &keys,
            KID,
            ISSUER,
            AUDIENCE,
            "subject-1",
            future_exp(),
            Some(typ),
        );
        for validator in [&lenient, &strict] {
            assert_eq!(
                validator.validate_with::<serde_json::Value>(&token).await,
                Err(OidcRejection::WrongTokenType),
                "typ {typ:?}"
            );
        }
    }
}

#[tokio::test]
async fn rejects_expiration_outside_system_time_range() {
    let keys = test_keys();
    let validator = OidcTokenValidator::new(config(), resolver(KID, keys.decoding.clone()))
        .expect("valid oidc config");
    let token = token(&keys, KID, ISSUER, AUDIENCE, "subject-1", u64::MAX);

    assert_eq!(
        validator.validate(&token).await,
        Err(AuthError::InvalidCredentials)
    );
}

#[tokio::test]
async fn mapped_subject_authenticates_with_personal_owner_access() {
    let keys = test_keys();
    let subject = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(subject);
    let auth = mapped_authenticator(
        config(),
        KID,
        keys.decoding.clone(),
        "subject-1",
        subject,
        Vec::new(),
    );
    let token = token(&keys, KID, ISSUER, AUDIENCE, "subject-1", future_exp());

    let ctx = auth
        .authenticate(&Credentials::Bearer(token))
        .await
        .expect("authenticate valid token");

    assert_eq!(ctx.auth_path(), AuthProvenance::HostBearer);
    assert_eq!(ctx.subject(), subject);
    assert_eq!(ctx.principal(), owner);
    assert!(ctx.can_access_owner(&owner));
    assert!(ctx.expires_at().is_some());
}

/// The subject map is the only source of trusted model provenance on
/// this path, and it reaches the caller's `AuthzContext` intact.
#[tokio::test]
async fn a_mapped_runner_principal_carries_its_trusted_model_id() {
    let keys = test_keys();
    let subject = UserId::new(Uuid::now_v7());
    let mut map = OidcSubjectMap::new();
    map.insert_binding(
        ISSUER,
        "runner-sub",
        crate::SubjectBinding::new(subject).with_trusted_model_id("acme/runner-v3"),
    )
    .expect("insert");
    let owner_access: Arc<dyn OwnerAccessPort> = Arc::new(StaticOwnerAccess {
        subject,
        roles: Vec::new(),
    });
    let auth = OidcAuthenticator::new(
        config(),
        resolver(KID, keys.decoding.clone()),
        map,
        owner_access,
    )
    .expect("valid oidc config");
    let token = token(&keys, KID, ISSUER, AUDIENCE, "runner-sub", future_exp());

    let ctx = auth
        .authenticate(&Credentials::Bearer(token))
        .await
        .expect("authenticate valid token");

    assert_eq!(ctx.subject(), subject);
    assert_eq!(ctx.trusted_model_id(), Some("acme/runner-v3"));
}

/// A mapped principal the deployment did not declare a runner for stays
/// exactly as it was: authenticated, with no model provenance.
#[tokio::test]
async fn a_mapped_principal_without_the_field_carries_no_trusted_model_id() {
    let keys = test_keys();
    let subject = UserId::new(Uuid::now_v7());
    let auth = mapped_authenticator(
        config(),
        KID,
        keys.decoding.clone(),
        "subject-1",
        subject,
        Vec::new(),
    );
    let token = token(&keys, KID, ISSUER, AUDIENCE, "subject-1", future_exp());

    let ctx = auth
        .authenticate(&Credentials::Bearer(token))
        .await
        .expect("authenticate valid token");

    assert_eq!(ctx.trusted_model_id(), None);
}

#[tokio::test]
async fn rejects_wrong_audience() {
    let keys = test_keys();
    let auth = mapped_authenticator(
        config(),
        KID,
        keys.decoding.clone(),
        "subject-1",
        UserId::new(Uuid::now_v7()),
        Vec::new(),
    );
    let token = token(
        &keys,
        KID,
        ISSUER,
        "wrong-audience",
        "subject-1",
        future_exp(),
    );

    assert_eq!(
        auth.authenticate(&Credentials::Bearer(token)).await,
        Err(AuthError::InvalidCredentials)
    );
}

#[tokio::test]
async fn rejects_wrong_issuer() {
    let keys = test_keys();
    let auth = mapped_authenticator(
        config(),
        KID,
        keys.decoding.clone(),
        "subject-1",
        UserId::new(Uuid::now_v7()),
        Vec::new(),
    );
    let token = token(
        &keys,
        KID,
        "https://wrong-issuer.example",
        AUDIENCE,
        "subject-1",
        future_exp(),
    );

    assert_eq!(
        auth.authenticate(&Credentials::Bearer(token)).await,
        Err(AuthError::InvalidCredentials)
    );
}

#[tokio::test]
async fn rejects_expired_token() {
    let keys = test_keys();
    let auth = mapped_authenticator(
        config(),
        KID,
        keys.decoding.clone(),
        "subject-1",
        UserId::new(Uuid::now_v7()),
        Vec::new(),
    );
    let token = token(
        &keys,
        KID,
        ISSUER,
        AUDIENCE,
        "subject-1",
        jsonwebtoken::get_current_timestamp() - 3_600,
    );

    assert_eq!(
        auth.authenticate(&Credentials::Bearer(token)).await,
        Err(AuthError::InvalidCredentials)
    );
}

#[tokio::test]
async fn rejects_token_before_nbf() {
    let keys = test_keys();
    let auth = mapped_authenticator(
        config(),
        KID,
        keys.decoding.clone(),
        "subject-1",
        UserId::new(Uuid::now_v7()),
        Vec::new(),
    );
    // Valid signature/iss/aud/exp, but `nbf` is 30 minutes in the future
    // and leeway is 0 — must be rejected as not-yet-valid.
    let token = future_nbf_token(&keys);

    assert_eq!(
        auth.authenticate(&Credentials::Bearer(token)).await,
        Err(AuthError::InvalidCredentials)
    );
}

#[tokio::test]
async fn rejects_subject_not_in_allowlist() {
    let keys = test_keys();
    let mut config = config();
    config.allowed_subjects = Some(HashSet::from(["allowed-subject".to_owned()]));
    let auth = mapped_authenticator(
        config,
        KID,
        keys.decoding.clone(),
        "subject-1",
        UserId::new(Uuid::now_v7()),
        Vec::new(),
    );
    let token = token(&keys, KID, ISSUER, AUDIENCE, "subject-1", future_exp());

    assert_eq!(
        auth.authenticate(&Credentials::Bearer(token)).await,
        Err(AuthError::InvalidCredentials)
    );
}

#[tokio::test]
async fn rejects_unknown_kid() {
    let keys = test_keys();
    let subject = UserId::new(Uuid::now_v7());
    let mut map = OidcSubjectMap::new();
    map.insert(ISSUER, "subject-1", subject).expect("insert");
    let owner_access: Arc<dyn OwnerAccessPort> = Arc::new(StaticOwnerAccess {
        subject,
        roles: Vec::new(),
    });
    let auth = OidcAuthenticator::new(
        config(),
        Arc::new(StaticJwksResolver::new(HashMap::new())),
        map,
        owner_access,
    );
    let auth = auth.expect("valid oidc config");
    let token = token(&keys, KID, ISSUER, AUDIENCE, "subject-1", future_exp());

    assert_eq!(
        auth.authenticate(&Credentials::Bearer(token)).await,
        Err(AuthError::InvalidCredentials)
    );
}

#[test]
fn signature_algorithms_match_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../core/tests/ledger_vectors.json"))
            .expect("ledger vectors");
    let rows = vectors["Proxiima.Authentication.signatureAlgorithms"]
        .as_array()
        .expect("rows");
    for row in rows {
        let family = match row["in"][0].as_str().expect("key family") {
            "rsa" => AlgorithmFamily::Rsa,
            "p256" => AlgorithmFamily::Ec,
            "ed25519" => AlgorithmFamily::Ed,
            "sharedSecret" => AlgorithmFamily::Hmac,
            other => panic!("unknown key family {other}"),
        };
        assert_eq!(serde_json::json!(verified_algorithms(family)), row["out"]);
    }
}

#[test]
fn token_type_admission_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../core/tests/ledger_vectors.json"))
            .expect("ledger vectors");
    let rows = vectors["Proxiima.Authentication.admitTokenType"]
        .as_array()
        .expect("rows");
    for row in rows {
        let strict = row["in"][0].as_bool().expect("strict type policy");
        let headers: &[Option<&str>] = match row["in"][1].as_str().expect("token type") {
            "absentOrGeneric" => &[None, Some("jWt")],
            "access" => &[Some("at+jwt"), Some("APPLICATION/AT+JWT")],
            "other" => &[Some("id+jwt")],
            other => panic!("unknown token type {other}"),
        };
        for header in headers {
            assert_eq!(
                serde_json::json!(check_token_type(*header, strict).is_ok()),
                row["out"]
            );
        }
    }
}

#[test]
fn subject_admission_matches_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../core/tests/ledger_vectors.json"))
            .expect("ledger vectors");
    let rows = vectors["Proxiima.Authentication.subjectAdmission"]
        .as_array()
        .expect("rows");
    let keys: Arc<dyn KeyResolver> = Arc::new(StaticJwksResolver::new(HashMap::new()));
    let claims = ValidatedOidcClaims {
        issuer: ISSUER.into(),
        audience: AUDIENCE.into(),
        subject: "actor".into(),
        expires_at: SystemTime::now(),
    };
    for row in rows {
        let present = row["in"][0].as_bool().expect("allowlist presence");
        let listed = row["in"][1].as_bool().expect("subject listed");
        let mut config = config();
        config.allowed_subjects =
            present.then(|| [if listed { "actor" } else { "another-actor" }.into()].into());
        let validator = OidcTokenValidator::new(config, keys.clone()).expect("validator");
        let actual = if validator.check_subject(&claims).is_ok() {
            "allow"
        } else {
            "refuse"
        };
        assert_eq!(actual, row["out"]);
    }
}

/// A key set that could not be fetched is told apart from a key it does not
/// hold: the first is a retry for the caller, the second a bad token.
#[tokio::test]
async fn an_unreachable_key_set_is_not_an_unknown_key() {
    let keys = test_keys();
    let token = token(&keys, KID, ISSUER, AUDIENCE, "subject-1", future_exp());
    let unreachable =
        OidcTokenValidator::new(config(), Arc::new(UnreachableKeys)).expect("valid oidc config");
    let empty =
        OidcTokenValidator::new(config(), Arc::new(StaticJwksResolver::new(HashMap::new())))
            .expect("valid oidc config");

    assert!(matches!(
        unreachable.validate_with::<serde_json::Value>(&token).await,
        Err(OidcRejection::KeySetUnavailable { reason }) if reason == "connection refused"
    ));
    assert!(matches!(
        empty.validate_with::<serde_json::Value>(&token).await,
        Err(OidcRejection::UnknownKey { .. })
    ));
}

/// A key set the issuer serves but nobody can use is the issuer's outage, for
/// the first lookup and for every lookup the refresh cooldown then answers
/// without a fetch. A usable set that lacks the `kid` is a bad token instead.
#[tokio::test]
async fn an_unusable_key_set_is_unavailable_through_the_cooldown() {
    let keys = test_keys();
    let token = token(&keys, KID, ISSUER, AUDIENCE, "subject-1", future_exp());
    let lacking_kid = serde_json::json!({
        "keys": [{ "kid": "another", "kty": "RSA", "n": TEST_JWK_N, "e": TEST_JWK_E }]
    })
    .to_string();

    for body in ["not json", "{}", "[]"] {
        let (issuer, fetches, server) = spawn_mock_idp(body.to_owned()).await;
        let resolver = HttpJwksResolver::new(issuer.clone(), Some(format!("{issuer}/keys")))
            .expect("loopback http allowed in tests");
        let validator = OidcTokenValidator::new(config(), Arc::new(resolver)).expect("config");
        for lookup in ["first", "inside the cooldown"] {
            assert!(
                matches!(
                    validator.validate_with::<serde_json::Value>(&token).await,
                    Err(OidcRejection::KeySetUnavailable { .. })
                ),
                "{body}: the {lookup} lookup"
            );
        }
        assert_eq!(fetches.load(Ordering::SeqCst), 1, "{body}");
        server.abort();
    }

    // Discovery that names another issuer is no key set either (`Config`).
    let discovery =
        spawn_discovery_idp(|_| Some(serde_json::json!("http://another.example"))).await;
    let resolver = HttpJwksResolver::new(discovery.issuer.clone(), None).expect("issuer");
    let validator = OidcTokenValidator::new(config(), Arc::new(resolver)).expect("config");
    for lookup in ["first", "inside the cooldown"] {
        assert!(
            matches!(
                validator.validate_with::<serde_json::Value>(&token).await,
                Err(OidcRejection::KeySetUnavailable { .. })
            ),
            "discovery mismatch: the {lookup} lookup"
        );
    }
    assert_eq!(discovery.discovery_fetches.load(Ordering::SeqCst), 1);

    let (issuer, fetches, server) = spawn_mock_idp(lacking_kid).await;
    let resolver = HttpJwksResolver::new(issuer.clone(), Some(format!("{issuer}/keys")))
        .expect("loopback http allowed in tests");
    let validator = OidcTokenValidator::new(config(), Arc::new(resolver)).expect("config");
    for lookup in ["first", "inside the cooldown"] {
        assert!(
            matches!(
                validator.validate_with::<serde_json::Value>(&token).await,
                Err(OidcRejection::UnknownKey { kid, .. }) if kid == KID
            ),
            "the {lookup} lookup"
        );
    }
    assert_eq!(fetches.load(Ordering::SeqCst), 1);
    server.abort();
}

fn authenticator_over(keys: Arc<dyn KeyResolver>) -> OidcAuthenticator {
    let subject = UserId::new(Uuid::now_v7());
    let mut map = OidcSubjectMap::new();
    map.insert(ISSUER, "subject-1", subject).expect("insert");
    let owner_access: Arc<dyn OwnerAccessPort> = Arc::new(StaticOwnerAccess {
        subject,
        roles: Vec::new(),
    });
    OidcAuthenticator::new(config(), keys, map, owner_access).expect("valid oidc config")
}

/// A key fetch that did not happen says nothing about the token: the caller
/// is told to try again, by the authenticator and by the validator alone.
#[tokio::test]
async fn a_key_fetch_that_did_not_happen_is_unavailable() {
    let keys = test_keys();
    let token = token(&keys, KID, ISSUER, AUDIENCE, "subject-1", future_exp());
    let auth = authenticator_over(Arc::new(UnreachableKeys));
    let validator =
        OidcTokenValidator::new(config(), Arc::new(UnreachableKeys)).expect("valid oidc config");

    assert_eq!(
        auth.authenticate(&Credentials::Bearer(token.clone())).await,
        Err(AuthError::Unavailable)
    );
    assert_eq!(
        validator.validate(&token).await,
        Err(AuthError::Unavailable)
    );
}

/// A key set that was fetched and does not verify the token refuses it,
/// whether the signature fails or the claims do.
#[tokio::test]
async fn a_token_that_fails_against_fetched_keys_is_invalid_credentials() {
    let signer = test_keys();
    let other = test_keys();
    let auth = authenticator_over(resolver(KID, other.decoding.clone()));
    let signed_by_another_key = token(&signer, KID, ISSUER, AUDIENCE, "subject-1", future_exp());
    let wrong_audience = token(
        &other,
        KID,
        ISSUER,
        "another-api",
        "subject-1",
        future_exp(),
    );

    for token in [signed_by_another_key, wrong_audience] {
        assert_eq!(
            auth.authenticate(&Credentials::Bearer(token)).await,
            Err(AuthError::InvalidCredentials)
        );
    }
}

/// A fetched set that does not hold the token's key id is a refusal of the
/// token, not an outage.
#[tokio::test]
async fn a_kid_the_fetched_set_does_not_hold_is_invalid_credentials() {
    let keys = test_keys();
    let auth = authenticator_over(resolver("another-kid", keys.decoding.clone()));
    let token = token(&keys, KID, ISSUER, AUDIENCE, "subject-1", future_exp());

    assert_eq!(
        auth.authenticate(&Credentials::Bearer(token)).await,
        Err(AuthError::InvalidCredentials)
    );
}
