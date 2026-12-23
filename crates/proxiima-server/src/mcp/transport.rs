//! rmcp 3.x entrypoint:
//! `rmcp::transport::streamable_http_server::StreamableHttpService`.
//!
//! The service is a Tower service composed into
//! `axum::Router::nest_service("/mcp", service)`. Proxiima wraps it
//! with shared listener-level Host and Origin validation. rmcp retains its
//! own `/mcp` DNS-rebinding guard as defense in depth. The service gzips
//! its JSON replies for clients that accept it, and never an event stream.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use http_body_util::Limited;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use tokio_util::sync::CancellationToken;
use tower_http::compression::{Compression, CompressionBody, Predicate};

use super::DeliveringSessionManager;
use super::SessionCalls;
use crate::mcp::handler::DynamicHandler;
use crate::mcp::session::McpSessionBindings;
use crate::problem::Problem;
use crate::security::{HostAllowlist, OriginAllowlist, cors_layer, host_guard_layer};
use crate::server::ToolHost;

/// The rmcp service `/mcp` is served by ([`streamable_http_service`]) with
/// the session bindings that own its sessions. Mount it as a tower service;
/// derive its auth layer with [`crate::auth_layer_with_metadata`].
///
/// `H` is the handler each session is served by: the native
/// [`DynamicHandler`], or a host's handler around it
/// ([`streamable_http_service_wrapping`]). Ending the session ends every
/// call that handler is serving. A response that has already finished is
/// still delivered within the session's idle timeout.
pub struct McpStreamableService<H = DynamicHandler> {
    inner: Compression<StreamableHttpService<SessionCalls<H>, DeliveringSessionManager>, JsonOnly>,
    sessions: McpSessionBindings,
}

/// Compress `application/json` replies and nothing else. A `tools/list` of
/// a large catalogue is hundreds of KB of JSON that gzip shrinks about
/// tenfold; `text/event-stream` must reach the client frame by frame, so it
/// is never handed to the encoder, which would buffer it.
#[derive(Clone, Copy, Debug)]
struct JsonOnly;

impl Predicate for JsonOnly {
    fn should_compress<B>(&self, response: &http::Response<B>) -> bool
    where
        B: http_body::Body,
    {
        response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|essence| essence.trim().eq_ignore_ascii_case("application/json"))
    }
}

impl<H> McpStreamableService<H> {
    pub(crate) const fn sessions(&self) -> &McpSessionBindings {
        &self.sessions
    }
}

impl<H> Clone for McpStreamableService<H> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            sessions: self.sessions.clone(),
        }
    }
}

impl<H> std::fmt::Debug for McpStreamableService<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpStreamableService")
            .finish_non_exhaustive()
    }
}

impl<H, B> tower::Service<http::Request<B>> for McpStreamableService<H>
where
    B: http_body::Body + Send + 'static,
    H: rmcp::ServerHandler + Send + 'static,
    <B as http_body::Body>::Error: std::fmt::Display,
    <B as http_body::Body>::Data: Send + 'static,
{
    // The body rmcp returns from `StreamableHttpService`. Written out so this
    // public impl does not name the crate-private session manager.
    type Response = http::Response<
        CompressionBody<
            http_body_util::combinators::BoxBody<axum::body::Bytes, std::convert::Infallible>,
        >,
    >;
    type Error = std::convert::Infallible;
    type Future = futures_util::future::BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        <Compression<
            StreamableHttpService<SessionCalls<H>, DeliveringSessionManager>,
            JsonOnly,
        > as tower::Service<http::Request<B>>>::poll_ready(&mut self.inner, cx)
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        Box::pin(<Compression<
            StreamableHttpService<SessionCalls<H>, DeliveringSessionManager>,
            JsonOnly,
        > as tower::Service<http::Request<B>>>::call(
            &mut self.inner,
            request,
        ))
    }
}

/// `host_allowlist` is the same non-empty policy applied at the outer
/// listener. Passing it into rmcp keeps `/mcp` independently guarded as
/// defense in depth; [`HostAllowlist`] owns the loopback defaults so this
/// function has no empty-list special case.
#[must_use]
pub fn streamable_http_service(
    server: ToolHost,
    allowlist: &OriginAllowlist,
    host_allowlist: &HostAllowlist,
    cancel: &CancellationToken,
) -> McpStreamableService {
    streamable_http_service_with_transport(
        server,
        allowlist,
        host_allowlist,
        cancel,
        &McpTransportConfig::default(),
    )
}

/// [`streamable_http_service`] with explicit rmcp transport settings.
///
/// The security-bearing fields — Host and Origin allowlists, cancellation —
/// always come from Proxiima's own policy; `transport` only tunes the stream.
#[must_use]
pub fn streamable_http_service_with_transport(
    server: ToolHost,
    allowlist: &OriginAllowlist,
    host_allowlist: &HostAllowlist,
    cancel: &CancellationToken,
    transport: &McpTransportConfig,
) -> McpStreamableService {
    streamable_http_service_wrapping(
        server,
        allowlist,
        host_allowlist,
        cancel,
        transport,
        std::convert::identity,
    )
}

/// [`streamable_http_service_with_transport`] serving each session by the
/// handler `wrap` builds around the native one.
///
/// Proxiima builds the session store, the allowlists, the cancellation and
/// the [`DynamicHandler`] over `server` as it does for the native service;
/// `wrap` receives that handler once per session and returns the host's
/// [`rmcp::ServerHandler`] around it. The returned service owns its sessions
/// like the native one: derive its auth layer with
/// [`crate::auth_layer_with_metadata`].
#[must_use]
pub fn streamable_http_service_wrapping<H>(
    server: ToolHost,
    allowlist: &OriginAllowlist,
    host_allowlist: &HostAllowlist,
    cancel: &CancellationToken,
    transport: &McpTransportConfig,
    wrap: impl Fn(DynamicHandler) -> H + Send + Sync + 'static,
) -> McpStreamableService<H>
where
    H: rmcp::ServerHandler + Send + 'static,
{
    service_over_sessions(
        server,
        allowlist,
        host_allowlist,
        cancel,
        transport,
        McpSessionBindings::new,
        wrap,
    )
}

/// The service over the bindings `bindings` builds around its session store,
/// each session served by the handler `wrap` builds around the native one.
fn service_over_sessions<H>(
    server: ToolHost,
    allowlist: &OriginAllowlist,
    host_allowlist: &HostAllowlist,
    cancel: &CancellationToken,
    transport: &McpTransportConfig,
    bindings: impl FnOnce(Arc<DeliveringSessionManager>) -> McpSessionBindings,
    wrap: impl Fn(DynamicHandler) -> H + Send + Sync + 'static,
) -> McpStreamableService<H>
where
    H: rmcp::ServerHandler + Send + 'static,
{
    // `Proxiima.Transport.mcpSessions`; the allowlists and cancellation come from the edge.
    let config = StreamableHttpServerConfig::default()
        .with_allowed_origins(allowlist.origins())
        .with_allowed_hosts(host_allowlist.hosts().iter().cloned())
        .with_cancellation_token(cancel.child_token())
        .with_sse_keep_alive(transport.sse_keep_alive)
        .with_sse_retry(transport.sse_retry)
        .with_legacy_session_mode(transport.legacy_session_mode)
        .with_json_response(transport.json_response)
        .with_max_request_body_bytes(transport.max_request_body_bytes);
    let mut local = LocalSessionManager::default();
    local.session_config.keep_alive = transport.session_idle_timeout.map(SessionIdleTimeout::get);
    let progress_heartbeat = transport.progress_heartbeat();
    let sessions = Arc::new(DeliveringSessionManager::new(local, cancel.child_token()));
    let inner = StreamableHttpService::new(
        move || {
            Ok(SessionCalls::new(wrap(
                DynamicHandler::new(server.clone()).with_progress_heartbeat(progress_heartbeat),
            )))
        },
        Arc::clone(&sessions),
        config,
    );
    McpStreamableService {
        inner: Compression::new(inner).compress_when(JsonOnly),
        sessions: bindings(sessions),
    }
}

/// The listener-wide guards over a router whose routes already carry their
/// own authentication. Layers run outermost first: body limit, Host,
/// then Origin/CORS. An over-cap declared length is refused before auth.
/// Streamed bodies are bounded as the route reads them. Native clients
/// without an Origin continue to route authentication.
#[must_use = "serve the returned router; the guards apply to it"]
pub fn guard_listener(
    router: axum::Router,
    origins: OriginAllowlist,
    hosts: HostAllowlist,
    max_body_bytes: usize,
) -> axum::Router {
    // `Proxiima.Transport.guardOrder`.
    router
        .layer(cors_layer(origins))
        .layer(host_guard_layer(hosts))
        .layer(body_limit_layer(max_body_bytes))
}

/// Default cap on the accepted request-body size. Sits generously above the
/// largest legitimate MCP request. See [`enforce_body_limit`] for how
/// declared and streamed sizes are enforced.
pub const MAX_REQUEST_BODY_BYTES: usize =
    proxiima_core::ledger!(Proxiima.Transport.defaultBodyBytes);

/// rmcp Streamable HTTP tuning a host may set (`PROXIIMA_MCP_*`).
///
/// Deliberately not rmcp's own config type: its Host/Origin allowlists and
/// cancellation are security policy Proxiima derives itself, so a host
/// cannot hand in a config that widens them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McpTransportConfig {
    /// SSE ping interval; `None` disables pings.
    pub sse_keep_alive: Option<Duration>,
    /// Close a session after this long without session traffic; `None`
    /// never closes it for being idle (rmcp's `SessionConfig::keep_alive`).
    /// This timeout does not close a session while a request is unanswered
    /// with its response stream connected, or while a GET stream is
    /// connected. Those streams still end at the stream lifetime or the
    /// token's expiry. The session's owner binding, which only requests
    /// refresh, expires after an hour idle, and a later `initialize` or
    /// request on it then closes the session. SSE pings are not traffic;
    /// progress notifications are, even after the client has disconnected.
    /// With pings off, a client that vanished silently may go unnoticed, and
    /// its stream then stays until one of those limits.
    pub session_idle_timeout: Option<SessionIdleTimeout>,
    /// SSE priming-event retry interval; `None` sends none.
    pub sse_retry: Option<Duration>,
    /// Keep a server-side session per client that opens with `initialize`;
    /// per-request (`_meta`-versioned) calls are always stateless.
    pub legacy_session_mode: bool,
    /// Prefer `application/json` for simple request/response calls when
    /// sessions are off.
    pub json_response: bool,
    /// Largest accepted request body, in bytes. Enforced by the listener
    /// guard ([`body_limit_layer`]) and by rmcp; the facade feeds both from
    /// one value.
    pub max_request_body_bytes: usize,
}

impl Default for McpTransportConfig {
    /// Proxiima's default Streamable HTTP settings.
    fn default() -> Self {
        Self {
            sse_keep_alive: Some(Duration::from_secs(proxiima_core::ledger!(
                Proxiima.Transport.defaultSsePingSeconds
            ))),
            session_idle_timeout: Some(SessionIdleTimeout::DEFAULT),
            sse_retry: Some(Duration::from_secs(proxiima_core::ledger!(
                Proxiima.Transport.defaultSseRetrySeconds
            ))),
            legacy_session_mode: proxiima_core::ledger!(Proxiima.Transport.defaultLegacySessions),
            json_response: proxiima_core::ledger!(Proxiima.Transport.defaultJsonResponse),
            max_request_body_bytes: MAX_REQUEST_BODY_BYTES,
        }
    }
}

impl McpTransportConfig {
    /// How often a running tool call that carries a progress token sends
    /// `notifications/progress`: [`DEFAULT_PROGRESS_HEARTBEAT`], or half the
    /// session idle timeout when that is shorter. The beats show the client
    /// that the call runs, and some clients restart their request timeout on
    /// each one. A connected call keeps its session without them; the cap is
    /// for a disconnected one, whose session the beats keep open so that the
    /// client can resume the call's stream.
    #[must_use]
    pub fn progress_heartbeat(&self) -> Duration {
        // `Causa.heartbeat_before_idle`.
        self.session_idle_timeout
            .map(SessionIdleTimeout::get)
            .map_or(DEFAULT_PROGRESS_HEARTBEAT, |idle| {
                DEFAULT_PROGRESS_HEARTBEAT.min(idle / 2)
            })
            .max(MIN_PROGRESS_HEARTBEAT)
    }
}

/// Progress heartbeat interval when the idle timeout allows it.
pub const DEFAULT_PROGRESS_HEARTBEAT: Duration = Duration::from_secs(proxiima_core::ledger!(
    Proxiima.Transport.defaultHeartbeatSeconds
));

/// Floor for the heartbeat, so a tiny idle timeout cannot spin it.
const MIN_PROGRESS_HEARTBEAT: Duration = Duration::from_millis(proxiima_core::ledger!(
    Proxiima.Transport.minHeartbeatMilliseconds
));

/// An enabled session idle timeout that leaves time to send a progress heartbeat.
///
/// ```compile_fail,E0423
/// let _ = proxiima_server::SessionIdleTimeout(std::time::Duration::ZERO);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionIdleTimeout(Duration);

impl SessionIdleTimeout {
    const DEFAULT: Self = {
        let idle = Duration::from_secs(proxiima_core::ledger!(
            Proxiima.Transport.defaultSessionIdleSeconds
        ));
        match Self::new(idle) {
            Ok(timeout) => timeout,
            Err(_) => panic!("the default session idle timeout must exceed the progress floor"),
        }
    };

    /// Validate the duration of an enabled timeout. Use `None` in
    /// [`McpTransportConfig`] to disable idle expiry.
    ///
    /// # Errors
    ///
    /// Returns [`SessionIdleTimeoutError`] at or below the progress floor.
    pub const fn new(idle: Duration) -> Result<Self, SessionIdleTimeoutError> {
        if idle.as_nanos() <= MIN_PROGRESS_HEARTBEAT.as_nanos() {
            return Err(SessionIdleTimeoutError {
                minimum: MIN_PROGRESS_HEARTBEAT,
            });
        }
        Ok(Self(idle))
    }

    /// The validated duration.
    #[must_use]
    pub const fn get(self) -> Duration {
        self.0
    }
}

/// The configured idle timeout does not leave time for a heartbeat.
#[derive(Debug, thiserror::Error)]
#[error("an enabled MCP session idle timeout must exceed {minimum:?}")]
pub struct SessionIdleTimeoutError {
    minimum: Duration,
}

/// Outermost MCP body guard.
/// A declared `Content-Length` over the cap is refused immediately; the body
/// is otherwise wrapped in [`Limited`] so a chunked or length-lying stream
/// errors past the cap instead of buffering unbounded memory.
///
/// Uses [`MAX_REQUEST_BODY_BYTES`]; [`body_limit_layer`] takes the cap as a
/// value.
pub async fn enforce_body_limit(request: Request<Body>, next: Next) -> Response {
    limit_body(MAX_REQUEST_BODY_BYTES, request, next).await
}

/// Concrete return type for [`body_limit_layer`].
pub type BodyLimitLayer = middleware::FromFnLayer<
    fn(
        State<usize>,
        Request<Body>,
        Next,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>,
    usize,
    (State<usize>, Request<Body>),
>;

/// [`enforce_body_limit`] with a configured cap, in bytes.
#[must_use = "apply the returned layer to the complete HTTP listener"]
pub fn body_limit_layer(max_bytes: usize) -> BodyLimitLayer {
    fn dispatch(
        State(max_bytes): State<usize>,
        request: Request<Body>,
        next: Next,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
        Box::pin(limit_body(max_bytes, request, next))
    }
    middleware::from_fn_with_state(max_bytes, dispatch as fn(_, _, _) -> _)
}

async fn limit_body(max_bytes: usize, request: Request<Body>, next: Next) -> Response {
    // `Proxiima.Transport.bodyBudget`.
    if let Some(len) = request
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.parse::<usize>().ok())
        && len > max_bytes
    {
        return Problem::body_too_large(request.uri().path()).into_response();
    }
    let (parts, body) = request.into_parts();
    let limited = Body::new(Limited::new(body, max_bytes));
    next.run(Request::from_parts(parts, limited)).await
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
