//! External MCP session compatibility coverage for long-running tool calls.

use crate::setup_error;
use setup_error::described;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use proxiima::spiice::{NamedMigrator, SpiiceBundle, SpiiceRegistry, SpiiceRegistryError};
use proxiima::{
    AppInfo, AuthzContext, HostTool, HostTools, Proxiima, RunningProxiima, ServedSurface,
    SpiiceApp, ToolCall, ToolEffect, ToolReply,
};
use proxiima_core::{AuthError, AuthPath, Authenticator, Credentials, ToolError, UserId};
use proxiima_pg_testkit::SplitRoleDb;
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore};
use uuid::Uuid;

use crate::migrated_app;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const TOKEN: &str = "host-token";
const GATE_TOOL: &str = "host_gate";

/// The idle timeout of these tests: short enough to keep them quick, long
/// enough that the heartbeat (idle / 2) leaves a margin on a loaded runner.
const IDLE: Duration = Duration::from_secs(1);
/// Several idle timeouts, so the session's idle timer has certainly run.
const PAST_IDLE: Duration = Duration::from_secs(4);
/// The longest any step may take before the test fails.
const WAIT: Duration = Duration::from_secs(30);

/// Await `step`, or fail after [`WAIT`] saying what did not happen.
async fn within<F: Future>(missed: &str, step: F) -> TestResult<F::Output> {
    tokio::time::timeout(WAIT, step)
        .await
        .map_err(|_| format!("{missed} within {WAIT:?}").into())
}

struct HostApp;

impl SpiiceBundle for HostApp {
    fn register(_: &mut SpiiceRegistry) -> Result<(), SpiiceRegistryError> {
        Ok(())
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for HostApp {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "mcp-host-surface",
            title: "mcp-host-surface",
            version: "0",
        }
    }
}

/// A tool call that runs until the test releases it, so the call's length is
/// set by the test's barrier rather than by a sleep racing the idle timeout.
#[derive(Debug)]
struct GateTools {
    entered: Notify,
    release: Semaphore,
}

impl GateTools {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Notify::new(),
            release: Semaphore::new(0),
        })
    }
}

#[async_trait]
impl HostTools for GateTools {
    async fn list(&self, _auth: &proxiima::AuthContext) -> Result<Vec<HostTool>, ToolError> {
        Ok(vec![
            HostTool::new(
                GATE_TOOL,
                "Run until released, then answer.",
                json!({"type": "object"}),
                ToolEffect::ReadOnly,
                false,
            )
            .with_output_schema(json!({"type": "object"})),
        ])
    }

    async fn call(&self, _call: ToolCall) -> Result<ToolReply, ToolError> {
        self.entered.notify_one();
        self.release
            .acquire()
            .await
            .map_err(|err| ToolError::Other(err.to_string()))?
            .forget();
        Ok(ToolReply::Structured(json!({"released": true})))
    }
}

struct StubAuth {
    subject: UserId,
}

#[async_trait]
impl Authenticator for StubAuth {
    async fn authenticate(&self, credentials: &Credentials) -> Result<AuthzContext, AuthError> {
        match credentials {
            Credentials::Bearer(token) if token == TOKEN => Ok(AuthzContext::for_subject(
                self.subject,
                AuthPath::HostBearer,
            )),
            Credentials::Bearer(_) => Err(AuthError::InvalidCredentials),
        }
    }
}

fn mcp_post(client: &reqwest::Client, base: &str, subject: UserId) -> reqwest::RequestBuilder {
    client
        .post(format!("{base}/mcp"))
        .header("Origin", "http://localhost")
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header(
            "X-Proxiima-Owner",
            proxiima_server::owner_key(proxiima_core::OwnerId::from(subject)),
        )
        .header("MCP-Protocol-Version", "2025-03-26")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
}

async fn sse_json(response: reqwest::Response) -> TestResult<Value> {
    let text = within("the SSE response did not end", response.text()).await??;
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .find_map(|data| serde_json::from_str(data.trim()).ok())
        .ok_or_else(|| format!("missing JSON SSE data in {text:?}").into())
}

/// Read an SSE response as it arrives, handing each JSON message to
/// `on_message` before the next is read, until the stream ends.
async fn sse_stream(
    mut response: reqwest::Response,
    mut on_message: impl FnMut(&Value),
) -> TestResult<Vec<Value>> {
    let mut pending = String::new();
    let mut messages = Vec::new();
    let read = async {
        while let Some(chunk) = response.chunk().await? {
            pending.push_str(std::str::from_utf8(&chunk)?);
            while let Some(end) = pending.find('\n') {
                let line: String = pending.drain(..=end).collect();
                if let Some(message) = line
                    .strip_prefix("data:")
                    .and_then(|data| serde_json::from_str::<Value>(data.trim()).ok())
                {
                    on_message(&message);
                    messages.push(message);
                }
            }
        }
        TestResult::Ok(messages)
    };
    within("the SSE stream did not end", read).await?
}

async fn open_session(client: &reqwest::Client, base: &str, subject: UserId) -> TestResult<String> {
    let initialize = mcp_post(client, base, subject)
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "host-surface-test", "version": "0"}
            }
        }))
        .send();
    let response = within("initialize was not answered", initialize).await??;
    assert!(response.status().is_success(), "{}", response.status());
    let session = response
        .headers()
        .get("Mcp-Session-Id")
        .ok_or("missing Mcp-Session-Id")?
        .to_str()?
        .to_owned();
    sse_json(response).await?;
    let initialized = mcp_post(client, base, subject)
        .header("Mcp-Session-Id", &session)
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send();
    let ack = within("notifications/initialized was not answered", initialized).await??;
    assert!(ack.status().is_success(), "{}", ack.status());
    Ok(session)
}

fn gate_call(meta: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
           "params": {"name": GATE_TOOL, "arguments": {}, "_meta": meta}})
}

async fn post_gate_call(
    client: &reqwest::Client,
    base: &str,
    subject: UserId,
    meta: &Value,
) -> TestResult<(String, reqwest::Response)> {
    let session = open_session(client, base, subject).await?;
    let call = mcp_post(client, base, subject)
        .header("Mcp-Session-Id", &session)
        .json(&gate_call(meta))
        .send();
    let response = within("the tool call's response did not start", call).await??;
    Ok((session, response))
}

/// The one request a test makes to ask whether a session answers. Each
/// request restarts the session's idle timer.
async fn list_tools(
    client: &reqwest::Client,
    base: &str,
    subject: UserId,
    session: &str,
) -> TestResult<reqwest::Response> {
    let list = mcp_post(client, base, subject)
        .header("Mcp-Session-Id", session)
        .json(&json!({"jsonrpc": "2.0", "id": 8, "method": "tools/list", "params": {}}))
        .send();
    Ok(within("tools/list was not answered", list).await??)
}

fn assert_released(messages: &[Value]) -> TestResult {
    let result = messages.last().ok_or("the stream carried no message")?;
    assert_eq!(result["id"], json!(7), "{messages:?}");
    assert_eq!(
        result["result"]["structuredContent"],
        json!({"released": true}),
        "{messages:?}"
    );
    Ok(())
}

/// A served host on its own database, with the gate tool.
struct GateHost {
    running: RunningProxiima,
    base: String,
    subject: UserId,
    gate: Arc<GateTools>,
    client: reqwest::Client,
    _db: SplitRoleDb,
}

impl GateHost {
    /// `idle` is the transport's session idle timeout; `None` turns it off.
    async fn serve(idle: Option<Duration>) -> TestResult<Self> {
        let db = within(
            "the test database was not created",
            SplitRoleDb::create("proxiima_session_idle", &[]),
        )
        .await?;
        let db = described("PG required", db).await?;
        within(
            "the test database was not migrated",
            migrated_app::migrate_app::<HostApp>(db.platform_url()),
        )
        .await?;
        let subject = UserId::new(Uuid::now_v7());
        let gate = GateTools::new();
        let session_idle_timeout = idle.map(proxiima::SessionIdleTimeout::new).transpose()?;
        let serving = Proxiima::<HostApp>::app()
            .configure(|b| {
                b.database_url(db.runtime_url())
                    .store_number(0)
                    .platform_database_url(db.platform_url())
                    .mcp_bind(SocketAddr::from(([127, 0, 0, 1], 0)))
                    .served_surface(ServedSurface::All)
                    .host_tools(Arc::clone(&gate) as Arc<dyn HostTools>)
                    .mcp_transport(proxiima_server::McpTransportConfig {
                        session_idle_timeout,
                        ..proxiima_server::McpTransportConfig::default()
                    })
                    .authenticator(Arc::new(StubAuth { subject }))
            })
            .run();
        let running = described("serve", within("the host did not start", serving).await?).await?;
        let base = format!("http://{}", running.mcp_addr().ok_or("no MCP address")?);
        Ok(Self {
            running,
            base,
            subject,
            gate,
            client: reqwest::Client::new(),
            _db: db,
        })
    }

    /// Open a session and call the gate tool on it.
    async fn call_gate(&self, meta: &Value) -> TestResult<(String, reqwest::Response)> {
        post_gate_call(&self.client, &self.base, self.subject, meta).await
    }

    async fn entered(&self) -> TestResult {
        within(
            "the tool call did not reach the tool",
            self.gate.entered.notified(),
        )
        .await
    }

    async fn shutdown(self) -> TestResult {
        within("the host did not shut down", self.running.shutdown()).await
    }
}

#[tokio::test]
async fn a_call_with_a_progress_token_beats_until_it_answers() -> TestResult {
    // Beats are counted, not timed: the call is held open by a barrier until
    // two beats have arrived.
    const BEATS: usize = 2;
    let host = GateHost::serve(Some(IDLE)).await?;
    let (_, response) = host
        .call_gate(&json!({"progressToken": "ingest-1"}))
        .await?;
    let mut beats = 0;
    let messages = sse_stream(response, |message| {
        if message["method"] == "notifications/progress" {
            beats += 1;
            if beats == BEATS {
                host.gate.release.add_permits(1);
            }
        }
    })
    .await?;
    let beats: Vec<&Value> = messages
        .iter()
        .filter(|message| message["method"] == "notifications/progress")
        .collect();
    assert!(beats.len() >= BEATS, "{messages:?}");
    assert!(
        beats
            .iter()
            .all(|beat| beat["params"]["progressToken"] == "ingest-1")
    );
    assert_released(&messages)?;
    host.shutdown().await
}

#[tokio::test]
async fn a_connected_call_without_a_progress_token_outlives_the_session_idle_timeout() -> TestResult
{
    let host = GateHost::serve(Some(IDLE)).await?;
    let (session, response) = host.call_gate(&json!({})).await?;
    host.entered().await?;
    let mut stream = std::pin::pin!(sse_stream(response, |_| {}));
    if let Ok(ended) = tokio::time::timeout(PAST_IDLE, &mut stream).await {
        return Err(format!(
            "the stream did not stay open while the call was held past the idle timeout: {:?}",
            ended?
        )
        .into());
    }
    // Asked while the call is held: once it has answered, the idle timer is
    // free to close the session.
    let held = list_tools(&host.client, &host.base, host.subject, &session).await?;
    assert!(held.status().is_success(), "{}", held.status());
    let listed = sse_json(held).await?;
    assert!(listed["result"]["tools"].is_array(), "{listed}");
    host.gate.release.add_permits(1);
    let messages = stream.await?;
    assert!(
        messages
            .iter()
            .all(|message| message["method"] != "notifications/progress"),
        "{messages:?}"
    );
    assert_released(&messages)?;
    host.shutdown().await
}

#[tokio::test]
async fn a_session_with_no_open_call_or_stream_closes_after_the_idle_timeout() -> TestResult {
    let host = GateHost::serve(Some(IDLE)).await?;
    let session = open_session(&host.client, &host.base, host.subject).await?;
    // Nothing to wait on: asking the session whether it is gone would keep it.
    tokio::time::sleep(PAST_IDLE).await;
    let after = list_tools(&host.client, &host.base, host.subject, &session).await?;
    assert_eq!(
        after.status(),
        reqwest::StatusCode::NOT_FOUND,
        "the idle session was not closed"
    );
    host.shutdown().await
}

#[tokio::test]
async fn a_tool_call_completes_with_the_session_idle_timeout_off() -> TestResult {
    let host = GateHost::serve(None).await?;
    let (_, response) = host.call_gate(&json!({})).await?;
    host.entered().await?;
    host.gate.release.add_permits(1);
    let messages = sse_stream(response, |_| {}).await?;
    assert_released(&messages)?;
    host.shutdown().await
}
