//! The stock spiice host, end to end through the facade's environment path.
//!
//! Every runtime here boots as `proxiima::run` does — `Proxiima::app()` plus
//! one environment layer — except that the layer is an injected map
//! (`from_lookup`) rather than process env, which the workspace lints forbid
//! mutating. No authenticator, forwarder policy, header allowlist, or probe
//! switch is set in code: the OIDC authenticator is built from
//! `PROXIIMA_OIDC_*` against a loopback issuer this file serves, and every
//! served-path feature comes from its `PROXIIMA_*` variable.
//!
//! The one setting that cannot come from the environment is the deployment
//! tool scope: `RuntimeBuilder` reads no tool-scope variable
//! (`PROXIIMA_TOOL_PROFILE` belongs to the `proxiima-mcp` binary), so the test
//! spiice names it in its own `SpiiceApp::configure`, which is where a stock
//! spiice host names it too.
#![cfg(feature = "auth-oidc")]

#[path = "fixtures/split_core_db.rs"]
mod split_core_db;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::KeySize;
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair};
use axum::Router;
use axum::http::{StatusCode, header};
use axum::routing::get;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures::future::BoxFuture;
use proxiima::spiice::{
    NamedMigrator, RequestHeaders, SpiiceBundle, SpiiceRegistry, SpiiceRegistryError, Tool,
    ToolCtx, ToolEffect, ToolError,
};
use proxiima::{
    AppContext, AppInfo, Authz, ForwarderRole, MemoryKind, Proxiima, RunningProxiima,
    RuntimeBuilder, SpiiceApp,
};
use proxiima_pg_testkit::SplitRoleDb;
use serde_json::{Value, json};
use split_core_db::clone_split_core_db;
use tokio::task::JoinHandle;
use uuid::Uuid;

#[path = "fixtures/migrated_app.rs"]
mod migrated_app;

#[path = "stock_spiice_host_pg/owner_content.rs"]
mod owner_content;

#[path = "stock_spiice_host_pg/own_space.rs"]
mod own_space;

#[path = "stock_spiice_host_pg/read_url.rs"]
mod read_url;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const KID: &str = "spiice-host-key";
const AUDIENCE: &str = "proxiima-spiice-host";
const PUBLIC_URL: &str = "https://proxiima.spiice.test";
const FOREIGN_HOST: &str = "foreign.spiice.test";
const FORWARDER_SUB: &str = "spiice-forwarder";
const MEMBER_SUB: &str = "spiice-member";
const TICKET_HEADER: &str = "x-spiice-ticket";
const SECRET_HEADER: &str = "x-spiice-secret";
const PROBE_TOOL: &str = "spiicehost_probe";
const SLOW_PATH: &str = "/spiice/slow";
const PUBLIC_PATH: &str = "/spiice/callback";
const SLOW_FOR: Duration = Duration::from_millis(500);

/// Set by the slow route once its handler runs, so the drain test signals
/// only while that request is provably in flight.
static SLOW_STARTED: AtomicBool = AtomicBool::new(false);

// --- the test spiice -------------------------------------------------------

/// Carries an annotation of the spiice's own, which `tools/list` serves.
#[derive(serde::Deserialize, schemars::JsonSchema)]
#[schemars(extend("x-spiice-hint" = "probe"))]
struct ProbeArgs {}

/// What one served call looked like from inside the tool.
#[derive(serde::Serialize, schemars::JsonSchema)]
struct ProbeOutput {
    /// One application value from this request's verified token payload.
    application: Option<Value>,
    /// `x-spiice-ticket`, when the allowlist copied it.
    ticket: Option<String>,
    /// Every header name the tool can see.
    header_names: Vec<String>,
    /// The selected owner's external key.
    owner: String,
    /// The authenticated forwarding principal, distinct from the data owner.
    principal: String,
    readable_owners: Vec<String>,
    may_manage: bool,
    /// `Debug` of the role the authz context holds for that owner.
    role: Option<String>,
    /// The engine's refusal of an Editor-level (Abstraction) write permit on
    /// that owner; `None` when granted.
    editor_write_refusal: Option<String>,
}

/// Declared read-only so a viewer reaches it at all: an undeclared flat tool
/// demands write access at the scope gate, which would hide the difference
/// this probe reports.
struct Probe;

impl Tool for Probe {
    const OPEN_WORLD: bool = false;
    const TITLE: &'static str = "Test tool";
    const NAME: &'static str = PROBE_TOOL;
    const DESCRIPTION: &'static str =
        "Reports the request headers, owner, and role a forwarded call carries.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::ReadOnly);

    type Args = ProbeArgs;
    type Output = ProbeOutput;

    fn call(ctx: ToolCtx, _args: ProbeArgs) -> BoxFuture<'static, Result<ProbeOutput, ToolError>> {
        Box::pin(async move {
            let headers = ctx.service::<RequestHeaders>();
            let owner = ctx.owner();
            let editor_write_refusal = ctx
                .owner_write_permit(MemoryKind::Abstraction)
                .await
                .err()
                .map(|err| err.to_string());
            Ok(ProbeOutput {
                application: ctx
                    .authz()
                    .verified_claims()
                    .and_then(|claims| claims.get("application"))
                    .cloned(),
                ticket: headers
                    .as_ref()
                    .and_then(|headers| headers.get(TICKET_HEADER))
                    .map(ToOwned::to_owned),
                header_names: headers
                    .map(|headers| headers.iter().map(|(name, _)| name.to_owned()).collect())
                    .unwrap_or_default(),
                owner: owner.to_string(),
                principal: ctx.authz().principal().to_string(),
                readable_owners: ctx
                    .authz()
                    .readable_owners(MemoryKind::Fact)
                    .into_iter()
                    .map(|owner| owner.to_string())
                    .collect(),
                may_manage: ctx.authz().may_manage(&owner),
                role: ctx
                    .authz()
                    .role_for_owner(&owner)
                    .map(|role| format!("{role:?}")),
                editor_write_refusal,
            })
        })
    }
}

struct SpiiceHost;

impl SpiiceBundle for SpiiceHost {
    fn register(registry: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        registry.try_add_tool::<Probe>("spiicehost")
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for SpiiceHost {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "stock-spiice-host-test",
            title: "Stock Spiice Host Test",
            version: "1",
        }
    }

    /// The tool scope has no environment variable on the facade path.
    fn configure(builder: RuntimeBuilder) -> RuntimeBuilder {
        builder.served_surface(proxiima_core::ServedSurface::All)
    }

    fn mount_http(router: Router, _ctx: AppContext) -> Router {
        router.route(SLOW_PATH, get(slow))
    }

    fn mount_public_http(router: Router, _ctx: AppContext) -> Router {
        router.route(PUBLIC_PATH, get(public_callback).post(public_callback))
    }
}

/// A route a browser reaches without a bearer, e.g. an OAuth redirect.
async fn public_callback() -> (StatusCode, &'static str) {
    (StatusCode::OK, "public")
}

/// A second spiice whose public route claims `/mcp`.
struct ShadowsMcp;

impl SpiiceBundle for ShadowsMcp {
    fn register(_registry: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        Ok(())
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for ShadowsMcp {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "shadows-mcp-test",
            title: "Shadows MCP Test",
            version: "1",
        }
    }

    fn mount_public_http(router: Router, _ctx: AppContext) -> Router {
        router.route("/mcp", axum::routing::post(public_callback))
    }
}

const OWN_ROW_PATH: &str = "/own-row";

/// The database the row spiice writes in, set by the test that boots it.
static OWN_ROWS: std::sync::OnceLock<sqlx::PgPool> = std::sync::OnceLock::new();

/// A spiice whose route stores a row that references the call's owner.
struct KeepsOwnRows;

impl SpiiceBundle for KeepsOwnRows {
    fn register(_registry: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        Ok(())
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for KeepsOwnRows {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "keeps-own-rows-test",
            title: "Keeps Own Rows Test",
            version: "1",
        }
    }

    fn mount_http(router: Router, _ctx: AppContext) -> Router {
        router.route(OWN_ROW_PATH, axum::routing::post(keep_own_row))
    }
}

async fn keep_own_row(Authz(authz): Authz) -> StatusCode {
    let owner = authz.verified_forwarded_owner().expect("a forwarded call");
    let kept = sqlx::query("INSERT INTO own_rows.note (owner_id) VALUES ($1)")
        .bind(owner.into_inner())
        .execute(OWN_ROWS.get().expect("the test set the database"))
        .await;
    match kept {
        Ok(_) => StatusCode::CREATED,
        Err(_) => StatusCode::CONFLICT,
    }
}

/// An authenticated host route that takes long enough to still be running
/// when the shutdown signal lands.
async fn slow(Authz(_authz): Authz) -> (StatusCode, &'static str) {
    SLOW_STARTED.store(true, Ordering::SeqCst);
    tokio::time::sleep(SLOW_FOR).await;
    (StatusCode::OK, "drained")
}

// --- a loopback identity provider ------------------------------------------

/// Signs tokens and serves the matching JWKS at `{issuer}/jwks`.
struct Idp {
    signing: RsaKeyPair,
    issuer: String,
    server: JoinHandle<()>,
}

impl Idp {
    async fn start() -> TestResult<Self> {
        let signing = RsaKeyPair::generate(KeySize::Rsa2048)?;
        let public = signing.public_key();
        let jwks = json!({
            "keys": [{
                "kty": "RSA",
                "kid": KID,
                "alg": "RS256",
                "use": "sig",
                "n": URL_SAFE_NO_PAD.encode(public.modulus().big_endian_without_leading_zero()),
                "e": URL_SAFE_NO_PAD.encode(public.exponent().big_endian_without_leading_zero()),
            }]
        })
        .to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let issuer = format!("http://{}", listener.local_addr()?);
        let app = Router::new().route(
            "/jwks",
            get(move || {
                let body = jwks.clone();
                async move { ([(header::CONTENT_TYPE, "application/json")], body) }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            signing,
            issuer,
            server,
        })
    }

    fn bearer(&self, sub: &str) -> TestResult<String> {
        self.bearer_with_writer(sub, None)
    }

    fn bearer_for_owner(&self, sub: &str, owner: Uuid) -> TestResult<String> {
        self.bearer_for_writer(
            sub,
            owner,
            proxiima_core::WriterAttribution {
                by: owner,
                via: None,
            },
        )
    }

    fn bearer_for_writer(
        &self,
        sub: &str,
        owner: Uuid,
        writer: proxiima_core::WriterAttribution,
    ) -> TestResult<String> {
        self.bearer_with_writer(sub, Some((owner, writer)))
    }

    fn bearer_with_writer(
        &self,
        sub: &str,
        owner: Option<(Uuid, proxiima_core::WriterAttribution)>,
    ) -> TestResult<String> {
        self.bearer_with_application(sub, owner, None)
    }

    fn bearer_with_application(
        &self,
        sub: &str,
        owner: Option<(Uuid, proxiima_core::WriterAttribution)>,
        application: Option<Value>,
    ) -> TestResult<String> {
        let extra = application.map(|application| ("application", application));
        self.bearer_with_claims(sub, owner, extra.as_slice())
    }

    /// A forwarder's credential for `owner` that vouches for the removal of
    /// a person, with `drop` as the signed drop event and `extra` beside it.
    fn bearer_removal(
        &self,
        owner: Uuid,
        drop: Option<&str>,
        extra: &[(&str, Value)],
    ) -> TestResult<String> {
        let writer = proxiima_core::WriterAttribution {
            by: owner,
            via: None,
        };
        let mut claims = vec![("vouch", json!("owner-removal"))];
        if let Some(drop) = drop {
            claims.push(("drop", json!(drop)));
        }
        claims.extend(extra.iter().cloned());
        self.bearer_with_claims(FORWARDER_SUB, Some((owner, writer)), &claims)
    }

    /// A forwarder's credential that says what `owner` is.
    fn bearer_of_kind(
        &self,
        owner: Uuid,
        kind: &str,
        writer: proxiima_core::WriterAttribution,
    ) -> TestResult<String> {
        let kind = [("owner_kind", json!(kind))];
        self.bearer_with_claims(FORWARDER_SUB, Some((owner, writer)), &kind)
    }

    /// A forwarder's credential for `owner` that also carries `vouch`.
    fn bearer_vouched(&self, owner: Uuid, vouch: Value) -> TestResult<String> {
        let writer = proxiima_core::WriterAttribution {
            by: owner,
            via: None,
        };
        self.bearer_with_claims(FORWARDER_SUB, Some((owner, writer)), &[("vouch", vouch)])
    }

    /// A forwarder's credential for `owner` that vouches for `owner-content`,
    /// with `extra` claims beside it.
    fn bearer_content(&self, owner: Uuid, extra: &[(&str, Value)]) -> TestResult<String> {
        let writer = proxiima_core::WriterAttribution {
            by: owner,
            via: None,
        };
        let mut claims = vec![("vouch", json!("owner-content"))];
        claims.extend(extra.iter().cloned());
        self.bearer_with_claims(FORWARDER_SUB, Some((owner, writer)), &claims)
    }

    fn bearer_with_claims(
        &self,
        sub: &str,
        owner: Option<(Uuid, proxiima_core::WriterAttribution)>,
        extra: &[(&str, Value)],
    ) -> TestResult<String> {
        let exp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 3600;
        let header = json!({"alg": "RS256", "kid": KID, "typ": "JWT"});
        let mut claims = json!({"iss": self.issuer, "aud": AUDIENCE, "sub": sub, "exp": exp});
        for (name, value) in extra {
            claims[*name] = value.clone();
        }
        if let Some((owner, writer)) = owner {
            claims["owner"] = json!(owner);
            claims["by"] = json!(writer.by);
            claims["via"] = json!(writer.via);
            if claims.get("read").is_none() {
                claims["read"] = json!("perspective");
            }
            if claims.get("goals").is_none() {
                claims["goals"] = json!("works");
            }
        }
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?)
        );
        let mut signature = vec![0; self.signing.public_modulus_len()];
        self.signing.sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            signing_input.as_bytes(),
            &mut signature,
        )?;
        Ok(format!(
            "Bearer {signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature)
        ))
    }
}

// --- one database, one issuer, two logins ----------------------------------

struct Stack {
    /// Dropped with the stack: the clone is the stack's to tear down.
    database: SplitRoleDb,
    idp: Idp,
    forwarder: Uuid,
    member: Uuid,
}

impl Stack {
    async fn new() -> Self {
        let database = clone_split_core_db("proxiima_spiice_host")
            .await
            .expect("PG required for tests");
        migrated_app::migrate::<(SpiiceHost,)>(database.platform_url())
            .await
            .expect("explicit migration before serving");
        let idp = Idp::start().await.expect("loopback identity provider");
        let person = |login| proxiima::UserId::of_login(&idp.issuer, login).into_inner();
        Self {
            database,
            forwarder: person(FORWARDER_SUB),
            member: person(MEMBER_SUB),
            idp,
        }
    }

    /// The deployment environment, with `overrides` replacing or adding
    /// entries.
    fn env(&self, overrides: &[(&str, &str)]) -> HashMap<String, String> {
        let mut env: HashMap<String, String> = [
            ("DATABASE_URL", self.database.runtime_url().to_owned()),
            ("PROXIIMA_STORE_NUMBER", "0".to_owned()),
            (
                "PROXIIMA_PLATFORM_DATABASE_URL",
                self.database.platform_url().to_owned(),
            ),
            ("PROXIIMA_MCP_BIND", "127.0.0.1:0".to_owned()),
            ("PROXIIMA_OIDC_ISSUER", self.idp.issuer.clone()),
            (
                "PROXIIMA_OIDC_JWKS_URI",
                format!("{}/jwks", self.idp.issuer),
            ),
            ("PROXIIMA_OIDC_AUDIENCE", AUDIENCE.to_owned()),
            ("PROXIIMA_PUBLIC_URL", PUBLIC_URL.to_owned()),
            ("PROXIIMA_OIDC_ALLOWED_SUBJECTS", MEMBER_SUB.to_owned()),
            ("PROXIIMA_FORWARDER_SUBJECTS", FORWARDER_SUB.to_owned()),
            ("PROXIIMA_FORWARDER_ROLE", "editor".to_owned()),
            ("PROXIIMA_REQUEST_HEADERS", TICKET_HEADER.to_owned()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
        for (key, value) in overrides {
            env.insert((*key).to_owned(), (*value).to_owned());
        }
        env
    }

    /// Boot exactly as a stock host does, with `env` as its only input.
    async fn boot(&self, overrides: &[(&str, &str)]) -> TestResult<(RunningProxiima, String)> {
        self.boot_app::<(SpiiceHost,)>(overrides).await
    }

    /// [`Self::boot`] composing `A` instead of the host alone.
    async fn boot_app<A: SpiiceApp + 'static>(
        &self,
        overrides: &[(&str, &str)],
    ) -> TestResult<(RunningProxiima, String)> {
        let env = self.env(overrides);
        let running = Proxiima::<A>::app()
            .from_lookup(move |key| env.get(key).cloned())
            .run()
            .await?;
        let addr = running.mcp_addr().ok_or("MCP listener did not bind")?;
        Ok((running, format!("http://{addr}")))
    }

    /// Register an ordinary group owner.
    async fn new_group(&self) -> TestResult<Uuid> {
        let group = Uuid::now_v7();
        let pool = sqlx::PgPool::connect(self.database.platform_url()).await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        proxiima_storage_pg::access::owner_registry::register_group(
            &mut tx,
            proxiima_core::GroupId::new(group),
        )
        .await?;
        tx.commit().await?;
        pool.close().await;
        Ok(group)
    }

    async fn new_person(&self) -> TestResult<Uuid> {
        let person = Uuid::now_v7();
        self.register_person(person).await?;
        Ok(person)
    }

    /// Register `person` as every write does first.
    async fn register_person(&self, person: Uuid) -> TestResult {
        let pool = sqlx::PgPool::connect(self.database.platform_url()).await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
            .execute(&mut *tx)
            .await?;
        proxiima_storage_pg::access::owner_registry::ensure_owner_row(
            &mut tx,
            &proxiima_core::OwnerId::new(person),
        )
        .await?;
        tx.commit().await?;
        pool.close().await;
        Ok(())
    }

    fn cleanup(self) {
        self.idp.server.abort();
        // The clone drops with `self`.
    }
}

fn group_key(group: Uuid) -> String {
    group.to_string()
}

// --- MCP over HTTP ---------------------------------------------------------

fn mcp_post(client: &reqwest::Client, base: &str, bearer: &str) -> reqwest::RequestBuilder {
    client
        .post(format!("{base}/mcp"))
        .header("Origin", "http://localhost")
        .header("Authorization", bearer)
        .header("MCP-Protocol-Version", "2025-03-26")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
}

async fn initialize(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    owner_key: Option<&str>,
) -> TestResult<reqwest::Response> {
    let mut request = mcp_post(client, base, bearer);
    if let Some(owner_key) = owner_key {
        request = request.header("X-Proxiima-Owner", owner_key);
    }
    Ok(request
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "spiice-host-test", "version": "0"}
            }
        }))
        .send()
        .await?)
}

/// Initialize and acknowledge; the session is bound to `owner_key`.
async fn open_session(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    owner_key: Option<&str>,
) -> TestResult<String> {
    let response = initialize(client, base, bearer, owner_key).await?;
    assert!(
        response.status().is_success(),
        "initialize as {owner_key:?}: {}",
        response.status()
    );
    let session = response
        .headers()
        .get("Mcp-Session-Id")
        .ok_or("missing Mcp-Session-Id")?
        .to_str()?
        .to_owned();
    sse_json(response).await?;
    let ack = mcp_post(client, base, bearer)
        .header("Mcp-Session-Id", &session)
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()
        .await?;
    assert!(ack.status().is_success(), "initialized: {}", ack.status());
    Ok(session)
}

/// Call the probe in `session`, sending `headers` with the call itself.
async fn call_probe(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    session: &str,
    headers: &[(&str, &str)],
) -> TestResult<Value> {
    let body = call_tool(
        client,
        base,
        bearer,
        session,
        &json!({"name": PROBE_TOOL, "arguments": {}}),
        headers,
    )
    .await?;
    assert_ne!(
        body["result"]["isError"],
        json!(true),
        "the probe itself must not fail: {body}"
    );
    tool_output(&body)
}

fn tool_output(body: &Value) -> TestResult<Value> {
    if let Some(structured) = body["result"].get("structuredContent") {
        return Ok(structured.clone());
    }
    let text = body["result"]["content"][0]["text"]
        .as_str()
        .ok_or_else(|| format!("probe returned no output: {body}"))?;
    Ok(serde_json::from_str(text)?)
}

async fn call_tool(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    session: &str,
    params: &Value,
    headers: &[(&str, &str)],
) -> TestResult<Value> {
    mcp_rpc(client, base, bearer, session, "tools/call", params, headers).await
}

async fn mcp_rpc(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    session: &str,
    method: &str,
    params: &Value,
    headers: &[(&str, &str)],
) -> TestResult<Value> {
    let mut request = mcp_post(client, base, bearer).header("Mcp-Session-Id", session);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request
        .json(&json!({
            "jsonrpc": "2.0", "id": 2, "method": method, "params": params,
        }))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "{method}: {}",
        response.status()
    );
    sse_json(response).await
}

async fn read_memory(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    session: &str,
    memory: &str,
) -> TestResult<Value> {
    let uri = format!("proxiima://memories?ids={memory}");
    let body = mcp_rpc(
        client,
        base,
        bearer,
        session,
        "resources/read",
        &json!({"uri":uri}),
        &[],
    )
    .await?;
    let text = body["result"]["contents"][0]["text"]
        .as_str()
        .ok_or_else(|| format!("memory resource returned no content: {body}"))?;
    Ok(serde_json::from_str(text)?)
}

async fn sse_json(response: reqwest::Response) -> TestResult<Value> {
    let text = response.text().await?;
    for data in text.lines().filter_map(|line| line.strip_prefix("data:")) {
        let data = data.trim();
        if data.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str(data) {
            return Ok(value);
        }
    }
    Err(format!("missing JSON SSE data in {text:?}").into())
}

// --- 1. the forwarded call -------------------------------------------------

/// A forwarder subject selects a Group it is no member of and holds the
/// configured role there; the call's allowlisted header reaches the tool and
/// nothing else does; a login that is not a forwarder cannot select
/// the same Group.
#[tokio::test]
async fn a_forwarded_call_reaches_the_tool_with_its_ticket_under_the_fixed_role() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack.boot(&[]).await?;
        let client = reqwest::Client::new();
        let group = stack.new_group().await?;
        let forwarder = stack.idp.bearer_for_owner(FORWARDER_SUB, group)?;

        let session = open_session(&client, &base, &forwarder, Some(&group_key(group))).await?;
        let listed = mcp_rpc(
            &client,
            &base,
            &forwarder,
            &session,
            "tools/list",
            &json!({}),
            &[],
        )
        .await?;
        let probe = listed["result"]["tools"]
            .as_array()
            .and_then(|tools| tools.iter().find(|tool| tool["name"] == PROBE_TOOL))
            .ok_or_else(|| format!("probe not listed: {listed}"))?;
        assert_eq!(
            probe["inputSchema"]["x-spiice-hint"], "probe",
            "a spiice's own x- keyword is served: {probe}"
        );
        let seen = call_probe(
            &client,
            &base,
            &forwarder,
            &session,
            &[(TICKET_HEADER, "t-123"), (SECRET_HEADER, "s-456")],
        )
        .await?;
        assert_eq!(seen["ticket"], "t-123", "{seen}");
        assert_eq!(seen["owner"], group_key(group), "{seen}");
        assert_eq!(
            seen["header_names"],
            json!([TICKET_HEADER]),
            "only the allowlisted header crosses: {seen}"
        );
        assert!(
            !seen.to_string().contains("s-456"),
            "a header outside the allowlist reached the tool: {seen}"
        );
        assert_eq!(
            seen["role"],
            format!("{:?}", ForwarderRole::Editor.role()),
            "the forwarder holds exactly PROXIIMA_FORWARDER_ROLE in the Group: {seen}"
        );
        assert_eq!(
            seen["editor_write_refusal"],
            Value::Null,
            "an editor forwarder may write the Group it selected: {seen}"
        );

        // The ticket belongs to the call, not to the session it rides.
        let unticketed = call_probe(&client, &base, &forwarder, &session, &[]).await?;
        assert_eq!(unticketed["ticket"], Value::Null, "{unticketed}");
        assert_eq!(unticketed["header_names"], json!([]), "{unticketed}");

        // A login that is not a forwarder: its token is good for its
        // own owner, and refused for the Group it does not belong to.
        let member = stack.idp.bearer_for_owner(MEMBER_SUB, group)?;
        open_session(&client, &base, &member, Some(&stack.member.to_string())).await?;
        let refused = initialize(&client, &base, &member, Some(&group_key(group))).await?;
        assert_eq!(
            refused.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "a non-forwarder must not select a Group it is not a member of"
        );

        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("forwarded call test failed");
}

/// Each call reads its own verified application payload through the facade,
/// including successive tokens on one session after forwarded-owner narrowing.
#[tokio::test]
async fn verified_application_claims_reach_each_spiice_call_on_the_same_session() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack.boot(&[]).await?;
        let client = reqwest::Client::new();
        let group = stack.new_group().await?;
        let writer = proxiima_core::WriterAttribution {
            by: Uuid::now_v7(),
            via: None,
        };
        let first = json!({"request": "first", "nested": {"enabled": true}});
        let second = json!({"request": "second", "nested": {"enabled": false}});
        let first_token = stack.idp.bearer_with_application(
            FORWARDER_SUB,
            Some((group, writer)),
            Some(first.clone()),
        )?;
        let second_token = stack.idp.bearer_with_application(
            FORWARDER_SUB,
            Some((group, writer)),
            Some(second.clone()),
        )?;
        let session = open_session(&client, &base, &first_token, Some(&group_key(group))).await?;
        for (token, expected) in [
            (&first_token, &first),
            (&second_token, &second),
            (&first_token, &first),
        ] {
            let seen = call_probe(
                &client,
                &base,
                token,
                &session,
                &[("x-application", "not-a-verified-claim")],
            )
            .await?;
            assert_eq!(&seen["application"], expected, "{seen}");
            assert_eq!(seen["owner"], group_key(group), "{seen}");
            assert_eq!(seen["principal"], stack.forwarder.to_string(), "{seen}");
            assert_eq!(seen["readable_owners"], json!([group_key(group)]), "{seen}");
            assert_eq!(seen["header_names"], json!([]), "{seen}");
        }
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("verified claims must remain local to each served request");
}

/// The role is the configured one, not a member's: with
/// `PROXIIMA_FORWARDER_ROLE=viewer` the same forwarder reads the Group but
/// the engine refuses it the write an editor forwarder is granted above.
#[tokio::test]
async fn a_viewer_forwarder_is_refused_the_write_an_editor_forwarder_gets() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack.boot(&[("PROXIIMA_FORWARDER_ROLE", "viewer")]).await?;
        let client = reqwest::Client::new();
        let group = stack.new_group().await?;
        let forwarder = stack.idp.bearer_for_owner(FORWARDER_SUB, group)?;

        let session = open_session(&client, &base, &forwarder, Some(&group_key(group))).await?;
        let seen = call_probe(
            &client,
            &base,
            &forwarder,
            &session,
            &[(TICKET_HEADER, "t-789")],
        )
        .await?;
        assert_eq!(seen["ticket"], "t-789", "{seen}");
        assert_eq!(
            seen["role"],
            format!("{:?}", ForwarderRole::Viewer.role()),
            "{seen}"
        );
        assert!(
            seen["editor_write_refusal"].is_string(),
            "a viewer forwarder must be refused an Editor write: {seen}"
        );

        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("viewer forwarder test failed");
}

async fn remember_and_read_writer(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    session: &str,
    owner: Uuid,
    body: &str,
    writer: proxiima_core::WriterAttribution,
) -> TestResult<String> {
    let arguments = json!({
        "title":"Forwarded personal memory", "body":body,
        "idempotency_key":format!("personal-{owner}")
    });
    let mut forged = arguments.clone();
    forged["by"] = json!(Uuid::nil());
    forged["via"] = json!(Uuid::nil());
    let refused = call_tool(
        client,
        base,
        token,
        session,
        &json!({"name":"core_remember","arguments":forged}),
        &[],
    )
    .await?;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let remembered = call_tool(
        client,
        base,
        token,
        session,
        &json!({"name":"core_remember","arguments":arguments}),
        &[
            ("x-proxiima-by", "00000000-0000-0000-0000-000000000000"),
            ("x-proxiima-via", "00000000-0000-0000-0000-000000000000"),
        ],
    )
    .await?;
    assert_ne!(remembered["result"]["isError"], true, "{remembered}");
    let output = tool_output(&remembered)?;
    assert_eq!(
        output["idempotent_replay"], false,
        "the refused call wrote nothing"
    );
    let memory = output["handle"]
        .as_str()
        .ok_or("missing remembered handle")?
        .to_owned();
    // Handles stay opaque: the existing read tool owns their parsing.
    let read = read_memory(client, base, token, session, &memory).await?;
    assert_eq!(read["missing"], json!([]), "{read}");
    assert_eq!(read["memories"].as_array().map(Vec::len), Some(1), "{read}");
    assert!(read.to_string().contains(body), "{read}");
    assert_eq!(read["memories"][0]["by"], json!(writer.by), "{read}");
    assert_eq!(
        read["memories"][0].get("via"),
        Some(&json!(writer.via)),
        "{read}"
    );
    let found = call_tool(
        client,
        base,
        token,
        session,
        &json!({"name":"core_search_memories","arguments":{
            "query":"personal private memory", "mode":"lexical", "kind":"Fact"
        }}),
        &[],
    )
    .await?;
    let found = tool_output(&found)?;
    assert_eq!(
        found["memories"].as_array().map(Vec::len),
        Some(1),
        "{found}"
    );
    assert_eq!(found["memories"][0]["by"], json!(writer.by), "{found}");
    let via = writer.via.map(|via| json!(via));
    assert_eq!(found["memories"][0].get("via"), via.as_ref(), "{found}");
    Ok(memory)
}

/// Real stock authentication, target-owner registry, scoped writes and RLS reads.
#[tokio::test]
async fn forwarded_owner_claim_reaches_personal_memory_and_isolates_every_request() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack.boot(&[]).await?;
        let client = reqwest::Client::new();
        let first = stack.new_person().await?;
        let second = stack.new_person().await?;
        let mut memories = Vec::new();
        for (owner, body) in [
            (first, "first personal private memory"),
            (second, "second personal private memory"),
        ] {
            let writer = proxiima_core::WriterAttribution {
                by: Uuid::now_v7(),
                via: (owner == first).then(Uuid::now_v7),
            };
            assert_ne!(writer.by, owner);
            assert_ne!(writer.by, stack.forwarder);
            let token = stack.idp.bearer_for_writer(FORWARDER_SUB, owner, writer)?;
            // No owner header: the verified claim is the mandatory selection.
            let session = open_session(&client, &base, &token, None).await?;
            let probe = call_probe(&client, &base, &token, &session, &[]).await?;
            assert_eq!(probe["owner"], owner.to_string());
            assert_eq!(probe["principal"], stack.forwarder.to_string());
            assert_eq!(probe["readable_owners"], json!([owner.to_string()]));
            assert_eq!(probe["role"], format!("{:?}", ForwarderRole::Editor.role()));
            assert_eq!(probe["may_manage"], false);
            let memory =
                remember_and_read_writer(&client, &base, &token, &session, owner, body, writer)
                    .await?;
            memories.push((token, session, memory, body));
        }
        let missing = stack.idp.bearer(FORWARDER_SUB)?;
        let refused = initialize(&client, &base, &missing, Some(&first.to_string())).await?;
        assert_eq!(
            refused.status(),
            StatusCode::UNAUTHORIZED,
            "a header cannot replace a claim"
        );
        let first_token = stack.idp.bearer_for_owner(FORWARDER_SUB, first)?;
        let conflict = initialize(&client, &base, &first_token, Some(&second.to_string())).await?;
        assert_eq!(
            conflict.status(),
            StatusCode::FORBIDDEN,
            "a header cannot replace the claimed owner"
        );
        let unknown_token = stack.idp.bearer_for_owner(FORWARDER_SUB, Uuid::now_v7())?;
        let unknown = initialize(&client, &base, &unknown_token, None).await?;
        assert_eq!(
            unknown.status(),
            StatusCode::UNAUTHORIZED,
            "an unknown owner grants nothing"
        );

        for index in 0..memories.len() {
            let (token, session, _, _) = &memories[index];
            let (_, _, other_memory, other_body) = &memories[1 - index];
            let foreign = read_memory(&client, &base, token, session, other_memory).await?;
            assert_eq!(
                foreign["memories"],
                json!([]),
                "other owner's memory was readable: {foreign}"
            );
            assert_eq!(foreign["missing"], json!([other_memory]), "{foreign}");
            assert!(
                !foreign.to_string().contains(other_body),
                "another owner's body escaped"
            );
        }
        // A session cannot retain one owner's authority under another claim.
        let mismatched = mcp_post(&client, &base, &memories[1].0)
            .header("Mcp-Session-Id", &memories[0].1)
            .json(&json!({"jsonrpc":"2.0","id":4,"method":"ping"}))
            .send()
            .await?;
        assert_eq!(mismatched.status(), StatusCode::NOT_FOUND);
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("personal forwarding must remain exactly claim-bound");
}

/// What the store holds `owner` as.
async fn registered_kind(stack: &Stack, owner: Uuid) -> TestResult<Option<String>> {
    let pool = sqlx::PgPool::connect(&stack.database.admin_url()).await?;
    let kind =
        sqlx::query_scalar("SELECT kind::text FROM proxiima_core.owners WHERE owner_id = $1")
            .bind(owner)
            .fetch_optional(&pool)
            .await?;
    pool.close().await;
    Ok(kind)
}

/// `Proxiima.OwnerAuthority.forwardedRegistration`: the first forwarded call
/// for a new person or group registers them as what the token says, before its
/// work, and an owner the store holds stays what they are.
#[tokio::test]
async fn a_first_forwarded_call_registers_its_owner() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack.boot(&[]).await?;
        let client = reqwest::Client::new();
        let writer = proxiima_core::WriterAttribution {
            by: Uuid::now_v7(),
            via: None,
        };
        let (person, group) = (Uuid::now_v7(), Uuid::now_v7());
        for (owner, said, held) in [
            (person, "person", "personal"),
            (group, "group", "group"),
            (person, "group", "personal"),
            (group, "person", "group"),
        ] {
            let token = stack.idp.bearer_of_kind(owner, said, writer)?;
            let session = open_session(&client, &base, &token, None).await?;
            let probe = call_probe(&client, &base, &token, &session, &[]).await?;
            assert_eq!(probe["readable_owners"], json!([owner.to_string()]));
            assert_eq!(probe["role"], format!("{:?}", ForwarderRole::Editor.role()));
            assert_eq!(probe["may_manage"], false);
            assert_eq!(
                registered_kind(&stack, owner).await?.as_deref(),
                Some(held),
                "a {held} called a {said}"
            );
        }
        for (owner, said) in [(person, "person"), (group, "group")] {
            let token = stack.idp.bearer_of_kind(owner, said, writer)?;
            let session = open_session(&client, &base, &token, None).await?;
            let body = format!("the private memory of a new {said}");
            remember_and_read_writer(&client, &base, &token, &session, owner, &body, writer)
                .await?;
        }
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("a first forwarded call");
}

/// A spiice's row that references its owner is accepted in the very first call
/// for a new person or group.
#[tokio::test]
async fn a_spiice_row_references_its_owner_in_the_first_call() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack.boot_app::<(SpiiceHost, KeepsOwnRows)>(&[]).await?;
        let pool = sqlx::PgPool::connect(&stack.database.admin_url()).await?;
        for statement in [
            "CREATE SCHEMA own_rows",
            "CREATE TABLE own_rows.note (owner_id uuid NOT NULL \
             REFERENCES proxiima_core.owners (owner_id))",
        ] {
            sqlx::query(statement).execute(&pool).await?;
        }
        let stranger = sqlx::query("INSERT INTO own_rows.note (owner_id) VALUES ($1)")
            .bind(Uuid::now_v7())
            .execute(&pool)
            .await;
        assert!(stranger.is_err(), "the reference holds");
        OWN_ROWS.set(pool.clone()).expect("one test sets it");

        let client = reqwest::Client::new();
        for (kind, held) in [("person", "personal"), ("group", "group")] {
            let owner = Uuid::now_v7();
            let writer = proxiima_core::WriterAttribution {
                by: owner,
                via: None,
            };
            let first = client
                .post(format!("{base}{OWN_ROW_PATH}"))
                .header(
                    "Authorization",
                    stack.idp.bearer_of_kind(owner, kind, writer)?,
                )
                .send()
                .await?;
            assert_eq!(first.status(), StatusCode::CREATED, "a new {kind}");
            assert_eq!(registered_kind(&stack, owner).await?.as_deref(), Some(held));
        }
        pool.close().await;
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("a spiice's row in the first call");
}

/// A person the owner erase removed stays removed: no later call registers
/// them, whether or not the store ever held them, and none writes for them.
#[tokio::test]
async fn a_removed_person_is_not_registered_again() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack.boot(&[]).await?;
        let client = reqwest::Client::new();
        let writer = proxiima_core::WriterAttribution {
            by: Uuid::now_v7(),
            via: None,
        };
        let (held, never_held) = (Uuid::now_v7(), Uuid::now_v7());
        let token = stack.idp.bearer_of_kind(held, "person", writer)?;
        let session = open_session(&client, &base, &token, None).await?;
        let body = "a memory that goes with its person";
        let memory =
            remember_and_read_writer(&client, &base, &token, &session, held, body, writer).await?;
        for removed in [held, never_held] {
            let kind = [("owner_kind", json!("person"))];
            let removal = stack.idp.bearer_removal(removed, Some("drop-1"), &kind)?;
            let (status, receipt) = owner_erase(&client, &base, &removal, json!({}), None).await?;
            assert_eq!(status, StatusCode::OK, "{receipt}");
        }

        let session = open_session(&client, &base, &token, None).await?;
        let read = read_memory(&client, &base, &token, &session, &memory).await?;
        assert_eq!(read["memories"], json!([]), "{read}");
        let again = json!({"name": "core_remember", "arguments": {
            "title": "Again", "body": "after the removal", "idempotency_key": "again"
        }});
        let refused = call_tool(&client, &base, &token, &session, &again, &[]).await?;
        assert_eq!(refused["result"]["isError"], true, "{refused}");
        assert!(refused.to_string().contains("is removed"), "{refused}");

        let token = stack.idp.bearer_of_kind(never_held, "person", writer)?;
        let refused = mcp_post(&client, &base, &token)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
            .await?;
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(registered_kind(&stack, never_held).await?, None);
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("a removed person stays removed");
}

// --- 2. health probes ------------------------------------------------------

/// With `PROXIIMA_HEALTH_ENDPOINTS=true` both probes answer 200 with no bearer
/// and under a Host the guard refuses everywhere else; `/mcp` still demands a
/// bearer. Without the variable there is no probe.
#[tokio::test]
async fn health_probes_answer_anonymously_across_hosts_only_when_enabled() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let client = reqwest::Client::new();

        let (running, base) = stack.boot(&[("PROXIIMA_HEALTH_ENDPOINTS", "true")]).await?;
        for path in ["/healthz", "/readyz"] {
            let plain = client.get(format!("{base}{path}")).send().await?;
            assert_eq!(plain.status(), reqwest::StatusCode::OK, "{path}");
            let foreign = client
                .get(format!("{base}{path}"))
                .header("Host", FOREIGN_HOST)
                .send()
                .await?;
            assert_eq!(
                foreign.status(),
                reqwest::StatusCode::OK,
                "{path} under a non-allowlisted Host"
            );
        }
        // The same Host is refused off the probes, the router fallback
        // included: the guard is live.
        for path in ["/mcp", "/not-a-real-route"] {
            let guarded = client
                .get(format!("{base}{path}"))
                .header("Host", FOREIGN_HOST)
                .send()
                .await?;
            assert_eq!(guarded.status(), reqwest::StatusCode::FORBIDDEN, "{path}");
        }
        let anonymous = client
            .post(format!("{base}/mcp"))
            .header("Content-Type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .send()
            .await?;
        assert_eq!(anonymous.status(), reqwest::StatusCode::UNAUTHORIZED);
        running.shutdown().await;

        let (running, base) = stack.boot(&[]).await?;
        let off = client.get(format!("{base}/healthz")).send().await?;
        assert_ne!(
            off.status(),
            reqwest::StatusCode::OK,
            "no probe without PROXIIMA_HEALTH_ENDPOINTS"
        );
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("health probe test failed");
}

// --- 3. the body limit -----------------------------------------------------

#[tokio::test]
async fn a_body_over_the_configured_limit_is_refused_413() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack
            .boot(&[("PROXIIMA_MAX_REQUEST_BODY_BYTES", "1024")])
            .await?;
        let client = reqwest::Client::new();
        let bearer = stack.idp.bearer(FORWARDER_SUB)?;

        let over = mcp_post(&client, &base, &bearer)
            .body(vec![b' '; 2048])
            .send()
            .await?;
        assert_eq!(over.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

        // Under the cap the request passes the guard and meets auth.
        let under = client
            .post(format!("{base}/mcp"))
            .header("Content-Type", "application/json")
            .body(vec![b' '; 512])
            .send()
            .await?;
        assert_eq!(under.status(), reqwest::StatusCode::UNAUTHORIZED);

        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("body limit test failed");
}

// --- public routes -------------------------------------------------------

/// A `mount_public_http` route answers without a bearer, under the same
/// listener guards as `/mcp`; `/mcp` and the `mount_http` route still demand
/// one.
#[tokio::test]
async fn a_public_route_answers_without_a_bearer_behind_the_listener_guards() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack
            .boot(&[("PROXIIMA_MAX_REQUEST_BODY_BYTES", "1024")])
            .await?;
        let client = reqwest::Client::new();
        let url = format!("{base}{PUBLIC_PATH}");

        let anonymous = client.get(&url).send().await?;
        assert_eq!(anonymous.status(), reqwest::StatusCode::OK);
        assert_eq!(anonymous.text().await?, "public");

        let foreign = client.get(&url).header("Host", FOREIGN_HOST).send().await?;
        assert_eq!(foreign.status(), reqwest::StatusCode::FORBIDDEN);

        let over = client.post(&url).body(vec![b' '; 2048]).send().await?;
        assert_eq!(over.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

        let mcp = client
            .post(format!("{base}/mcp"))
            .header("Content-Type", "application/json")
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .send()
            .await?;
        assert_eq!(mcp.status(), reqwest::StatusCode::UNAUTHORIZED);
        assert!(
            mcp.headers().contains_key(header::WWW_AUTHENTICATE),
            "a 401 on /mcp names the resource metadata"
        );
        let protected = client.get(format!("{base}{SLOW_PATH}")).send().await?;
        assert_eq!(protected.status(), reqwest::StatusCode::UNAUTHORIZED);

        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("public route test failed");
}

/// A public route on a path Proxiima already serves stops the boot and names
/// the path; it never answers in place of the protected route.
#[tokio::test]
async fn a_public_route_on_mcp_refuses_boot() {
    use futures::FutureExt as _;

    let stack = Stack::new().await;
    let boot = std::panic::AssertUnwindSafe(stack.boot_app::<(SpiiceHost, ShadowsMcp)>(&[]))
        .catch_unwind()
        .await;
    stack.cleanup();
    let Err(panic) = boot else {
        panic!("a public route on /mcp booted");
    };
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(
        message.contains("/mcp"),
        "the refusal names the path: {message}"
    );
}

// --- 4. SIGTERM drains -----------------------------------------------------

/// `until_shutdown_signal` returns `Ok(())` on SIGTERM — what a stock `main`
/// maps to exit 0 — after the request in flight completes, and the listener
/// accepts nothing afterwards.
///
/// This test's own SIGTERM listener is installed before anything else, so
/// the signal replaces the default (terminate) disposition for the whole
/// test process before the first one is sent.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_drains_the_request_in_flight_and_exits_ok() {
    use tokio::signal::unix::{SignalKind, signal};
    use tokio::time::{Instant, sleep, timeout};

    let mut terminate = signal(SignalKind::terminate()).expect("install SIGTERM listener");
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack.boot(&[]).await?;
        let addr = running.mcp_addr().ok_or("MCP listener did not bind")?;
        let group = stack.new_group().await?;
        let bearer = stack.idp.bearer_for_owner(FORWARDER_SUB, group)?;
        let owner = group_key(group);

        let in_flight = tokio::spawn({
            let url = format!("{base}{SLOW_PATH}");
            async move {
                let response = reqwest::Client::new()
                    .get(url)
                    .header("Authorization", bearer)
                    .header("X-Proxiima-Owner", owner)
                    .send()
                    .await?;
                let status = response.status();
                Ok::<_, reqwest::Error>((status, response.text().await?))
            }
        });
        let started = Instant::now() + Duration::from_secs(10);
        while !SLOW_STARTED.load(Ordering::SeqCst) {
            assert!(
                !in_flight.is_finished(),
                "the slow request ended before its handler ran"
            );
            assert!(Instant::now() < started, "the slow handler never started");
            sleep(Duration::from_millis(5)).await;
        }

        let drain = tokio::spawn(running.until_shutdown_signal());
        // The handler inside `until_shutdown_signal` registers on the task's
        // first poll, which may follow the first signal: repeat until it
        // lands.
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut in_flight_when_signalled = None;
        while !drain.is_finished() {
            assert!(
                Instant::now() < deadline,
                "SIGTERM never drained the runtime"
            );
            in_flight_when_signalled.get_or_insert(!in_flight.is_finished());
            let kill = std::process::Command::new("kill")
                .args(["-TERM", &std::process::id().to_string()])
                .status()?;
            assert!(kill.success(), "kill -TERM failed: {kill}");
            sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            in_flight_when_signalled,
            Some(true),
            "the first SIGTERM must land while the request is in flight"
        );
        timeout(Duration::from_secs(1), terminate.recv())
            .await
            .map_err(|_| "the process never received SIGTERM")?;

        let outcome = drain.await?;
        assert!(
            outcome.is_ok(),
            "SIGTERM is a clean shutdown (exit 0): {outcome:?}"
        );
        let (status, body) = in_flight.await??;
        assert_eq!(status, reqwest::StatusCode::OK, "in-flight request: {body}");
        assert_eq!(body, "drained");
        assert!(
            tokio::net::TcpStream::connect(addr).await.is_err(),
            "the listener still accepts after the drain"
        );
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("SIGTERM drain test failed");
}

// --- the home's retention erase --------------------------------------------

/// One note of `owner`'s notebook that happened at `at`.
async fn note_at(
    running: &RunningProxiima,
    owner: Uuid,
    notebook_id: Uuid,
    key: &str,
    at: time::OffsetDateTime,
) -> TestResult<proxiima_core::MemoryId> {
    let owner = proxiima_core::OwnerId::new(owner);
    let authz = proxiima_core::test_fixtures::authenticated_context(
        proxiima_core::AuthzContext::for_subject(owner.as_user(), proxiima::AuthPath::HostBearer),
    );
    let payload = proxiima_example::NoteV1 {
        notebook_id,
        key: key.to_owned(),
        body: format!("note {key}"),
        written_at: at,
    };
    Ok(running
        .host()
        .engine()
        .ingest_fact(
            &authz,
            proxiima_core::FactWrite::new(owner, "retention-route", &payload).observed_at(at),
        )
        .await?
        .memory_id)
}

async fn present(stack: &Stack, memory: proxiima_core::MemoryId) -> TestResult<bool> {
    let pool = sqlx::PgPool::connect(&stack.database.admin_url()).await?;
    let present: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM proxiima_core.memory WHERE t = $1)")
            .bind(memory.into_inner())
            .fetch_one(&pool)
            .await?;
    pool.close().await;
    Ok(present)
}

async fn retention_erase(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    cutoff: time::OffsetDateTime,
) -> TestResult<(StatusCode, Value)> {
    let schema = <proxiima_example::NoteV1 as proxiima_core::FactPayload>::SCHEMA_ID;
    retention_erase_of(client, base, bearer, schema, cutoff).await
}

async fn retention_erase_of(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    schema: &str,
    cutoff: time::OffsetDateTime,
) -> TestResult<(StatusCode, Value)> {
    let response = client
        .post(format!("{base}{}", proxiima::host::RETENTION_ERASE_PATH))
        .header("Authorization", bearer)
        .json(&json!({
            "schema_id": schema,
            "cutoff": cutoff.format(&time::format_description::well_known::Rfc3339)?,
        }))
        .send()
        .await?;
    let status = response.status();
    Ok((status, response.json().await.unwrap_or(Value::Null)))
}

/// The home's retention reaches a Spiice's store through the stock host: a
/// vouched forwarded call erases the vouched owner's aged series under the
/// host's own authority. An unvouched forwarded call (the forwarder's role
/// alone), an ordinary member and a vouch the host does not know erase
/// nothing.
#[tokio::test]
async fn the_host_route_erases_only_the_vouched_owners_aged_series() {
    let stack = Stack::new().await;
    migrated_app::migrate_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(
        stack.database.platform_url(),
    )
    .await;
    let result: TestResult = async {
        let (running, base) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;
        let client = reqwest::Client::new();
        let now = time::OffsetDateTime::now_utc();
        let cutoff = now - time::Duration::days(5);
        let pool = sqlx::PgPool::connect(&stack.database.admin_url()).await?;
        let mut seeded = Vec::new();
        for _ in 0..2 {
            let owner = stack.new_person().await?;
            let notebook = proxiima_example::testkit::register_notebook(
                &pool,
                &proxiima_core::test_fixtures::owner_scope_for_tests(&[
                    proxiima_core::OwnerId::new(owner),
                ]),
                proxiima_core::OwnerId::new(owner),
                "retention notebook",
            )
            .await
            .map_err(|err| err.to_string())?;
            let old = note_at(
                &running,
                owner,
                notebook,
                "old",
                now - time::Duration::days(10),
            )
            .await?;
            let new = note_at(
                &running,
                owner,
                notebook,
                "new",
                now - time::Duration::days(1),
            )
            .await?;
            seeded.push((owner, old, new));
        }
        pool.close().await;
        let [(vouched, vouched_old, vouched_new), (other, other_old, _)] = seeded[..] else {
            unreachable!("two owners were seeded");
        };

        for (who, bearer, expected) in [
            (
                "a forwarded call without the vouch",
                stack.idp.bearer_for_owner(FORWARDER_SUB, other)?,
                StatusCode::FORBIDDEN,
            ),
            (
                "a vouch this host does not know",
                stack.idp.bearer_vouched(other, json!("everything"))?,
                StatusCode::FORBIDDEN,
            ),
            (
                "an ordinary member",
                stack.idp.bearer(MEMBER_SUB)?,
                StatusCode::FORBIDDEN,
            ),
        ] {
            let (status, body) = retention_erase(&client, &base, &bearer, cutoff).await?;
            assert_eq!(status, expected, "{who}: {body}");
        }
        assert!(present(&stack, other_old).await?, "a refused call erased");

        let bearer = stack.idp.bearer_vouched(vouched, json!("retention"))?;
        let (status, body) =
            retention_erase(&client, &base, &bearer, now + time::Duration::days(1)).await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "a cutoff in the future: {body}"
        );
        assert!(
            present(&stack, vouched_new).await?,
            "a refused cutoff erased"
        );
        let (status, body) = retention_erase(&client, &base, &bearer, cutoff).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["owner"], vouched.to_string(), "{body}");
        assert_eq!(body["series_erased"], 1, "{body}");
        assert!(!present(&stack, vouched_old).await?, "the aged note goes");
        assert!(
            present(&stack, vouched_new).await?,
            "the younger note stays"
        );
        assert!(
            present(&stack, other_old).await?,
            "another owner's note stays"
        );
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("the retention route");
}

/// The route ages out no core schema, conversation turns included: the host
/// that asks says nothing about the conversations it keeps
/// (`Proxiima.ErasureExport.no_turn_is_erased_by_age_alone`).
#[tokio::test]
async fn the_host_route_erases_no_core_schema() {
    let stack = Stack::new().await;
    migrated_app::migrate_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(
        stack.database.platform_url(),
    )
    .await;
    let result: TestResult = async {
        let (running, base) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;
        let client = reqwest::Client::new();
        let now = time::OffsetDateTime::now_utc();
        let person = stack.new_person().await?;
        let turn = proxiima_core::UtteranceV1 {
            speaker: proxiima_core::Speaker::User,
            conversation_id: "harbour".into(),
            text: "said ten days ago".into(),
        };
        let write = proxiima_core::FactWrite::new(
            proxiima_core::OwnerId::new(person),
            "retention-route",
            &turn,
        )
        .observed_at(now - time::Duration::days(10));
        let authz = proxiima::testkit::personal_authz(proxiima_core::UserId::new(person));
        let said = running.host().engine().ingest_fact(&authz, write).await?;
        let bearer = stack.idp.bearer_vouched(person, json!("retention"))?;
        let cutoff = now - time::Duration::days(5);
        for schema in ["core/utterance-v1", "core/agent-note-v1"] {
            let (status, body) =
                retention_erase_of(&client, &base, &bearer, schema, cutoff).await?;
            assert_eq!(status, StatusCode::FORBIDDEN, "{schema}: {body}");
        }
        assert!(present(&stack, said.memory_id).await?, "the turn stays");
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("the retention route");
}

// --- the home's erase of a removed person -----------------------------------

async fn owner_erase(
    client: &reqwest::Client,
    base: &str,
    bearer: &str,
    body: Value,
    selected: Option<Uuid>,
) -> TestResult<(StatusCode, Value)> {
    let mut request = client
        .post(format!("{base}{}", proxiima::host::OWNER_ERASE_PATH))
        .header("Authorization", bearer)
        .json(&body);
    if let Some(owner) = selected {
        request = request.header("X-Proxiima-Owner", owner.to_string());
    }
    let response = request.send().await?;
    let status = response.status();
    Ok((status, response.json().await.unwrap_or(Value::Null)))
}

/// A person's note in their own notebook, as the person wrote it.
async fn own_note(
    stack: &Stack,
    running: &RunningProxiima,
    person: Uuid,
) -> TestResult<proxiima_core::MemoryId> {
    let pool = sqlx::PgPool::connect(&stack.database.admin_url()).await?;
    let notebook = proxiima_example::testkit::register_notebook(
        &pool,
        &proxiima_core::test_fixtures::owner_scope_for_tests(&[proxiima_core::OwnerId::new(
            person,
        )]),
        proxiima_core::OwnerId::new(person),
        "removal notebook",
    )
    .await
    .map_err(|err| err.to_string())?;
    pool.close().await;
    note_at(
        running,
        person,
        notebook,
        "own",
        time::OffsetDateTime::now_utc(),
    )
    .await
}

/// The home erases a removed person in a Spiice's store through the stock
/// host: the vouched call erases the person's rows and answers the receipt;
/// a second call and a call for a person the store never held answer zero
/// counts; and the store refuses a later write for either.
#[tokio::test]
async fn the_owner_erase_route_erases_a_removed_person_and_keeps_them_removed() {
    let stack = Stack::new().await;
    migrated_app::migrate_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(
        stack.database.platform_url(),
    )
    .await;
    let result: TestResult = async {
        let (running, base) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;
        let client = reqwest::Client::new();
        let person = stack.new_person().await?;
        let other = stack.new_person().await?;
        let note = own_note(&stack, &running, person).await?;
        let others_note = own_note(&stack, &running, other).await?;

        let bearer = stack.idp.bearer_removal(person, Some("drop-1"), &[])?;
        let (status, body) = owner_erase(&client, &base, &bearer, json!({}), None).await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["owner"], person.to_string(), "{body}");
        assert_eq!(body["drop_event_id"], "drop-1", "{body}");
        assert_eq!(body["counts"]["memories"], 1, "{body}");
        assert_eq!(body["objects_pending"], 0, "{body}");
        assert!(!present(&stack, note).await?, "the person's note goes");
        assert!(
            present(&stack, others_note).await?,
            "another person's note stays"
        );

        let (status, body) = owner_erase(&client, &base, &bearer, json!({}), None).await?;
        assert_eq!(status, StatusCode::OK, "a second call: {body}");
        assert_eq!(body["counts"]["memories"], 0, "{body}");

        let stranger = Uuid::now_v7();
        let bearer = stack.idp.bearer_removal(stranger, Some("drop-2"), &[])?;
        let (status, body) = owner_erase(&client, &base, &bearer, json!({}), None).await?;
        assert_eq!(status, StatusCode::OK, "a person never held: {body}");
        assert_eq!(body["counts"]["memories"], 0, "{body}");

        for removed in [person, stranger] {
            assert!(
                stack.register_person(removed).await.is_err(),
                "the store refuses a write for a removed person"
            );
        }
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("the owner erase route");
}

/// Each call that is not the home's vouched removal of the bound person is
/// refused before the erase reads anything, and erases nothing.
#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one row per refusal the route owes")]
async fn the_owner_erase_route_refuses_every_call_but_the_vouched_removal() {
    let stack = Stack::new().await;
    migrated_app::migrate_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(
        stack.database.platform_url(),
    )
    .await;
    let result: TestResult = async {
        let (running, base) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;
        let client = reqwest::Client::new();
        let person = stack.new_person().await?;
        let other = stack.new_person().await?;
        let group = stack.new_group().await?;
        let note = own_note(&stack, &running, person).await?;
        let writer = proxiima_core::WriterAttribution {
            by: person,
            via: None,
        };
        let removal =
            |extra: &[(&str, Value)]| stack.idp.bearer_removal(person, Some("drop-1"), extra);
        let oversized = "d".repeat(129);

        for (who, bearer, body, selected, expected) in [
            (
                "no forwarded owner",
                stack.idp.bearer(MEMBER_SUB)?,
                json!({}),
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "no vouch",
                stack.idp.bearer_for_owner(FORWARDER_SUB, person)?,
                json!({}),
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "a retention vouch",
                stack.idp.bearer_with_claims(
                    FORWARDER_SUB,
                    Some((person, writer)),
                    &[("vouch", json!("retention")), ("drop", json!("drop-1"))],
                )?,
                json!({}),
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "an unknown vouch",
                stack.idp.bearer_vouched(person, json!("everything"))?,
                json!({}),
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "no drop",
                stack.idp.bearer_removal(person, None, &[])?,
                json!({}),
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "an empty drop",
                stack.idp.bearer_removal(person, Some(""), &[])?,
                json!({}),
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "an oversized drop",
                stack.idp.bearer_removal(person, Some(&oversized), &[])?,
                json!({}),
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "a body other than {}",
                removal(&[])?,
                json!({"cutoff": "now"}),
                None,
                StatusCode::BAD_REQUEST,
            ),
            (
                "a body that is an array",
                removal(&[])?,
                json!([]),
                None,
                StatusCode::BAD_REQUEST,
            ),
            (
                "a request bound to another owner",
                removal(&[])?,
                json!({}),
                Some(other),
                StatusCode::FORBIDDEN,
            ),
            (
                "another audience",
                removal(&[("aud", json!("another-store"))])?,
                json!({}),
                None,
                StatusCode::UNAUTHORIZED,
            ),
            (
                "another issuer",
                removal(&[("iss", json!("https://issuer.invalid"))])?,
                json!({}),
                None,
                StatusCode::UNAUTHORIZED,
            ),
            (
                "a group owner",
                stack.idp.bearer_removal(group, Some("drop-1"), &[])?,
                json!({}),
                None,
                StatusCode::CONFLICT,
            ),
        ] {
            let (status, body) = owner_erase(&client, &base, &bearer, body, selected).await?;
            assert_eq!(status, expected, "{who}: {body}");
            assert!(present(&stack, note).await?, "{who} erased the note");
        }

        let (status, body) = retention_erase(
            &client,
            &base,
            &removal(&[])?,
            time::OffsetDateTime::now_utc(),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a removal on the retention route: {body}"
        );
        assert!(
            present(&stack, note).await?,
            "the retention route erased the note"
        );
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("the owner erase refusals");
}

/// A credential for an owner the store does not hold and the token says no more
/// of is refused at the MCP edge, the retention route and a spiice route. The
/// owner erase takes it, as the owner content routes do
/// (`the_owner_content_read_handles_unseen_owners_goals_only_and_pending_purge_debt`).
#[tokio::test]
async fn an_unregistered_owner_reaches_no_route_but_the_owner_routes() {
    let stack = Stack::new().await;
    let result: TestResult = async {
        let (running, base) = stack.boot(&[]).await?;
        let client = reqwest::Client::new();
        let stranger = Uuid::now_v7();
        for bearer in [
            stack.idp.bearer_for_owner(FORWARDER_SUB, stranger)?,
            stack.idp.bearer_removal(stranger, Some("drop-1"), &[])?,
        ] {
            let response = mcp_post(&client, &base, &bearer)
                .json(&json!({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {},
                        "clientInfo": {"name": "test", "version": "1"},
                    },
                }))
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "the MCP edge");
            let response = client
                .get(format!("{base}{SLOW_PATH}"))
                .header("Authorization", &bearer)
                .send()
                .await?;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "a spiice route"
            );
            let (status, body) =
                retention_erase(&client, &base, &bearer, time::OffsetDateTime::now_utc()).await?;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "the retention route: {body}"
            );
        }
        let bearer = stack.idp.bearer_removal(stranger, Some("drop-1"), &[])?;
        let (status, body) = owner_erase(&client, &base, &bearer, json!({}), None).await?;
        assert_eq!(status, StatusCode::OK, "the owner erase route: {body}");
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("an unregistered owner");
}

/// A spiice tool's context for `person`, as the host hands it to a tool.
fn tool_ctx_for(running: &RunningProxiima, person: Uuid) -> proxiima::ToolCtx {
    let owner = proxiima_core::OwnerId::new(person);
    let authz = proxiima_core::test_fixtures::authenticated_context(
        proxiima_core::AuthzContext::for_subject(owner.as_user(), proxiima::AuthPath::HostBearer),
    );
    proxiima::ToolCtx::new(
        owner,
        authz,
        running.host().services().clone(),
        proxiima::ToolCaller::new("test", "test", "0"),
        running.host().engine().clone(),
    )
}

/// A notebook insert on the spiice's own table, committed.
async fn spiice_write(ctx: proxiima::ToolCtx, person: Uuid) -> Result<(), ToolError> {
    let mut transaction = proxiima::spiice::owner_transaction(&ctx).await?;
    transaction
        .execute(
            sqlx::query(
                "INSERT INTO proxiima_example.notebooks (notebook_id, owner_id, name)
                 VALUES ($1, $2, $3)",
            )
            .bind(Uuid::now_v7())
            .bind(person)
            .bind("after the removal"),
        )
        .await?;
    transaction.commit().await?;
    Ok(())
}

fn assert_removed(result: &Result<(), ToolError>, who: &str) {
    assert!(
        matches!(
            result,
            Err(ToolError::Storage(proxiima_core::StorageError::Refused {
                rule: proxiima_core::StorageRule::OwnerRemoved,
                ..
            }))
        ),
        "{who}: {result:?}"
    );
}

/// Waits until `waiters` requests for the owner fence of `owner` queue.
async fn wait_for_fence_waiters(pool: &sqlx::PgPool, owner: Uuid, waiters: i64) -> TestResult {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "WITH k AS (SELECT hashtextextended('proxiima-owner-fence:' || $1::text, 0) AS key)
                 SELECT count(*)::bigint FROM pg_locks l CROSS JOIN k
                  WHERE l.locktype = 'advisory' AND NOT l.granted
                    AND l.classid::bigint = ((k.key >> 32) & 4294967295)
                    AND l.objid::bigint = (k.key & 4294967295)",
            )
            .bind(owner)
            .fetch_one(pool)
            .await?;
            if waiting >= waiters {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok(())
}

/// A spiice's owner transaction holds the person's owner fence shared: one
/// that waits for the erase and one begun after it are both refused.
#[tokio::test]
async fn a_spiice_transaction_for_a_removed_person_is_refused() {
    let stack = Stack::new().await;
    migrated_app::migrate_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(
        stack.database.platform_url(),
    )
    .await;
    let result: TestResult = async {
        let (running, base) = stack
            .boot_app::<(SpiiceHost, proxiima_example::ExampleSpiice)>(&[])
            .await?;
        let client = reqwest::Client::new();
        let person = stack.new_person().await?;
        let pool = sqlx::PgPool::connect(&stack.database.admin_url()).await?;
        let mut holder = pool.acquire().await?;
        sqlx::query("SELECT pg_advisory_lock_shared(hashtextextended('proxiima-owner-fence:' || $1::text, 0))")
            .bind(person)
            .execute(&mut *holder)
            .await?;

        let bearer = stack.idp.bearer_removal(person, Some("drop-1"), &[])?;
        let erase = {
            let (client, base) = (client.clone(), base.clone());
            tokio::spawn(async move { owner_erase(&client, &base, &bearer, json!({}), None).await.map_err(|err| err.to_string()) })
        };
        wait_for_fence_waiters(&pool, person, 1).await?;
        let waiting = tokio::spawn(spiice_write(tool_ctx_for(&running, person), person));
        wait_for_fence_waiters(&pool, person, 2).await?;
        sqlx::query("SELECT pg_advisory_unlock_shared(hashtextextended('proxiima-owner-fence:' || $1::text, 0))")
            .bind(person)
            .execute(&mut *holder)
            .await?;

        let (status, body) = erase.await??;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_removed(&waiting.await?, "a transaction waiting for the erase");
        assert_removed(
            &spiice_write(tool_ctx_for(&running, person), person).await,
            "a transaction begun after the erase",
        );
        drop(holder);
        pool.close().await;
        running.shutdown().await;
        Ok(())
    }
    .await;
    stack.cleanup();
    result.expect("a spiice transaction for a removed person");
}
