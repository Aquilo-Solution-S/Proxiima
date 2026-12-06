use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::routing::any;
use proxiima_core::{
    AccessError, AuthError, AuthPath, Authenticator, AuthzContext, Credentials, ForwardedOwner,
    ForwardedReach, GroupId, OwnerAccessPort, OwnerId, OwnerRoles, RevalidationConfig, Role,
    SpiiceRegistry, SpiiceServices, UserId, WriterAttribution,
};
use proxiima_server::{
    AuthorizationServers, EdgeAuth, HostAllowlist, MCP_PATH, ResourceServerMetadata, ToolHost,
    auth_layer_with_metadata, default_allowlist, owner_erase_auth_layer, owner_key,
    public_discovery_router, streamable_http_service,
};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

fn metadata() -> ResourceServerMetadata {
    ResourceServerMetadata {
        public_url: "https://p.example.com".into(),
        authorization_servers: AuthorizationServers::Issuers(vec![
            "https://idp.example.com".into(),
        ]),
        additional_scopes: Vec::new(),
    }
}

async fn document(path: &str) -> serde_json::Value {
    let resp = public_discovery_router(&metadata())
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{path}");
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/json");
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

// An MCP client requires `resource` to equal the URL it connected to, path
// included; the origin document keeps answering the origin for `/v1`.
#[tokio::test]
async fn each_discovery_document_is_public_and_names_its_resource() {
    let origin = document("/.well-known/oauth-protected-resource").await;
    assert_eq!(origin["resource"], "https://p.example.com");

    let mcp = document("/.well-known/oauth-protected-resource/mcp").await;
    assert_eq!(mcp["resource"], "https://p.example.com/mcp");
    assert_eq!(
        mcp["scopes_supported"],
        serde_json::json!(["openid", "offline_access"])
    );
}

async fn challenge(app: Router, path: &str) -> String {
    let resp = app
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
    resp.headers()[header::WWW_AUTHENTICATE]
        .to_str()
        .unwrap()
        .to_owned()
}

fn auth_layers(auth: EdgeAuth) -> (proxiima_server::AuthLayer, proxiima_server::AuthLayer) {
    let host = ToolHost::from_engine(
        proxiima_core::test_fixtures::rejecting_engine(Arc::new(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
        )),
        SpiiceServices::default(),
    );
    let service = streamable_http_service(
        host,
        &default_allowlist(),
        &HostAllowlist::default(),
        &CancellationToken::new(),
    );
    let auth = Arc::new(auth);
    let config = RevalidationConfig::default();
    let metadata = metadata();
    (
        auth_layer_with_metadata(&service, Arc::clone(&auth), config, Some(&metadata)),
        owner_erase_auth_layer(&service, auth, config, Some(&metadata)),
    )
}

fn auth_layer() -> proxiima_server::AuthLayer {
    auth_layers(EdgeAuth::headless()).0
}

const MCP_CHALLENGE: &str =
    "Bearer resource_metadata=\"https://p.example.com/.well-known/oauth-protected-resource/mcp\"";
const ORIGIN_CHALLENGE: &str =
    "Bearer resource_metadata=\"https://p.example.com/.well-known/oauth-protected-resource\"";

// The 401 points each surface at its own document. Both stack shapes hosts
// use are covered: the layer over the whole router (Proxiima's runtime) and
// a route layer over a nested `/mcp` service (an embedding host), where the
// nested service would otherwise see a stripped path.
#[tokio::test]
async fn missing_bearer_401_points_at_the_requested_resource() {
    let stub = || any(|| async { StatusCode::OK });
    let layered = Router::new()
        .nest_service(MCP_PATH, stub())
        .route("/v1/tools", stub())
        .layer(auth_layer());
    let route_layered = Router::new()
        .nest_service(MCP_PATH, stub())
        .route("/v1/sealed-call", stub())
        .route_layer(auth_layer());

    for app in [layered.clone(), route_layered.clone()] {
        assert_eq!(challenge(app.clone(), "/mcp").await, MCP_CHALLENGE);
    }
    assert_eq!(challenge(layered, "/v1/tools").await, ORIGIN_CHALLENGE);
    assert_eq!(
        challenge(route_layered, "/v1/sealed-call").await,
        ORIGIN_CHALLENGE
    );
}

fn public_client_metadata() -> ResourceServerMetadata {
    ResourceServerMetadata {
        public_url: "https://p.example.com/".into(),
        authorization_servers: AuthorizationServers::PublicClient(
            proxiima_server::PublicClientFacade::try_new(
                "shared-client",
                "https://idp.example.com/authorize?x=1",
                "https://idp.example.com/token",
            )
            .unwrap(),
        ),
        additional_scopes: vec![proxiima_server::ScopeToken::parse("extra").unwrap()],
    }
}

async fn request(app: Router, method: &str, path: &str, body: &str) -> (StatusCode, String) {
    let response = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn direct_issuers_preserve_documents_and_do_not_offer_facade_routes() {
    let app = public_discovery_router(&metadata());
    for (path, resource) in [
        (
            "/.well-known/oauth-protected-resource",
            "https://p.example.com",
        ),
        (
            "/.well-known/oauth-protected-resource/mcp",
            "https://p.example.com/mcp",
        ),
    ] {
        let (status, body) = request(app.clone(), "GET", path, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            format!(
                r#"{{"resource":"{resource}","authorization_servers":["https://idp.example.com"],"bearer_methods_supported":["header"],"scopes_supported":["openid","offline_access"]}}"#
            )
        );
    }
    for (method, path) in [
        ("GET", "/.well-known/oauth-authorization-server"),
        ("GET", "/.well-known/oauth-authorization-server/mcp"),
        ("POST", "/oauth/register"),
    ] {
        assert_eq!(
            request(app.clone(), method, path, "{}").await.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

#[tokio::test]
async fn public_client_publishes_consistent_metadata() {
    let app = public_discovery_router(&public_client_metadata());
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
    ] {
        let (status, body) = request(app.clone(), "GET", path, "").await;
        assert_eq!(status, StatusCode::OK);
        let prm: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            prm["authorization_servers"],
            serde_json::json!(["https://p.example.com"])
        );
        assert_eq!(
            prm["scopes_supported"],
            serde_json::json!(["openid", "offline_access", "extra"])
        );
    }
    let expected = serde_json::json!({
        "issuer": "https://p.example.com",
        "authorization_endpoint": "https://idp.example.com/authorize?x=1",
        "token_endpoint": "https://idp.example.com/token",
        "registration_endpoint": "https://p.example.com/oauth/register",
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": ["openid", "offline_access", "extra"],
    });
    for path in [
        "/.well-known/oauth-authorization-server",
        "/.well-known/oauth-authorization-server/mcp",
    ] {
        let (status, body) = request(app.clone(), "GET", path, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn registration_returns_shared_client_and_rejects_invalid_requests() {
    let app = public_discovery_router(&public_client_metadata());
    let (status, body) = request(app.clone(), "POST", "/oauth/register", r#"{"redirect_uris":["https://client.example/cb","custom://callback"],"client_name":"Client","token_endpoint_auth_method":"none","unrecognized":true}"#).await;
    assert_eq!(status, StatusCode::CREATED);
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["client_id"], "shared-client");
    assert_eq!(
        body["redirect_uris"],
        serde_json::json!(["https://client.example/cb", "custom://callback"])
    );
    assert_eq!(body["token_endpoint_auth_method"], "none");
    assert_eq!(
        body["grant_types"],
        serde_json::json!(["authorization_code", "refresh_token"])
    );
    assert_eq!(body["response_types"], serde_json::json!(["code"]));
    assert_eq!(body["client_name"], "Client");
    for (body, expected) in [
        ("{}", "invalid_redirect_uri"),
        (r#"{"redirect_uris":[]}"#, "invalid_redirect_uri"),
        (
            r#"{"redirect_uris":"https://client.example/cb"}"#,
            "invalid_redirect_uri",
        ),
        (r#"{"redirect_uris":["/relative"]}"#, "invalid_redirect_uri"),
        (
            r#"{"redirect_uris":["https://client.example/cb"],"token_endpoint_auth_method":"client_secret_basic"}"#,
            "invalid_client_metadata",
        ),
        ("not JSON", "invalid_client_metadata"),
    ] {
        let (status, result) = request(app.clone(), "POST", "/oauth/register", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&result).unwrap()["error"],
            expected,
            "{body}"
        );
    }
}

struct TemporarilyUnavailable;

#[async_trait]
impl Authenticator for TemporarilyUnavailable {
    async fn authenticate(&self, creds: &Credentials) -> Result<AuthzContext, AuthError> {
        let Credentials::Bearer(token) = creds;
        if token == "valid-token" {
            Err(AuthError::Unavailable)
        } else {
            Err(AuthError::InvalidCredentials)
        }
    }
}

#[tokio::test]
async fn bearer_verification_unavailable_invites_retry_without_challenge() {
    let (auth, erase_auth) =
        auth_layers(EdgeAuth::headless().with_host(Arc::new(TemporarilyUnavailable)));
    let stub = || any(|| async { StatusCode::OK });
    let app = Router::new()
        .route(MCP_PATH, stub().layer(auth.clone()))
        .route("/v1/tools", stub().layer(auth))
        .route("/v1/erase", stub().layer(erase_auth));
    for (path, challenge) in [
        (MCP_PATH, MCP_CHALLENGE),
        ("/v1/tools", ORIGIN_CHALLENGE),
        ("/v1/erase", ORIGIN_CHALLENGE),
    ] {
        let request = |token| {
            Request::builder()
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap()
        };
        let retry = app.clone().oneshot(request("valid-token")).await.unwrap();
        assert_eq!(retry.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(retry.headers()[header::RETRY_AFTER], "1", "{path}");
        assert!(
            !retry.headers().contains_key(header::WWW_AUTHENTICATE),
            "{path}"
        );

        let refusal = app.clone().oneshot(request("invalid-token")).await.unwrap();
        assert_eq!(refusal.status(), StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(
            refusal.headers()[header::WWW_AUTHENTICATE],
            challenge,
            "{path}"
        );
        assert!(
            !refusal.headers().contains_key(header::RETRY_AFTER),
            "{path}"
        );
    }
}

struct VerifiedBearer(AuthzContext);

#[async_trait]
impl Authenticator for VerifiedBearer {
    async fn authenticate(&self, _: &Credentials) -> Result<AuthzContext, AuthError> {
        Ok(self.0.clone())
    }
}

struct FailedOwnerRead {
    forwarded: bool,
    error: AccessError,
}

#[async_trait]
impl OwnerAccessPort for FailedOwnerRead {
    async fn resolve_roles_for_subject(&self, subject: UserId) -> Result<OwnerRoles, AccessError> {
        OwnerRoles::for_subject(subject, [])
    }

    fn is_forwarder(&self, _: UserId) -> Result<bool, AccessError> {
        Ok(self.forwarded)
    }

    async fn resolve_group_role(&self, _: UserId, _: GroupId) -> Result<Option<Role>, AccessError> {
        Err(self.error.clone())
    }

    async fn resolve_forwarded_owner_role(
        &self,
        _: UserId,
        _: OwnerId,
    ) -> Result<Option<ForwardedOwner>, AccessError> {
        Err(self.error.clone())
    }
}

#[tokio::test]
async fn a_verified_bearer_preserves_owner_read_unavailability_across_the_edge() {
    let owner = OwnerId::new(uuid::Uuid::now_v7());
    let subject = UserId::new(uuid::Uuid::now_v7());
    let ordinary = AuthzContext::for_subject(subject, AuthPath::HostBearer);
    let forwarded = AuthzContext::from_verified_forwarded_owner(
        subject,
        owner,
        ForwardedReach::WHOLE,
        WriterAttribution {
            by: owner.into_inner(),
            via: None,
        },
    );
    for context in [ordinary, forwarded] {
        let forwarded = context.verified_forwarded_owner().is_some();
        for (error, expected) in [
            (
                AccessError::Unavailable("read failed".into()),
                AuthError::Unavailable,
            ),
            (
                AccessError::InvalidRow("invalid role".into()),
                AuthError::InvalidCredentials,
            ),
        ] {
            let edge = EdgeAuth::headless()
                .with_host(Arc::new(VerifiedBearer(context.clone())))
                .with_owner_access(Arc::new(FailedOwnerRead { forwarded, error }));
            assert_eq!(edge.resolve("verified", owner).await.unwrap_err(), expected);
            let (auth, erase_auth) = auth_layers(edge);
            let stub = || any(|| async { StatusCode::OK });
            let app = Router::new()
                .route(MCP_PATH, stub().layer(auth.clone()))
                .route("/v1/tools", stub().layer(auth))
                .route("/v1/erase", stub().layer(erase_auth));
            for (path, challenge) in [
                (MCP_PATH, MCP_CHALLENGE),
                ("/v1/tools", ORIGIN_CHALLENGE),
                ("/v1/erase", ORIGIN_CHALLENGE),
            ] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(path)
                            .header(header::AUTHORIZATION, "Bearer verified")
                            .header(
                                proxiima_core::ledger!(Proxiima.Transport.ownerHeader),
                                owner_key(owner),
                            )
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                if expected == AuthError::Unavailable {
                    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
                    assert_eq!(response.headers()[header::RETRY_AFTER], "1", "{path}");
                    assert!(
                        !response.headers().contains_key(header::WWW_AUTHENTICATE),
                        "{path}"
                    );
                } else {
                    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
                    assert_eq!(
                        response.headers()[header::WWW_AUTHENTICATE],
                        challenge,
                        "{path}"
                    );
                    assert!(
                        !response.headers().contains_key(header::RETRY_AFTER),
                        "{path}"
                    );
                }
            }
        }
    }
}
