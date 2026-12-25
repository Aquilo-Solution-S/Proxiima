use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, FromFnLayer, Next};
use axum::response::{IntoResponse, Response};
use futures_util::Stream;
use http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_REQUEST_HEADERS, ACCESS_CONTROL_REQUEST_METHOD,
    AUTHORIZATION, HOST, ORIGIN, VARY,
};
use http::{HeaderMap, HeaderName, HeaderValue};
use http_body::{Body as HttpBody, Frame};
use http_body_util::{BodyStream, StreamBody};
use proxiima_core::{AuthError, OwnerId, RevalidationConfig, revalidate_stream};

use crate::ServerError;
use crate::auth::{EdgeAuth, ResolvedAuth};
use crate::mcp::handler::unauthorized_owner_refusal;
use crate::mcp::session::{McpSessionBindings, parse_owner_key};
use crate::mcp::transport::{MAX_REQUEST_BODY_BYTES, McpStreamableService};
use crate::oauth::{ResourceChallenges, ResourceServerMetadata};
use crate::problem::Problem;

const AUTH_RETRY_AFTER_SECONDS: &str = "1";
const MCP_SESSION_ID_HEADER: &str = "Mcp-Session-Id";
pub(crate) const PROXIIMA_OWNER_HEADER: &str =
    proxiima_core::ledger!(Proxiima.Transport.ownerHeader);
const LOOPBACK_HOSTS: [&str; 3] = proxiima_core::ledger!(Proxiima.Transport.loopbackHosts);

/// Browser Origin allowlist: a portless entry accepts any port; an explicit
/// port also matches a browser Origin that omits it when it is the scheme
/// default (HTTP 80 or HTTPS 443).
#[derive(Clone, Debug)]
pub struct OriginAllowlist {
    patterns: Vec<OriginPattern>,
}

#[derive(Clone, Debug)]
struct OriginPattern {
    scheme: String,
    host: String,
    port: PortMatch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PortMatch {
    Any,
    Exact(u16),
}

impl OriginAllowlist {
    /// # Panics
    ///
    /// Panics when a static pattern is empty, `"*"`, or unparseable.
    #[must_use]
    pub fn new(patterns: impl IntoIterator<Item = &'static str>) -> Self {
        Self::parse(patterns).expect("static origin pattern must parse")
    }

    /// # Errors
    ///
    /// Returns `InvalidOrigin` when an entry is empty, `"*"`, or not a
    /// concrete origin pattern.
    pub fn parse<I, S>(patterns: I) -> Result<Self, ServerError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Ok(Self {
            patterns: patterns
                .into_iter()
                .map(|pattern| parse_pattern(pattern.as_ref()))
                .collect::<Result<Vec<_>, _>>()?,
        })
    }

    #[must_use]
    pub fn allows(&self, headers: &HeaderMap) -> bool {
        let mut origins = headers.get_all(ORIGIN).iter();
        let Some(origin) = origins.next() else {
            return false;
        };
        if origins.next().is_some() {
            return false;
        }
        self.allows_origin(origin)
    }

    fn allows_origin(&self, origin: &HeaderValue) -> bool {
        let Some(origin) = origin.to_str().ok() else {
            return false;
        };
        let Some(parsed) = RequestOrigin::parse(origin) else {
            return false;
        };
        // `Proxiima.Transport.originMatch`.
        // Parse both sides before comparison and match scheme and host case-insensitively.
        self.patterns.iter().any(|pattern| {
            pattern.scheme == parsed.scheme
                && pattern.host == parsed.host
                && match pattern.port {
                    PortMatch::Any => true,
                    PortMatch::Exact(expected) => parsed.port == Some(expected),
                }
        })
    }

    /// Origin patterns for rmcp, with any-port entries spelled as `:*`.
    #[must_use]
    pub fn origins(&self) -> Vec<String> {
        self.patterns
            .iter()
            .map(|pattern| {
                let base = format!("{}://{}", pattern.scheme, pattern.host);
                match pattern.port {
                    PortMatch::Any => format!("{base}:*"),
                    PortMatch::Exact(port) => format!("{base}:{port}"),
                }
            })
            .collect()
    }
}

/// Inbound `Host` / HTTP/2 `:authority` allowlist for the whole listener.
///
/// Loopback is always present. Additional entries are bare hostnames or
/// `host:port`; an entry without a port accepts that host on any port. The
/// matching rules deliberately mirror rmcp's private DNS-rebinding guard so
/// one value can configure the outer listener and rmcp's inner `/mcp` guard.
#[derive(Clone, Debug)]
pub struct HostAllowlist {
    hosts: Vec<String>,
    authorities: Vec<NormalizedAuthority>,
}

impl HostAllowlist {
    /// # Panics
    ///
    /// Panics when a static entry is not a host or `host:port`.
    #[must_use]
    pub fn new(additional_hosts: impl IntoIterator<Item = &'static str>) -> Self {
        Self::parse(additional_hosts).expect("static host entry must parse")
    }

    /// Build the listener allowlist from deployment-specific hosts.
    ///
    /// Loopback is added unconditionally and duplicate normalized authorities
    /// are removed. Empty/blank additional entries add nothing; the resulting
    /// allowlist is therefore never empty and can never enter rmcp's
    /// allow-all-on-empty state.
    ///
    /// # Errors
    ///
    /// Returns `InvalidHost` naming an entry that is not a hostname, an IP
    /// address or `host:port`: one with a scheme, a path or userinfo, or a
    /// port that is not a number. Such an entry could never match a `Host`
    /// header, so it is refused instead of left to surface as a 403.
    pub fn parse<I, S>(additional_hosts: I) -> Result<Self, ServerError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut allowlist = Self {
            hosts: LOOPBACK_HOSTS.into_iter().map(str::to_string).collect(),
            authorities: LOOPBACK_HOSTS
                .into_iter()
                .map(|host| normalize_authority(host, None))
                .collect(),
        };
        for raw in additional_hosts {
            let raw = raw.as_ref().trim().to_ascii_lowercase();
            if raw.is_empty() {
                continue;
            }
            let authority = parse_allowed_authority(&raw)?;
            if !allowlist.authorities.contains(&authority) {
                allowlist.hosts.push(raw);
                allowlist.authorities.push(authority);
            }
        }
        Ok(allowlist)
    }

    /// Raw authority entries passed to rmcp's inner `/mcp` guard.
    ///
    /// The slice always contains the loopback defaults and therefore never
    /// activates rmcp's empty-list allow-all behavior.
    #[must_use]
    pub fn hosts(&self) -> &[String] {
        &self.hosts
    }

    /// Whether an inbound `Host` / `:authority` value (`host` or
    /// `host:port`) passes this allowlist — the listener guard's own rule,
    /// for a host that re-checks the authority of a request it forwards.
    /// A malformed value is refused.
    #[must_use]
    pub fn allows(&self, host: &str) -> bool {
        http::uri::Authority::try_from(host.trim()).is_ok_and(|authority| {
            self.allows_authority(&normalize_authority(authority.host(), authority.port_u16()))
        })
    }

    fn allows_authority(&self, authority: &NormalizedAuthority) -> bool {
        self.authorities.iter().any(|allowed| {
            allowed.host == authority.host
                && match allowed.port {
                    Some(port) => authority.port == Some(port),
                    None => true,
                }
        })
    }
}

impl Default for HostAllowlist {
    fn default() -> Self {
        Self::new([])
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NormalizedAuthority {
    host: String,
    port: Option<u16>,
}

fn normalize_host(host: &str) -> String {
    host.trim_matches('[')
        .trim_matches(']')
        .to_ascii_lowercase()
}

fn normalize_authority(host: &str, port: Option<u16>) -> NormalizedAuthority {
    NormalizedAuthority {
        host: normalize_host(host),
        port,
    }
}

/// A non-blank allowlist entry as the authority it matches. A bare IPv6
/// address (no brackets, so no port) is a host; anything else must be a
/// `host[:port]` authority without userinfo.
fn parse_allowed_authority(allowed: &str) -> Result<NormalizedAuthority, ServerError> {
    if allowed.parse::<std::net::Ipv6Addr>().is_ok() {
        return Ok(normalize_authority(allowed, None));
    }
    // `Authority` also accepts userinfo and a port that is not a number
    // (its `port_u16` is then `None`), so both are refused here.
    match http::uri::Authority::try_from(allowed) {
        Ok(authority)
            if !authority.as_str().contains('@')
                && (authority.port_u16().is_some()
                    || authority.as_str().len() == authority.host().len()) =>
        {
            Ok(normalize_authority(authority.host(), authority.port_u16()))
        }
        _ => Err(ServerError::InvalidHost(format!(
            "allowlist entry {allowed:?} is not a host or host:port"
        ))),
    }
}

#[derive(Clone, Copy, Debug)]
enum HostRequestError {
    InvalidEncoding,
    InvalidHeader,
    MissingHeader,
}

impl HostRequestError {
    fn problem(self, instance: &str) -> Problem {
        Problem::invalid_host(
            match self {
                Self::InvalidEncoding => "the Host header is not valid UTF-8",
                Self::InvalidHeader => "the Host header is not a host or host:port",
                Self::MissingHeader => "the request names no Host header and no :authority",
            },
            instance,
        )
    }
}

fn request_authority(request: &Request) -> Result<NormalizedAuthority, HostRequestError> {
    // `Proxiima.Transport.authoritySource`.
    if let Some(host) = request.headers().get(HOST) {
        let host = host.to_str().map_err(|_| {
            tracing::warn!(
                category = "non_utf8",
                "rejected request with non-UTF-8 Host header"
            );
            HostRequestError::InvalidEncoding
        })?;
        return parse_request_host(host);
    }
    let authority = request.uri().authority().ok_or_else(|| {
        tracing::warn!("rejected request with missing Host header and no :authority");
        HostRequestError::MissingHeader
    })?;
    Ok(normalize_authority(authority.host(), authority.port_u16()))
}

fn parse_request_host(host: &str) -> Result<NormalizedAuthority, HostRequestError> {
    let authority = http::uri::Authority::try_from(host).map_err(|_| {
        tracing::warn!(
            category = "malformed",
            "rejected request with malformed Host header"
        );
        HostRequestError::InvalidHeader
    })?;
    Ok(normalize_authority(authority.host(), authority.port_u16()))
}

/// Concrete return type for [`host_guard_layer`].
pub type HostGuardLayer = FromFnLayer<
    fn(
        State<HostAllowlist>,
        Request,
        Next,
    ) -> Pin<Box<dyn std::future::Future<Output = Response> + Send>>,
    HostAllowlist,
    (State<HostAllowlist>, Request),
>;

/// Listener-wide DNS-rebinding guard.
///
/// Apply this after every route has been merged and outside bearer auth. It
/// protects `/mcp`, `/v1`, host-mounted routes, and public OAuth metadata with
/// one policy; rmcp keeps its own `/mcp` check as defense in depth.
#[must_use = "apply the returned layer to the complete HTTP listener"]
pub fn host_guard_layer(allowlist: HostAllowlist) -> HostGuardLayer {
    fn dispatch(
        state: State<HostAllowlist>,
        request: Request,
        next: Next,
    ) -> Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
        Box::pin(enforce_host(state, request, next))
    }
    middleware::from_fn_with_state(allowlist, dispatch as fn(_, _, _) -> _)
}

async fn enforce_host(
    State(allowlist): State<HostAllowlist>,
    request: Request,
    next: Next,
) -> Response {
    let authority = match request_authority(&request) {
        Ok(authority) => authority,
        Err(error) => return error.problem(request.uri().path()).into_response(),
    };
    if !allowlist.allows_authority(&authority) {
        tracing::warn!(
            category = "not_allowed",
            "rejected request with disallowed Host header (possible DNS rebinding attempt)",
        );
        return Problem::host_not_allowed(request.uri().path()).into_response();
    }
    next.run(request).await
}

/// Concrete return type for [`cors_layer`].
pub type CorsLayer = FromFnLayer<
    fn(
        State<OriginAllowlist>,
        Request,
        Next,
    ) -> Pin<Box<dyn std::future::Future<Output = Response> + Send>>,
    OriginAllowlist,
    (State<OriginAllowlist>, Request),
>;

/// Listener-wide browser CORS and Origin guard.
///
/// Apply this after every route has been merged, outside bearer auth, and
/// inside the body-size and Host guards. A native request without `Origin`
/// keeps its normal route and authentication semantics. A browser preflight
/// (`OPTIONS` + `Origin` + `Access-Control-Request-Method`) is answered before
/// auth; malformed preflight fields fail with `400`, and the actual request
/// still requires its normal bearer credentials.
#[must_use = "apply the returned layer to the complete HTTP listener"]
pub fn cors_layer(allowlist: OriginAllowlist) -> CorsLayer {
    fn dispatch(
        state: State<OriginAllowlist>,
        request: Request,
        next: Next,
    ) -> Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
        Box::pin(enforce_cors(state, request, next))
    }
    middleware::from_fn_with_state(allowlist, dispatch as fn(_, _, _) -> _)
}

async fn enforce_cors(
    State(allowlist): State<OriginAllowlist>,
    request: Request,
    next: Next,
) -> Response {
    // `Proxiima.Transport.browserAdmission`.
    let mut origins = request.headers().get_all(ORIGIN).iter();
    let Some(origin) = origins.next().cloned() else {
        let mut response = next.run(request).await;
        append_vary(&mut response, "Origin");
        return response;
    };
    if origins.next().is_some() || !allowlist.allows_origin(&origin) {
        tracing::warn!("rejected request with disallowed or malformed Origin header");
        let mut response = Problem::origin_not_allowed(request.uri().path()).into_response();
        append_vary(&mut response, "Origin");
        return response;
    }

    if request.method() == Method::OPTIONS {
        match parse_cors_preflight(request.headers()) {
            Ok(Some(preflight)) => {
                let mut response = StatusCode::NO_CONTENT.into_response();
                response
                    .headers_mut()
                    .insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
                response
                    .headers_mut()
                    .insert(ACCESS_CONTROL_ALLOW_METHODS, preflight.method);
                for request_headers in preflight.headers {
                    response
                        .headers_mut()
                        .append(ACCESS_CONTROL_ALLOW_HEADERS, request_headers);
                }
                append_vary(&mut response, "Origin");
                append_vary(&mut response, "Access-Control-Request-Method");
                append_vary(&mut response, "Access-Control-Request-Headers");
                return response;
            }
            Ok(None) => {}
            Err(()) => {
                tracing::warn!("rejected malformed CORS preflight headers");
                let mut response =
                    Problem::invalid_cors_preflight(request.uri().path()).into_response();
                append_vary(&mut response, "Origin");
                append_vary(&mut response, "Access-Control-Request-Method");
                append_vary(&mut response, "Access-Control-Request-Headers");
                return response;
            }
        }
    }

    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    response.headers_mut().insert(
        ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Mcp-Session-Id, WWW-Authenticate"),
    );
    append_vary(&mut response, "Origin");
    response
}

struct CorsPreflight {
    method: HeaderValue,
    headers: Vec<HeaderValue>,
}

fn parse_cors_preflight(headers: &HeaderMap) -> Result<Option<CorsPreflight>, ()> {
    let mut methods = headers.get_all(ACCESS_CONTROL_REQUEST_METHOD).iter();
    let Some(method) = methods.next().cloned() else {
        return Ok(None);
    };
    if methods.next().is_some() || Method::from_bytes(method.as_bytes()).is_err() {
        return Err(());
    }

    let request_headers: Vec<_> = headers
        .get_all(ACCESS_CONTROL_REQUEST_HEADERS)
        .iter()
        .cloned()
        .collect();
    if request_headers
        .iter()
        .any(|value| !valid_cors_header_name_list(value))
    {
        return Err(());
    }

    Ok(Some(CorsPreflight {
        method,
        headers: request_headers,
    }))
}

fn valid_cors_header_name_list(value: &HeaderValue) -> bool {
    value.as_bytes().split(|byte| *byte == b',').all(|name| {
        let name = trim_http_ows(name);
        !name.is_empty() && HeaderName::from_bytes(name).is_ok()
    })
}

fn trim_http_ows(mut value: &[u8]) -> &[u8] {
    while value
        .first()
        .is_some_and(|byte| matches!(*byte, b' ' | b'\t'))
    {
        value = &value[1..];
    }
    while value
        .last()
        .is_some_and(|byte| matches!(*byte, b' ' | b'\t'))
    {
        value = &value[..value.len() - 1];
    }
    value
}

fn append_vary(response: &mut Response, value: &'static str) {
    response
        .headers_mut()
        .append(VARY, HeaderValue::from_static(value));
}

#[must_use]
pub fn default_allowlist() -> OriginAllowlist {
    OriginAllowlist::new(
        proxiima_core::ledger!(Proxiima.Transport.loopbackOrigins)
            .into_iter()
            .chain(proxiima_core::ledger!(Proxiima.Transport.webviewOrigins)),
    )
}

/// # Errors
///
/// Returns `NonLoopbackBind` for any non-loopback address.
pub fn assert_loopback(addr: &SocketAddr) -> Result<(), ServerError> {
    if !addr.ip().is_loopback() {
        return Err(ServerError::NonLoopbackBind(addr.ip()));
    }
    Ok(())
}

/// Concrete return type for [`auth_layer_with_config`]. The extractor
/// tuple `(State, Request)` is locked here so the public signature
/// stays a single-line `AuthLayer` instead of a six-line
/// `FromFnLayer<...>` (per `clippy::type_complexity`).
pub type AuthLayer = FromFnLayer<
    fn(
        State<AuthLayerState>,
        Request,
        Next,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>,
    AuthLayerState,
    (State<AuthLayerState>, Request),
>;

#[derive(Clone, Debug)]
pub struct AuthLayerState {
    auth: Arc<EdgeAuth>,
    sessions: McpSessionBindings,
    revalidation: RevalidationConfig,
    challenges: Option<ResourceChallenges>,
    required_vouch: Option<&'static str>,
}

/// Bearer-token middleware that resolves `Authorization: Bearer
/// <wire-token>` via MCP edge auth and injects the resolved context into
/// request extensions. Accepted bearer material is host-authenticated;
/// reserved local-token prefixes fail closed.
/// Missing or unknown tokens short-circuit with HTTP 401. Temporarily
/// unavailable verification answers HTTP 503 with Retry-After. Browser Origin and
/// preflight handling belongs to the listener-wide [`cors_layer`].
///
/// Returns a [`AuthLayer`] (alias of [`FromFnLayer`]) so callers
/// apply it directly with [`axum::Router::layer`].
///
/// The layer uses `service`'s session bindings, so a refused or evicted
/// binding closes that service's session, whichever handler `H` it serves
/// its sessions by.
pub fn auth_layer_with_config<H>(
    service: &McpStreamableService<H>,
    auth: Arc<EdgeAuth>,
    revalidation: RevalidationConfig,
) -> AuthLayer {
    auth_layer_with_metadata(service, auth, revalidation, None)
}

#[must_use = "apply the returned layer to the MCP router"]
pub fn auth_layer_with_metadata<H>(
    service: &McpStreamableService<H>,
    auth: Arc<EdgeAuth>,
    revalidation: RevalidationConfig,
    metadata: Option<&ResourceServerMetadata>,
) -> AuthLayer {
    auth_layer_with_sessions(auth, service.sessions().clone(), revalidation, metadata)
}

#[must_use = "apply the returned layer to the MCP router"]
pub(crate) fn auth_layer_with_sessions(
    auth: Arc<EdgeAuth>,
    sessions: McpSessionBindings,
    revalidation: RevalidationConfig,
    metadata: Option<&ResourceServerMetadata>,
) -> AuthLayer {
    fn dispatch(
        state: State<AuthLayerState>,
        request: Request,
        next: Next,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
        Box::pin(mcp_auth(state, request, next))
    }
    middleware::from_fn_with_state(
        AuthLayerState {
            auth,
            sessions,
            revalidation,
            challenges: metadata.and_then(ResourceChallenges::new),
            required_vouch: None,
        },
        dispatch as fn(_, _, _) -> _,
    )
}

/// The owner erase route's bearer middleware: as
/// [`auth_layer_with_metadata`], except that it also admits a verified
/// forwarded credential for an owner the store does not hold, so the route
/// can mark an unseen removed person removed. It injects an
/// [`crate::EraseCaller`], which only forwarded erase and content routes take
/// (`Proxiima.Authentication.ownerEraseForwardingChecks`). The owner content
/// routes use [`vouched_forwarded_auth_layer`] instead.
#[must_use = "apply the returned layer to the owner erase router"]
pub fn owner_erase_auth_layer<H>(
    service: &McpStreamableService<H>,
    auth: Arc<EdgeAuth>,
    revalidation: RevalidationConfig,
    metadata: Option<&ResourceServerMetadata>,
) -> AuthLayer {
    fn dispatch(
        state: State<AuthLayerState>,
        request: Request,
        next: Next,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
        Box::pin(erase_auth(state, request, next))
    }
    middleware::from_fn_with_state(
        AuthLayerState {
            auth,
            sessions: service.sessions().clone(),
            revalidation,
            challenges: metadata.and_then(ResourceChallenges::new),
            required_vouch: None,
        },
        dispatch as fn(_, _, _) -> _,
    )
}

/// Bearer middleware for forwarded routes that admit only a verified forwarded
/// owner carrying a required signed `"vouch"` claim (such as `"owner-content"`
/// on `GET /owner/content` and `POST /owner/content-erase`).
///
/// Checks verified forwarding, `X-Proxiima-Owner` agreement, and the required
/// signed `"vouch"` claim before any role or owner-registry lookup, refusing
/// ordinary callers, mismatched headers, and wrong or missing vouches with
/// `403 Forbidden` without touching role or registry storage
/// (`Proxiima.ErasureExport.admitVouchedRoute`,
/// `Proxiima.Authentication.ownerEraseForwardingChecks`).
#[must_use = "apply the returned layer to the vouched forwarded router"]
pub fn vouched_forwarded_auth_layer<H>(
    service: &McpStreamableService<H>,
    auth: Arc<EdgeAuth>,
    revalidation: RevalidationConfig,
    metadata: Option<&ResourceServerMetadata>,
    required_vouch: &'static str,
) -> AuthLayer {
    fn dispatch(
        state: State<AuthLayerState>,
        request: Request,
        next: Next,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
        Box::pin(vouched_forwarded_auth(state, request, next))
    }
    middleware::from_fn_with_state(
        AuthLayerState {
            auth,
            sessions: service.sessions().clone(),
            revalidation,
            challenges: metadata.and_then(ResourceChallenges::new),
            required_vouch: Some(required_vouch),
        },
        dispatch as fn(_, _, _) -> _,
    )
}

async fn vouched_forwarded_auth(
    State(state): State<AuthLayerState>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let Some(token) = extract_bearer(&request) else {
        return auth_refusal(&AuthError::AuthRequired, &state, &path);
    };
    let resolved = match state.auth.resolve_unbound_forwarded_only(token).await {
        Ok(resolved) => resolved,
        Err(error) => return auth_refusal(&error, &state, &path),
    };
    let Some(forwarded_owner) = resolved.verified_forwarded_owner() else {
        return Problem::owner_selection_refused(&path).into_response();
    };
    let owner_header = request
        .headers()
        .get(PROXIIMA_OWNER_HEADER)
        .map(|raw| raw.to_str().ok().and_then(parse_owner_key));
    if owner_header.is_some_and(|requested| requested != Some(forwarded_owner)) {
        return Problem::owner_selection_refused(&path).into_response();
    }
    if let Some(expected_vouch) = state.required_vouch {
        let vouch_claim = proxiima_core::ledger!(Proxiima.ErasureExport.vouchClaim);
        let presented = resolved
            .authz()
            .verified_claims()
            .and_then(|claims| claims.get(vouch_claim))
            .and_then(serde_json::Value::as_str);
        if presented != Some(expected_vouch) {
            return Problem::owner_selection_refused(&path).into_response();
        }
    }
    let caller = match state.auth.bind_vouched_forwarded(resolved, forwarded_owner) {
        Ok(caller) => caller,
        Err(error) => return auth_refusal(&error, &state, &path),
    };
    request.extensions_mut().insert(caller);
    next.run(request).await
}

async fn erase_auth(
    State(state): State<AuthLayerState>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let resolved = match authenticate_request(&state.auth, extract_bearer(&request)).await {
        Ok(resolved) => resolved,
        Err(error) => return auth_refusal(&error, &state, &path),
    };
    let owner = match selected_owner(
        &state.sessions,
        request.headers(),
        resolved.principal(),
        resolved.default_owner(),
        resolved.verified_forwarded_owner(),
    )
    .await
    {
        OwnerSelection::Selected { owner, .. } => owner,
        OwnerSelection::UnknownSession => {
            return Problem::session_not_found(&path).into_response();
        }
        OwnerSelection::Missing => {
            return Problem::owner_selection_refused(&path).into_response();
        }
    };
    let caller = match state.auth.bind_erase_caller(resolved, owner).await {
        Ok(caller) => caller,
        Err(error) => return auth_refusal(&error, &state, &path),
    };
    request.extensions_mut().insert(caller);
    next.run(request).await
}

async fn mcp_auth(
    State(state): State<AuthLayerState>,
    mut request: Request,
    next: Next,
) -> Response {
    // Which document a 401 points at follows the path the client asked for.
    let path = request.uri().path().to_owned();
    // `Proxiima.Authentication.sessionChecks`; retain verification across owner selection.
    // Verify the bearer before any session or owner lookup so invalid credentials yield 401 regardless of headers.
    let resolved = match authenticate_request(&state.auth, extract_bearer(&request)).await {
        Ok(resolved) => resolved,
        Err(error) => return auth_refusal(&error, &state, &path),
    };
    let (selected_owner, bind_new_session, via_session) = match selected_owner(
        &state.sessions,
        request.headers(),
        resolved.principal(),
        resolved.default_owner(),
        resolved.verified_forwarded_owner(),
    )
    .await
    {
        OwnerSelection::Selected {
            owner,
            bind_new,
            via_session,
        } => (owner, bind_new, via_session),
        // An `Mcp-Session-Id` header that is present but not bound
        // (unknown or idle-evicted) answers 404, which standard
        // Streamable-HTTP clients transparently re-initialize on. Only
        // the token-valid path reaches here, so 404 never leaks to an
        // unauthenticated caller.
        OwnerSelection::UnknownSession => {
            return Problem::session_not_found(&path).into_response();
        }
        OwnerSelection::Missing => {
            return Problem::owner_selection_refused(&path).into_response();
        }
    };
    let ctx = match state.auth.bind_to_owner(resolved, selected_owner).await {
        Ok(ctx) => ctx,
        Err(AuthError::AuthRequired | AuthError::InvalidCredentials) if via_session => {
            return refuse_in_session(request, &path).await;
        }
        Err(error) => return auth_refusal(&error, &state, &path),
    };
    let principal = ctx.authz.principal();
    let expires_at = ctx.authz.expires_at();
    request.extensions_mut().insert(ctx);
    let response = next.run(request).await;
    if bind_new_session
        && let Some(session_id) = response_header_str(response.headers(), MCP_SESSION_ID_HEADER)
    {
        let bound = state
            .sessions
            .bind(session_id, selected_owner, principal)
            .await;
        if !bound {
            return Problem::session_limit_reached(&path).into_response();
        }
    }
    revalidate_response(response, expires_at, state.revalidation)
}

/// The answer to a request of an open session whose authenticated credential holds no role in
/// the session's owner. A call or a read is answered in the session, with the refusal the engine
/// gives a caller it does not authorize, so a client reads a refusal and not a lost session. Any
/// other request is answered as an unknown session.
async fn refuse_in_session(request: Request, path: &str) -> Response {
    let refusal = async {
        let body = axum::body::to_bytes(request.into_body(), MAX_REQUEST_BODY_BYTES)
            .await
            .ok()?;
        let request: serde_json::Value = serde_json::from_slice(&body).ok()?;
        let id = request.get("id").filter(|id| !id.is_null())?;
        let error = unauthorized_owner_refusal(&request)?;
        Some(serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": error }))
    }
    .await;
    match refusal {
        Some(body) => (
            [(http::header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        )
            .into_response(),
        None => Problem::session_not_found(path).into_response(),
    }
}

/// Outcome of resolving the caller's owner selection from the
/// `Mcp-Session-Id` / `X-Proxiima-Owner` headers.
enum OwnerSelection {
    /// A concrete owner was selected. `bind_new` requests binding the
    /// response's freshly minted session id to this owner. `via_session`
    /// records whether the owner came from an existing session binding.
    Selected {
        owner: OwnerId,
        bind_new: bool,
        via_session: bool,
    },
    /// An `Mcp-Session-Id` header is malformed, has no live binding, or
    /// selects an owner outside the current verified claim. Distinct from
    /// `Missing` so the transport answers the same opaque session 404.
    UnknownSession,
    /// No usable owner selection: no session id, no owner header and no
    /// host-named default; an invalid owner header; or an owner header that
    /// conflicts with the bound session.
    Missing,
}

async fn selected_owner(
    sessions: &McpSessionBindings,
    headers: &HeaderMap,
    principal: OwnerId,
    default: Option<OwnerId>,
    forwarded: Option<OwnerId>,
) -> OwnerSelection {
    // `Proxiima.Transport.settleHeaders`, `Proxiima.Transport.settleCredential`,
    // and `Proxiima.Authentication.forwardingChecks`.
    // Refuse a supplied owner header that is malformed or conflicts with the live binding.
    let owner_header = headers
        .get(PROXIIMA_OWNER_HEADER)
        .map(|raw| raw.to_str().ok().and_then(parse_owner_key));
    if let Some(raw_session_id) = headers.get(MCP_SESSION_ID_HEADER) {
        let Ok(session_id) = raw_session_id.to_str() else {
            return OwnerSelection::UnknownSession;
        };
        let Some(owner) = sessions.owner_for(session_id, principal).await else {
            return OwnerSelection::UnknownSession;
        };
        if forwarded.is_some_and(|claimed| claimed != owner) {
            return OwnerSelection::UnknownSession;
        }
        if owner_header.is_some_and(|requested| requested != Some(owner)) {
            return OwnerSelection::Missing;
        }
        return OwnerSelection::Selected {
            owner,
            bind_new: false,
            via_session: true,
        };
    }

    let owner = match owner_header {
        Some(requested) => requested,
        None => forwarded.or(default),
    };
    if forwarded.is_some_and(|claimed| Some(claimed) != owner) {
        return OwnerSelection::Missing;
    }
    match owner {
        Some(owner) => OwnerSelection::Selected {
            owner,
            bind_new: true,
            via_session: false,
        },
        None => OwnerSelection::Missing,
    }
}

async fn authenticate_request(
    auth: &EdgeAuth,
    token: Option<String>,
) -> Result<ResolvedAuth, AuthError> {
    auth.resolve_unbound(token.ok_or(AuthError::AuthRequired)?)
        .await
}

fn auth_refusal(error: &AuthError, state: &AuthLayerState, path: &str) -> Response {
    match error {
        AuthError::AuthRequired | AuthError::InvalidCredentials => unauthorized(state, path),
        AuthError::Unavailable => (
            [(http::header::RETRY_AFTER, AUTH_RETRY_AFTER_SECONDS)],
            Problem::auth_unavailable(path),
        )
            .into_response(),
    }
}

fn unauthorized(state: &AuthLayerState, path: &str) -> Response {
    let mut resp = Problem::auth_required(path).into_response();
    if let Some(challenges) = &state.challenges {
        resp.headers_mut().insert(
            http::header::WWW_AUTHENTICATE,
            challenges.for_path(path).clone(),
        );
    }
    resp
}

fn revalidate_response(
    response: Response,
    expires_at: Option<SystemTime>,
    config: RevalidationConfig,
) -> Response {
    response.map(|body| Body::new(RevalidatedBody::new(body, expires_at, config)))
}

fn response_header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
}

type FrameStream<D, E> = Pin<Box<dyn Stream<Item = Result<Frame<D>, E>> + Send>>;
type RevalidatedInner<D, E> = Pin<Box<StreamBody<FrameStream<D, E>>>>;

struct RevalidatedBody<B>
where
    B: HttpBody + Send + 'static,
    B::Data: Send + 'static,
    B::Error: Send + 'static,
{
    inner: RevalidatedInner<B::Data, B::Error>,
}

impl<B> RevalidatedBody<B>
where
    B: HttpBody + Send + 'static,
    B::Data: Send + 'static,
    B::Error: Send + 'static,
{
    fn new(body: B, expires_at: Option<SystemTime>, config: RevalidationConfig) -> Self {
        Self {
            inner: Box::pin(StreamBody::new(revalidate_stream(
                BodyStream::new(body),
                expires_at,
                config,
            ))),
        }
    }
}

impl<B> std::fmt::Debug for RevalidatedBody<B>
where
    B: HttpBody + Send + 'static,
    B::Data: Send + 'static,
    B::Error: Send + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RevalidatedBody").finish_non_exhaustive()
    }
}

impl<B> HttpBody for RevalidatedBody<B>
where
    B: HttpBody + Send + 'static,
    B::Data: Send + 'static,
    B::Error: Send + 'static,
{
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.inner.as_mut().poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        HttpBody::size_hint(&self.inner)
    }
}

fn extract_bearer(request: &Request) -> Option<String> {
    let header_value = request.headers().get(AUTHORIZATION)?;
    let raw = header_value.to_str().ok()?;
    Some(strip_bearer_scheme(raw)?.to_string())
}

/// Strip the `Bearer` auth scheme, returning the trimmed credential.
///
/// RFC 9110 §11.1 / RFC 6750 §2.1: the scheme token is
/// case-insensitive, so a spec-compliant `bearer <token>` must be
/// accepted alongside `Bearer <token>`. Matching is ASCII-only; the
/// whitespace contract is unchanged from the original (a single space
/// after the scheme), and an empty credential fails closed to `None`.
fn strip_bearer_scheme(raw: &str) -> Option<&str> {
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

fn parse_pattern(value: &str) -> Result<OriginPattern, ServerError> {
    let (scheme, host, port) =
        parse_origin_parts(value.trim()).ok_or_else(|| invalid_origin(value))?;
    Ok(OriginPattern {
        scheme,
        host,
        port: port.map_or(PortMatch::Any, PortMatch::Exact),
    })
}

fn invalid_origin(value: &str) -> ServerError {
    ServerError::InvalidOrigin(format!("origin pattern {value:?}"))
}

struct RequestOrigin {
    scheme: String,
    host: String,
    port: Option<u16>,
}

impl RequestOrigin {
    fn parse(value: &str) -> Option<Self> {
        let (scheme, host, port) = parse_origin_parts(value)?;
        // `Proxiima.Transport.originDefaultPort`.
        let port = port.or(match scheme.as_str() {
            "http" => Some(proxiima_core::ledger!(Proxiima.Transport.httpPort)),
            "https" => Some(proxiima_core::ledger!(Proxiima.Transport.httpsPort)),
            _ => None,
        });
        Some(Self { scheme, host, port })
    }
}

fn parse_origin_parts(value: &str) -> Option<(String, String, Option<u16>)> {
    let (scheme, rest) = value.split_once("://")?;
    let (first, rest_of_scheme) = scheme.as_bytes().split_first()?;
    if !first.is_ascii_alphabetic()
        || !rest_of_scheme
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(byte))
        || rest.contains(['/', '?', '#', '@', '*'])
    {
        return None;
    }

    let authority: http::uri::Authority = rest.parse().ok()?;
    let host = authority.host();
    let port = authority.port_u16();
    if host.is_empty() || (port.is_none() && host.len() != rest.len()) {
        return None;
    }
    let host = if let Some(ip) = host.strip_prefix('[') {
        let ip = ip.strip_suffix(']')?.parse().ok()?;
        url::Host::<String>::Ipv6(ip).to_string()
    } else {
        host.to_ascii_lowercase()
    };
    Some((scheme.to_ascii_lowercase(), host, port))
}

#[cfg(test)]
#[path = "security/header_logging_tests.rs"]
mod header_logging_tests;

#[cfg(test)]
#[path = "security_tests.rs"]
mod tests;
