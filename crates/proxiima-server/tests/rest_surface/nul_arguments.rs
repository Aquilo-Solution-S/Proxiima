//! Compare the actual MCP handler over HTTP with the real REST router.
//! The registered fixture tool has no storage or external provider effects.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::{Method, StatusCode, header};
use proxiima_core::catalog::ToolEffect;
use proxiima_core::{AuthError, AuthPath, Authenticator, AuthzContext, Credentials};
use proxiima_core::{Tool, ToolCtx, ToolError};
use proxiima_server::{EdgeAuth, ToolHost};
use serde_json::{Value, json};

use super::{Answer, AuthContext, SpiiceRegistry, SpiiceServices, app, call};

#[path = "../common/mod.rs"]
mod common;

const TOOL: &str = "proxiima-nul_echo";
static INVOCATIONS: AtomicUsize = AtomicUsize::new(0);
pub(super) type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct EchoArgs {
    /// Any JSON value, so nested argument validation remains the shared seam's job.
    payload: Value,
}

struct EchoTool;

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct EchoOutput {
    payload: Value,
}

impl Tool for EchoTool {
    const OPEN_WORLD: bool = false;
    const TITLE: &'static str = "Test tool";
    const NAME: &'static str = TOOL;
    const DESCRIPTION: &'static str = "Return the fixture argument without storage access.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::ReadOnly);
    type Args = EchoArgs;
    type Output = EchoOutput;

    fn call(
        _ctx: ToolCtx,
        args: EchoArgs,
    ) -> futures_util::future::BoxFuture<'static, Result<Self::Output, ToolError>> {
        Box::pin(async move {
            INVOCATIONS.fetch_add(1, Ordering::SeqCst);
            Ok(EchoOutput {
                payload: args.payload,
            })
        })
    }
}

#[derive(Debug)]
struct FixtureAuth(AuthzContext);

#[async_trait::async_trait]
impl Authenticator for FixtureAuth {
    async fn authenticate(&self, credentials: &Credentials) -> Result<AuthzContext, AuthError> {
        match credentials {
            Credentials::Bearer(token) if token == "host-token" => Ok(self.0.clone()),
            Credentials::Bearer(_) => Err(AuthError::InvalidCredentials),
        }
    }
}

struct ServerGuard(Option<common::ServeHandle>);

impl Drop for ServerGuard {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

impl ServerGuard {
    async fn stop(mut self) {
        let task = self.0.take().expect("server task");
        task.abort();
        let _ = task.await;
    }
}

struct Observation {
    name: &'static str,
    invalid: bool,
    payload: Value,
    mcp: Value,
    mcp_calls: usize,
    rest: Vec<(Method, Answer, usize)>,
}

/// One host behind both transports: a real `/mcp` session over HTTP and the
/// REST router.
pub(super) struct Surfaces {
    server: ServerGuard,
    client: reqwest::Client,
    url: String,
    session: String,
    router: axum::Router,
    ctx: AuthContext,
}

impl Surfaces {
    pub(super) async fn start(registry: SpiiceRegistry) -> TestResult<Self> {
        let host = ToolHost::from_engine(
            proxiima_core::test_fixtures::rejecting_engine(Arc::new(
                registry.freeze_or_panic_for_tests(),
            )),
            SpiiceServices::default(),
        );
        let owner = common::nil_owner();
        let authz = AuthzContext::single_owner(&owner, AuthPath::HostBearer);
        let ctx = AuthContext {
            owner,
            authz: authz.clone(),
        };
        let router = app(host.clone());
        let auth = EdgeAuth::headless().with_host(Arc::new(FixtureAuth(authz)));
        let (task, address) = common::serve_loopback(
            host,
            Arc::new(auth),
            proxiima_core::RevalidationConfig::default(),
        )
        .await?;
        let server = ServerGuard(Some(task));
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?;
        let url = format!("http://{address}/mcp");
        let session = common::initialize(&client, &url, "Bearer host-token").await?;
        common::initialized(&client, &url, &session, "Bearer host-token").await?;
        Ok(Self {
            server,
            client,
            url,
            session,
            router,
            ctx,
        })
    }

    pub(super) async fn mcp(&self, method: &str, params: Value) -> TestResult<Value> {
        common::post_rpc(
            &self.client,
            &self.url,
            Some(&self.session),
            "Bearer host-token",
            json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params}),
        )
        .await
    }

    pub(super) async fn rest(&self, method: Method, path: &str, body: Option<Value>) -> Answer {
        call(&self.router, method, path, &self.ctx, body).await
    }

    pub(super) async fn stop(self) {
        self.server.stop().await;
    }
}

async fn observe_transports() -> TestResult<Vec<Observation>> {
    let mut registry = SpiiceRegistry::new();
    registry.add_tool_or_panic_for_tests::<EchoTool>("proxiima-nul");
    let surfaces = Surfaces::start(registry).await?;
    let result = async {
        let mut observations = Vec::new();
        for (name, invalid, payload) in [
            ("string", true, json!("before\0after")),
            (
                "array",
                true,
                json!(["ordinary", {"nested": ["bad\0value"]}]),
            ),
            (
                "object key",
                true,
                json!({"nested": {"bad\0key": "ordinary"}}),
            ),
            ("ordinary string", false, json!("ordinary é text \\u0000")),
            (
                "ordinary values",
                false,
                json!([true, false, 1, 1.5, null, {"nested": ["ok"]}]),
            ),
        ] {
            let args = json!({"payload": payload});
            let before = INVOCATIONS.load(Ordering::SeqCst);
            let mcp = surfaces
                .mcp("tools/call", json!({"name": TOOL, "arguments": args}))
                .await?;
            let mcp_calls = INVOCATIONS.load(Ordering::SeqCst) - before;
            let mut rest = Vec::new();
            for method in [Method::POST, Method::QUERY] {
                let before = INVOCATIONS.load(Ordering::SeqCst);
                let answer = surfaces
                    .rest(
                        method.clone(),
                        &format!("/v1/tools/{TOOL}"),
                        Some(args.clone()),
                    )
                    .await;
                rest.push((method, answer, INVOCATIONS.load(Ordering::SeqCst) - before));
            }
            observations.push(Observation {
                name,
                invalid,
                payload,
                mcp,
                mcp_calls,
                rest,
            });
        }
        Ok(observations)
    }
    .await;
    surfaces.stop().await;
    result
}

#[tokio::test]
async fn rest_and_mcp_reject_nul_arguments_before_tool_invocation() {
    let observations = tokio::time::timeout(Duration::from_secs(30), observe_transports())
        .await
        .expect("bounded transport fixture")
        .expect("actual MCP handshake and REST requests complete");
    // All observations and listener cleanup precede the expected RED assertion.
    for observed in &observations {
        let rest: Vec<_> = observed
            .rest
            .iter()
            .map(|(method, answer, calls)| (method.as_str(), answer.status.as_u16(), calls))
            .collect();
        eprintln!(
            "NUL parity {}: mcp={} mcp_calls={} rest={rest:?}",
            observed.name, observed.mcp, observed.mcp_calls
        );
        if observed.invalid {
            assert_eq!(
                observed.mcp["result"]["isError"], true,
                "{} MCP class",
                observed.name
            );
            assert!(
                observed.mcp["result"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|message| message.contains("NUL (U+0000)"))
            );
            assert_eq!(observed.mcp_calls, 0, "MCP rejects before invocation");
        } else {
            assert!(observed.mcp.get("error").is_none(), "normal MCP input");
            assert_eq!(
                observed.mcp["result"]["structuredContent"],
                json!({"payload": observed.payload})
            );
            assert_eq!(observed.mcp_calls, 1);
            for (_, answer, calls) in &observed.rest {
                assert_eq!(answer.status, StatusCode::OK);
                assert_eq!(answer.json(), json!({"payload": observed.payload}));
                assert_eq!(*calls, 1);
            }
        }
    }
    for observed in observations.iter().filter(|observed| observed.invalid) {
        for (method, answer, calls) in &observed.rest {
            assert_eq!(
                answer.status,
                StatusCode::BAD_REQUEST,
                "{} {method}",
                observed.name
            );
            assert_eq!(
                answer.header(header::CONTENT_TYPE),
                Some("application/problem+json")
            );
            assert_eq!(
                answer.header(header::CACHE_CONTROL),
                Some("private, no-store")
            );
            assert!(
                answer.json()["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("NUL (U+0000)"))
            );
            assert_eq!(*calls, 0, "REST rejects before invocation");
        }
    }
}
