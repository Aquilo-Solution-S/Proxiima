//! [`EmbeddingRouterClient`]: an [`EmbeddingRouter`] that asks an HTTP
//! embedding gateway which model embeds each Owner, and embeds through that
//! gateway's OpenAI-compatible `/embeddings`.
//!
//! | Call | Request | Answer |
//! |---|---|---|
//! | Route | `GET {base}/embeddings/route?owner={uuid}` | `200` with `{current, next, revision}` |
//! | Embed | `POST {base}/embeddings`, headers `x-proxiima-embedding-owner: {uuid}` and `x-proxiima-embedding-route-revision: {revision}` | OpenAI-compatible |
//!
//! `current` and `next` are each `null` or a target
//! `{model_id, dim, matryoshka, max_input_chars, query_instruction}`, of
//! which only `model_id` and `dim` are required; `revision` is a number the
//! gateway raises when it changes the Owner's route, from `0` to
//! [`MAX_ROUTE_REVISION`] (`9_223_372_036_854_775_807`, the signed 64-bit
//! range the store keeps an Owner's minimum revision in). Which targets an answer
//! carries names the route (`Proxiima.Embeddings.routeOfTargets`). Both
//! calls carry `Authorization: Bearer <token>` when a token is configured
//! and follow no redirect. Any answer but a `200` with a valid body is an
//! [`EmbeddingRouteError`], never a route without a model: the engine then
//! refuses the write or searches lexically (`Proxiima.Embeddings.routeFailure`).
//!
//! An embed call names the revision of the route that chose its model, so a
//! gateway that enforces a move refuses a call routed before the Owner's
//! current revision, with `409 Conflict` or `412 Precondition Failed`,
//! before it forwards the text: the client reads that refusal as retryable
//! and marks the refused revision's cached route refused, so the caller's
//! next lookup asks the gateway, and only a later revision replaces it: a
//! lagging replica answering the refused revision again is refused as
//! stale. An embed call's error keeps the status, `Retry-After` and
//! classification but never a byte of the response body, which may echo the
//! text or query.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use proxiima_core::embedding::{
    BoundEmbeddingClient, EmbeddingClient, EmbeddingDim, EmbeddingRoute, EmbeddingRouteError,
    EmbeddingRouter, LlmError, QueryInstruction, QueryInstructions, QueryTask,
};
use proxiima_core::models::EmbedCaps;
use proxiima_core::net::error_causes;
use proxiima_core::{EndpointUrlPolicy, OwnerId, PlaintextHosts, validate_endpoint_url_for_hosts};
use proxiima_llm_openai_compat::{
    OpenAiCompatConfig, OpenAiCompatEmbeddingClient, OpenAiCompatEmbeddingTransport,
};
use serde::Deserialize;

use crate::ProxiimaError;
use crate::http_client::endpoint_client;

/// How long a route answer is reused before the gateway is asked again.
pub const EMBEDDING_ROUTE_CACHE_TTL: Duration = Duration::from_secs(proxiima_core::ledger!(
    Proxiima.Embeddings.routeCacheSeconds
));

/// How many Owners' routes one client keeps.
pub const EMBEDDING_ROUTE_CACHE_OWNERS: usize =
    proxiima_core::ledger!(Proxiima.Embeddings.routeCacheOwners);

/// The largest route answer read.
const ROUTE_BODY_BYTES: usize = proxiima_core::ledger!(Proxiima.Embeddings.routeBodyBytes);

/// The largest route revision a gateway may answer: the store keeps an
/// Owner's minimum revision as a signed 64-bit integer, so a larger answer
/// could never be recorded and would block every lower revision once kept.
pub const MAX_ROUTE_REVISION: u64 = i64::MAX.unsigned_abs();

/// The longest a lookup may take, waiting for a gateway slot included. A search
/// and a write wait for it.
const ROUTE_LOOKUP_TIMEOUT: Duration =
    Duration::from_secs(proxiima_core::ledger!(Proxiima.Embeddings.routeSecondsMax));

/// How many lookups one route call starts when an invalidation keeps
/// superseding the lookup under way, before it gives up.
const ROUTE_LOOKUP_ATTEMPTS: usize = 4;

/// Where an [`EmbeddingRouterClient`] finds its gateway, and how long it
/// trusts an answer.
#[derive(Clone)]
pub struct EmbeddingRouterConfig {
    /// Gateway base URL: `/embeddings/route` and `/embeddings` are appended
    /// to its path, and its query parameters (except `owner`, which is
    /// reserved for route lookups and refused at construction) are kept.
    /// `https://`, or `http://` to loopback or a host in `plaintext_hosts`.
    pub base_url: String,
    /// Sent as the bearer token on every route lookup and embedding call.
    pub bearer_token: Option<String>,
    /// Bounds each embedding call, and each route lookup where it is shorter
    /// than `Proxiima.Embeddings.routeSecondsMax`.
    pub timeout: Duration,
    /// How long a route answer is reused; zero asks the gateway every time.
    pub cache_ttl: Duration,
    /// How many Owners' routes are kept; at least one.
    pub cache_capacity: usize,
    /// Maximum number of distinct-owner route lookups in flight against the
    /// gateway at once (`1..=tokio::sync::Semaphore::MAX_PERMITS`). Up to the
    /// same number of additional distinct-owner misses may wait queued for a
    /// slot before excess distinct-owner misses fail closed immediately
    /// without spawning tasks. Same-owner concurrent lookups always coalesce
    /// onto their existing active or queued lookup without consuming an extra
    /// slot.
    pub max_in_flight_lookups: usize,
    pub plaintext_hosts: PlaintextHosts,
}

/// Default bound on concurrent distinct-owner HTTP route lookups per
/// [`EmbeddingRouterClient`], preventing slow gateways from accumulating
/// unbounded tasks and sockets across concurrent searches, writes, and
/// maintenance.
pub const MAX_IN_FLIGHT_ROUTE_LOOKUPS: usize = 64;

// Manual Debug: the bearer token is a secret.
impl std::fmt::Debug for EmbeddingRouterConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddingRouterConfig")
            .field("base_url", &self.base_url)
            .field("timeout", &self.timeout)
            .field("cache_ttl", &self.cache_ttl)
            .field("cache_capacity", &self.cache_capacity)
            .field("max_in_flight_lookups", &self.max_in_flight_lookups)
            .field("plaintext_hosts", &self.plaintext_hosts)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl EmbeddingRouterConfig {
    /// The gateway at `base_url`, with the embedding request timeout and the
    /// ledger's cache bounds.
    #[must_use]
    pub fn new(base_url: impl Into<String>, bearer_token: Option<String>) -> Self {
        Self {
            base_url: base_url.into(),
            bearer_token,
            timeout: proxiima_core::embedding::DEFAULT_EMBED_REQUEST_TIMEOUT,
            cache_ttl: EMBEDDING_ROUTE_CACHE_TTL,
            cache_capacity: EMBEDDING_ROUTE_CACHE_OWNERS,
            max_in_flight_lookups: MAX_IN_FLIGHT_ROUTE_LOOKUPS,
            plaintext_hosts: PlaintextHosts::none(),
        }
    }

    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    #[must_use]
    pub const fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = ttl;
        self
    }

    #[must_use]
    pub const fn with_cache_capacity(mut self, owners: usize) -> Self {
        self.cache_capacity = owners;
        self
    }

    #[must_use]
    pub const fn with_max_in_flight_lookups(mut self, lookups: usize) -> Self {
        self.max_in_flight_lookups = lookups;
        self
    }

    #[must_use]
    pub fn with_plaintext_hosts(mut self, plaintext_hosts: PlaintextHosts) -> Self {
        self.plaintext_hosts = plaintext_hosts;
        self
    }
}

/// Routes each Owner through the embedding gateway's answer for it.
///
/// An answer is reused for [`EmbeddingRouterConfig::cache_ttl`]; concurrent
/// lookups of one Owner share one request. A client built for an Owner's
/// target is kept while the gateway names that target at the same revision,
/// since a client names its route's revision on every call, so a client the
/// engine paused for a configuration fault stays paused until the gateway
/// names another target or another revision, or the host calls
/// [`Self::invalidate_owner`].
///
/// An answer of a lower revision than the one kept for the Owner, of the
/// revision the gateway refused an embed call at, or of the same revision
/// with different `current` or `next` targets is an
/// [`EmbeddingRouteError`], whether or not the kept answer has expired: a
/// lagging or conflicting gateway replica never moves an Owner silently to a
/// retired or absent model. A lower or refused revision's error names both
/// revisions
/// ([`EmbeddingRouteError::stale`]), which the engine answers as
/// `StorageError::RouteRevisionStale`, the retryable refusal of a lagging
/// route. The kept revision is forgotten only by
/// [`Self::invalidate_owner`], [`Self::clear_cache`], or a full cache dropping
/// the Owner's answer (expired answers first, then the oldest). A lookup an
/// invalidation overtakes is asked again, so its callers get the answer from
/// after the invalidation.
#[derive(Clone)]
pub struct EmbeddingRouterClient {
    inner: Arc<Inner>,
}

struct Inner {
    config: EmbeddingRouterConfig,
    http: reqwest::Client,
    embed_transport: OpenAiCompatEmbeddingTransport,
    route_url: reqwest::Url,
    in_flight_limit: Arc<tokio::sync::Semaphore>,
    state: Mutex<State>,
}

impl std::fmt::Debug for EmbeddingRouterClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddingRouterClient")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

impl EmbeddingRouterClient {
    /// A client of the gateway `config` names.
    ///
    /// # Errors
    ///
    /// [`ProxiimaError::Config`] for a base URL that is not `https://` or
    /// plaintext to a permitted host, carries a fragment, or carries an
    /// `owner` query parameter; a blank token; a timeout outside
    /// `(0, MAX_EMBED_REQUEST_TIMEOUT]`; a zero cache capacity; or
    /// `max_in_flight_lookups` outside
    /// `1..=tokio::sync::Semaphore::MAX_PERMITS`.
    pub fn new(config: EmbeddingRouterConfig) -> Result<Self, ProxiimaError> {
        // `Proxiima.Transport.outboundTransport`.
        validate_endpoint_url_for_hosts(
            &config.base_url,
            EndpointUrlPolicy::AllowLoopbackHttp,
            &config.plaintext_hosts,
        )
        .map_err(|err| {
            ProxiimaError::Config(format!(
                "embedding router URL: {err}; plaintext http is only permitted for loopback \
                 hosts and hosts named in PROXIIMA_PLAINTEXT_HOSTS"
            ))
        })?;
        let mut route_url = reqwest::Url::parse(&config.base_url)
            .map_err(|err| ProxiimaError::Config(format!("embedding router URL: {err}")))?;
        if route_url.fragment().is_some() {
            return Err(ProxiimaError::Config(
                "embedding router URL must not contain a fragment".into(),
            ));
        }
        if route_url
            .query_pairs()
            .any(|(key, _)| key.eq_ignore_ascii_case("owner"))
        {
            return Err(ProxiimaError::Config(
                "embedding router URL must not contain an `owner` query parameter".into(),
            ));
        }
        route_url.set_path(&format!(
            "{}/embeddings/route",
            route_url.path().trim_end_matches('/')
        ));
        if config
            .bearer_token
            .as_deref()
            .is_some_and(|token| token.trim().is_empty())
        {
            return Err(ProxiimaError::Config(
                "embedding router bearer token must not be blank".into(),
            ));
        }
        let max_timeout = proxiima_core::embedding::MAX_EMBED_REQUEST_TIMEOUT;
        if config.timeout.is_zero() || config.timeout > max_timeout {
            return Err(ProxiimaError::Config(format!(
                "embedding router timeout must be greater than zero and at most {} seconds",
                max_timeout.as_secs()
            )));
        }
        if config.cache_capacity == 0 {
            return Err(ProxiimaError::Config(
                "embedding router cache capacity must be at least one Owner".into(),
            ));
        }
        if config.max_in_flight_lookups == 0
            || config.max_in_flight_lookups > tokio::sync::Semaphore::MAX_PERMITS
        {
            return Err(ProxiimaError::Config(format!(
                "embedding router max_in_flight_lookups must be between 1 and {}",
                tokio::sync::Semaphore::MAX_PERMITS
            )));
        }
        let max_in_flight_lookups = config.max_in_flight_lookups;
        let http = endpoint_client(
            "embedding router",
            &route_url,
            "install root certificates",
            || {
                reqwest::Client::builder()
                    .timeout(config.timeout)
                    // A route answer decides where memory content goes: a
                    // redirect would let another host decide it.
                    .redirect(reqwest::redirect::Policy::none())
            },
        )?;
        let embed_transport = OpenAiCompatEmbeddingTransport::new(
            OpenAiCompatConfig::new(config.base_url.clone(), config.bearer_token.clone())
                .with_timeout(config.timeout)
                .with_plaintext_hosts(config.plaintext_hosts.clone()),
        )
        .map_err(|err| ProxiimaError::Config(format!("embedding router transport: {err}")))?
        .with_redacted_error_bodies();
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                http,
                embed_transport,
                route_url,
                in_flight_limit: Arc::new(tokio::sync::Semaphore::new(max_in_flight_lookups)),
                state: Mutex::default(),
            }),
        })
    }

    /// Forget `owner`'s route: the next lookup asks the gateway and builds
    /// new clients, and any lookup already under way (queued or in flight)
    /// for `owner` is superseded immediately so waiting callers retry without
    /// waiting on the old gateway response. Other Owners' cached routes and
    /// in-flight lookups are untouched.
    pub fn invalidate_owner(&self, owner: &OwnerId) {
        let invalidated = {
            let mut state = self.inner.lock();
            state.routes.remove(owner);
            state
                .fetching
                .remove(owner)
                .map(|in_flight| in_flight.invalidated)
        };
        if let Some(invalidated) = invalidated {
            invalidated.notify_waiters();
        }
    }

    /// Forget every Owner's route, as [`Self::invalidate_owner`] does for one.
    pub fn clear_cache(&self) {
        let invalidated: Vec<_> = {
            let mut state = self.inner.lock();
            state.routes.clear();
            state
                .fetching
                .drain()
                .map(|(_, in_flight)| in_flight.invalidated)
                .collect()
        };
        for notify in invalidated {
            notify.notify_waiters();
        }
    }
    fn prepare_lookup(
        &self,
        owner: &OwnerId,
        authoritative: bool,
        deadline: tokio::time::Instant,
    ) -> Result<LookupStep, EmbeddingRouteError> {
        let mut state = self.inner.lock();
        if !authoritative
            && let Some(route) = state.fresh(owner, Instant::now(), self.inner.config.cache_ttl)
        {
            return Ok(LookupStep::Cached(route));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(EmbeddingRouteError::new(format!(
                "embedding route for {owner}: timed out"
            )));
        }
        let mut superseded = None;
        if authoritative {
            if let Some(cached) = state.routes.get_mut(owner) {
                cached.standing = match cached.standing {
                    Standing::Served | Standing::Asked => Standing::Asked,
                    Standing::Refused => Standing::Refused,
                };
            }
            // Supersede a pre-existing non-authoritative lookup once, while
            // letting overlapping authoritative `route_fresh` callers coalesce
            // onto an already in-flight authoritative lookup instead of
            // cancelling each other.
            if state
                .fetching
                .get(owner)
                .is_some_and(|in_flight| !in_flight.authoritative)
            {
                superseded = state
                    .fetching
                    .remove(owner)
                    .map(|in_flight| in_flight.invalidated);
            }
        }
        if let Some(in_flight) = state.fetching.get_mut(owner) {
            in_flight.waiters += 1;
            let waiter = WaiterGuard {
                inner: Arc::clone(&self.inner),
                owner: *owner,
                fetch_id: in_flight.id,
            };
            return Ok(LookupStep::Await(
                in_flight.fetch.clone(),
                waiter,
                superseded,
            ));
        }
        let max_pending = self.inner.config.max_in_flight_lookups.saturating_mul(2);
        if state.fetching.len() >= max_pending {
            drop(state);
            if let Some(notify) = superseded {
                notify.notify_waiters();
            }
            return Err(EmbeddingRouteError::new(format!(
                "embedding route for {owner}: lookup queue is full \
                 ({max_pending} pending distinct owners)"
            )));
        }
        state.next_fetch += 1;
        let id = state.next_fetch;
        let abandoned = Arc::new(tokio::sync::Notify::new());
        let invalidated = Arc::new(tokio::sync::Notify::new());
        let fetch = tokio::spawn(Arc::clone(&self.inner).admit_and_fetch(
            *owner,
            id,
            deadline,
            Arc::clone(&abandoned),
            Arc::clone(&invalidated),
        ))
        .map(|joined| {
            joined.unwrap_or_else(|err| {
                Err(EmbeddingRouteError::new(format!(
                    "embedding route lookup task failed: {err}"
                )))
            })
        })
        .boxed()
        .shared();
        state.fetching.insert(
            *owner,
            InFlight {
                id,
                fetch: fetch.clone(),
                admitted: false,
                authoritative,
                waiters: 1,
                abandoned,
                invalidated,
            },
        );
        let waiter = WaiterGuard {
            inner: Arc::clone(&self.inner),
            owner: *owner,
            fetch_id: id,
        };
        Ok(LookupStep::Await(fetch, waiter, superseded))
    }

    async fn lookup(
        &self,
        owner: &OwnerId,
        authoritative: bool,
    ) -> Result<EmbeddingRoute, EmbeddingRouteError> {
        let deadline = lookup_deadline(self.inner.config.timeout, owner)?;
        for _ in 0..ROUTE_LOOKUP_ATTEMPTS {
            let (fetch, _waiter, superseded) =
                match self.prepare_lookup(owner, authoritative, deadline)? {
                    LookupStep::Cached(route) => return Ok(route),
                    LookupStep::Await(fetch, waiter, superseded) => (fetch, waiter, superseded),
                };
            if let Some(notify) = superseded {
                notify.notify_waiters();
            }
            let outcome = tokio::time::timeout_at(deadline, fetch)
                .await
                .map_err(|_| {
                    EmbeddingRouteError::new(format!("embedding route for {owner}: timed out"))
                })??;
            match outcome {
                Fetched::Answer(answer) => return Ok(answer.route),
                Fetched::Invalidated => {}
            }
        }
        Err(EmbeddingRouteError::new(format!(
            "embedding route for {owner}: invalidated during each of {ROUTE_LOOKUP_ATTEMPTS} lookups"
        )))
    }
}

enum LookupStep {
    Cached(EmbeddingRoute),
    Await(Fetch, WaiterGuard, Option<Arc<tokio::sync::Notify>>),
}

#[async_trait::async_trait]
impl EmbeddingRouter for EmbeddingRouterClient {
    async fn route(&self, owner: &OwnerId) -> Result<EmbeddingRoute, EmbeddingRouteError> {
        self.lookup(owner, false).await
    }

    async fn route_fresh(&self, owner: &OwnerId) -> Result<EmbeddingRoute, EmbeddingRouteError> {
        self.lookup(owner, true).await
    }
}

/// The gateway's answer for one Owner, its clients built.
#[derive(Clone)]
struct Answer {
    revision: u64,
    current: Option<Target>,
    next: Option<Target>,
    route: EmbeddingRoute,
    /// Each target with the client built for it, current then next.
    clients: Vec<(Target, BoundEmbeddingClient)>,
}

impl Answer {
    fn same_targets(&self, other: &Self) -> bool {
        self.current == other.current && self.next == other.next
    }
}

/// What one lookup gives its callers.
#[derive(Clone)]
enum Fetched {
    Answer(Box<Answer>),
    /// An invalidation came after the lookup began: its outcome is
    /// superseded, and the caller asks again.
    Invalidated,
}

struct InFlight {
    id: u64,
    fetch: Fetch,
    admitted: bool,
    authoritative: bool,
    waiters: usize,
    abandoned: Arc<tokio::sync::Notify>,
    invalidated: Arc<tokio::sync::Notify>,
}

/// Counts live callers awaiting a coalesced lookup. When the last caller
/// drops before the lookup acquires a gateway slot (`!admitted`), it removes
/// the queued entry immediately and wakes the waiting task so no gateway slot
/// or HTTP request is spent. Once admitted, dropping callers leaves the
/// in-flight HTTP request running so later callers coalesce onto it instead of
/// wedging or duplicating the request.
struct WaiterGuard {
    inner: Arc<Inner>,
    owner: OwnerId,
    fetch_id: u64,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let abandoned = {
            let mut state = self.inner.lock();
            let should_cancel = if let Some(in_flight) = state.fetching.get_mut(&self.owner)
                && in_flight.id == self.fetch_id
            {
                in_flight.waiters = in_flight.waiters.saturating_sub(1);
                in_flight.waiters == 0 && !in_flight.admitted
            } else {
                false
            };
            if should_cancel {
                state
                    .fetching
                    .remove(&self.owner)
                    .map(|in_flight| in_flight.abandoned)
            } else {
                None
            }
        };
        if let Some(abandoned) = abandoned {
            abandoned.notify_waiters();
        }
    }
}

type Fetch = Shared<BoxFuture<'static, Result<Fetched, EmbeddingRouteError>>>;

struct Cached {
    answer: Answer,
    fetched_at: Instant,
    standing: Standing,
}

/// Whether a kept answer is served, and which answer replaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standing {
    /// Served until the cache TTL runs out; then an answer at its revision
    /// with its targets, or a later one, replaces it.
    Served,
    /// A caller asked the gateway itself: served to nobody, and replaced as
    /// an expired answer is.
    Asked,
    /// The gateway refused an embed call routed at its revision: served to
    /// nobody, and replaced only by a later revision.
    Refused,
}

impl Cached {
    fn served(&self, now: Instant, ttl: Duration) -> bool {
        self.standing == Standing::Served && now.saturating_duration_since(self.fetched_at) < ttl
    }

    /// Whether an answer at `revision` is below what this kept answer
    /// admits.
    fn refuses(&self, revision: u64) -> bool {
        match self.standing {
            Standing::Served | Standing::Asked => revision < self.answer.revision,
            Standing::Refused => revision <= self.answer.revision,
        }
    }
}

#[derive(Default)]
struct State {
    routes: HashMap<OwnerId, Cached>,
    /// The one lookup under way (queued or active) per Owner, with its unique
    /// number, admission state, and live waiter count. `invalidate_owner`
    /// removes that Owner's slot and `clear_cache` clears all slots, so a
    /// lookup's number remaining in this map proves no invalidation superseded
    /// it.
    fetching: HashMap<OwnerId, InFlight>,
    next_fetch: u64,
}

impl State {
    fn fresh(&self, owner: &OwnerId, now: Instant, ttl: Duration) -> Option<EmbeddingRoute> {
        self.routes
            .get(owner)
            .filter(|cached| cached.served(now, ttl))
            .map(|cached| cached.answer.route.clone())
    }

    /// The clients `owner`'s last answer built when it was at `revision`,
    /// kept for targets the next answer at that revision names again. A
    /// client names its route's revision on every call, so another revision
    /// builds its own.
    fn clients(&self, owner: &OwnerId, revision: u64) -> Vec<(Target, BoundEmbeddingClient)> {
        self.routes
            .get(owner)
            .filter(|cached| cached.answer.revision == revision)
            .map(|cached| cached.answer.clients.clone())
            .unwrap_or_default()
    }

    /// Mark `owner`'s kept answer refused while it is still at `revision`,
    /// which the gateway refused: the next lookup asks the gateway, and the
    /// kept answer refuses an answer at `revision` or older. A later
    /// revision kept since stays served.
    fn supersede(&mut self, owner: &OwnerId, revision: u64) {
        if let Some(cached) = self
            .routes
            .get_mut(owner)
            .filter(|cached| cached.answer.revision == revision)
        {
            cached.standing = Standing::Refused;
        }
    }

    /// Claim and remove `owner`'s in-flight slot if `fetch_id` still owns it.
    /// Returns `false` when an invalidation cleared or replaced the slot.
    fn claim_finish(&mut self, owner: OwnerId, fetch_id: u64) -> bool {
        if self
            .fetching
            .get(&owner)
            .is_some_and(|in_flight| in_flight.id == fetch_id)
        {
            self.fetching.remove(&owner);
            true
        } else {
            false
        }
    }

    /// Keep `answer` for `owner` and give it to the caller, unless an
    /// invalidation came after its lookup began (the caller asks again), the
    /// kept answer refuses its revision (a later revision, or the same one
    /// the gateway refused: a served one, which a lookup that overlapped
    /// this one stored, is the caller's answer; any other refuses the answer
    /// and stays kept), or the same revision is kept with different
    /// `current` or `next` targets (refused while keeping the prior answer).
    fn store(
        &mut self,
        owner: OwnerId,
        answer: Answer,
        fetch_id: u64,
        now: Instant,
        bounds: (Duration, usize),
    ) -> Result<Fetched, EmbeddingRouteError> {
        let (ttl, capacity) = bounds;
        if !self.claim_finish(owner, fetch_id) {
            return Ok(Fetched::Invalidated);
        }
        if let Some(kept) = self.routes.get(&owner) {
            if kept.refuses(answer.revision) {
                if kept.served(now, ttl) {
                    return Ok(Fetched::Answer(Box::new(kept.answer.clone())));
                }
                return Err(EmbeddingRouteError::stale_revision(
                    &owner,
                    answer.revision,
                    kept.answer.revision,
                ));
            }
            if kept.answer.revision == answer.revision && !kept.answer.same_targets(&answer) {
                return Err(EmbeddingRouteError::new(format!(
                    "embedding route for {owner}: the gateway answered different targets for revision {}",
                    answer.revision
                )));
            }
        }
        if !self.routes.contains_key(&owner) && self.routes.len() >= capacity {
            self.routes.retain(|_, cached| cached.served(now, ttl));
            if self.routes.len() >= capacity
                && let Some(oldest) = self
                    .routes
                    .iter()
                    .min_by_key(|(_, cached)| cached.fetched_at)
                    .map(|(owner, _)| *owner)
            {
                self.routes.remove(&oldest);
            }
        }
        self.routes.insert(
            owner,
            Cached {
                answer: answer.clone(),
                fetched_at: now,
                standing: Standing::Served,
            },
        );
        Ok(Fetched::Answer(Box::new(answer)))
    }
}

struct FinishGuard {
    inner: Arc<Inner>,
    owner: OwnerId,
    fetch_id: u64,
    armed: bool,
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.inner.lock().claim_finish(self.owner, self.fetch_id);
        }
    }
}

/// When a lookup that starts now is given up.
fn lookup_deadline(
    timeout: Duration,
    owner: &OwnerId,
) -> Result<tokio::time::Instant, EmbeddingRouteError> {
    tokio::time::Instant::now()
        .checked_add(timeout.min(ROUTE_LOOKUP_TIMEOUT))
        .ok_or_else(|| {
            EmbeddingRouteError::new(format!(
                "embedding route for {owner}: lookup timeout overflows monotonic clock"
            ))
        })
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock leaves only a cache behind.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Wait for one in-flight gateway slot (exiting immediately if all callers
    /// cancel or an invalidation supersedes the lookup before admission) and
    /// then run [`Self::fetch`] while holding the permit until completion. The
    /// `deadline` of the caller that began it ends both, also when that caller
    /// is gone by then.
    async fn admit_and_fetch(
        self: Arc<Self>,
        owner: OwnerId,
        fetch_id: u64,
        deadline: tokio::time::Instant,
        abandoned: Arc<tokio::sync::Notify>,
        invalidated: Arc<tokio::sync::Notify>,
    ) -> Result<Fetched, EmbeddingRouteError> {
        let mut guard = FinishGuard {
            inner: Arc::clone(&self),
            owner,
            fetch_id,
            armed: true,
        };
        let permit = {
            let abandoned_notified = abandoned.notified();
            tokio::pin!(abandoned_notified);
            abandoned_notified.as_mut().enable();
            let invalidated_notified = invalidated.notified();
            tokio::pin!(invalidated_notified);
            invalidated_notified.as_mut().enable();
            if self
                .lock()
                .fetching
                .get(&owner)
                .is_none_or(|in_flight| in_flight.id != fetch_id)
            {
                guard.armed = false;
                return Ok(Fetched::Invalidated);
            }
            tokio::select! {
                biased;
                () = &mut abandoned_notified => {
                    guard.armed = false;
                    return Ok(Fetched::Invalidated);
                }
                () = &mut invalidated_notified => {
                    guard.armed = false;
                    return Ok(Fetched::Invalidated);
                }
                acquired = tokio::time::timeout_at(
                    deadline,
                    Arc::clone(&self.in_flight_limit).acquire_owned(),
                ) => match acquired {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        guard.armed = false;
                        return if self.lock().claim_finish(owner, fetch_id) {
                            Err(EmbeddingRouteError::new("embedding route lookup limiter closed"))
                        } else {
                            Ok(Fetched::Invalidated)
                        };
                    }
                    Err(_) => {
                        guard.armed = false;
                        return if self.lock().claim_finish(owner, fetch_id) {
                            Err(EmbeddingRouteError::new(format!(
                                "embedding route lookup for {owner} timed out waiting for an \
                                 in-flight gateway slot"
                            )))
                        } else {
                            Ok(Fetched::Invalidated)
                        };
                    }
                },
            }
        };
        if deadline
            .checked_duration_since(tokio::time::Instant::now())
            .is_none_or(|remaining| remaining.is_zero())
        {
            drop(permit);
            guard.armed = false;
            return if self.lock().claim_finish(owner, fetch_id) {
                Err(EmbeddingRouteError::new(format!(
                    "embedding route lookup for {owner} timed out before sending request"
                )))
            } else {
                Ok(Fetched::Invalidated)
            };
        }
        {
            let mut state = self.lock();
            let Some(in_flight) = state
                .fetching
                .get_mut(&owner)
                .filter(|in_flight| in_flight.id == fetch_id)
            else {
                drop(state);
                drop(permit);
                guard.armed = false;
                return Ok(Fetched::Invalidated);
            };
            in_flight.admitted = true;
        }
        guard.armed = false;
        let _permit = permit;
        self.fetch(owner, fetch_id, deadline, invalidated).await
    }

    async fn fetch(
        self: Arc<Self>,
        owner: OwnerId,
        fetch_id: u64,
        deadline: tokio::time::Instant,
        invalidated: Arc<tokio::sync::Notify>,
    ) -> Result<Fetched, EmbeddingRouteError> {
        let mut guard = FinishGuard {
            inner: Arc::clone(&self),
            owner,
            fetch_id,
            armed: true,
        };
        let invalidated_notified = invalidated.notified();
        tokio::pin!(invalidated_notified);
        invalidated_notified.as_mut().enable();
        if self
            .lock()
            .fetching
            .get(&owner)
            .is_none_or(|in_flight| in_flight.id != fetch_id)
        {
            guard.armed = false;
            return Ok(Fetched::Invalidated);
        }
        let lookup_res = tokio::select! {
            biased;
            () = &mut invalidated_notified => {
                guard.armed = false;
                return Ok(Fetched::Invalidated);
            }
            res = self.lookup(&owner, deadline) => res,
        };
        let built = match lookup_res {
            Ok(wire) => {
                let previous = self.lock().clients(&owner, wire.revision);
                self.build(owner, wire, &previous).map_err(|err| {
                    EmbeddingRouteError::new(format!("embedding route for {owner}: {err}"))
                })
            }
            Err(err) => Err(err),
        };
        let mut state = self.lock();
        guard.armed = false;
        match built {
            Ok(answer) => state.store(
                owner,
                answer,
                fetch_id,
                Instant::now(),
                (self.config.cache_ttl, self.config.cache_capacity),
            ),
            Err(err) => {
                if state.claim_finish(owner, fetch_id) {
                    Err(err)
                } else {
                    Ok(Fetched::Invalidated)
                }
            }
        }
    }

    async fn lookup(
        &self,
        owner: &OwnerId,
        deadline: tokio::time::Instant,
    ) -> Result<WireRoute, EmbeddingRouteError> {
        let refused = |reason: String| {
            EmbeddingRouteError::new(format!("embedding route for {owner}: {reason}"))
        };
        let Some(remaining) = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .filter(|remaining| !remaining.is_zero())
        else {
            return Err(refused("timed out".into()));
        };
        let mut url = self.route_url.clone();
        url.query_pairs_mut()
            .append_pair("owner", &owner.into_inner().to_string());
        let mut request = self.http.get(url).timeout(remaining);
        if let Some(token) = &self.config.bearer_token {
            request = request.bearer_auth(token);
        }
        let body = tokio::time::timeout_at(deadline, async {
            let mut response = request.send().await.map_err(|err| {
                refused(format!("HTTP send: {}", error_causes(&err.without_url())))
            })?;
            let status = response.status();
            if status.is_redirection() {
                return Err(refused(format!("{status}: redirects are refused")));
            }
            if status != reqwest::StatusCode::OK {
                return Err(refused(format!("the gateway answered {status}")));
            }
            let mut body = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|err| refused(format!("HTTP body read: {}", err.without_url())))?
            {
                if chunk.len() > ROUTE_BODY_BYTES.saturating_sub(body.len()) {
                    return Err(refused(format!(
                        "the answer exceeds {ROUTE_BODY_BYTES} bytes"
                    )));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(body)
        })
        .await
        .map_err(|_| refused("HTTP timeout".into()))??;
        serde_json::from_slice(&body).map_err(|err| {
            let category = match err.classify() {
                serde_json::error::Category::Io => "io",
                serde_json::error::Category::Syntax => "syntax",
                serde_json::error::Category::Data => "data",
                serde_json::error::Category::Eof => "eof",
            };
            refused(format!(
                "malformed JSON answer ({category} at line {}, column {})",
                err.line(),
                err.column()
            ))
        })
    }

    /// Check the answer's targets and build its clients, keeping a client
    /// `previous` built for an equal target.
    fn build(
        self: &Arc<Self>,
        owner: OwnerId,
        wire: WireRoute,
        previous: &[(Target, BoundEmbeddingClient)],
    ) -> Result<Answer, EmbeddingRouteError> {
        if wire.revision > MAX_ROUTE_REVISION {
            return Err(EmbeddingRouteError::new(format!(
                "embedding route for {owner}: the gateway answered revision {}, above the \
                 largest storable revision {MAX_ROUTE_REVISION}",
                wire.revision
            )));
        }
        let revision = wire.revision;
        let mut clients = Vec::with_capacity(2);
        let mut bind = |wire: Option<WireEmbeddingTarget>| {
            wire.map(|wire| {
                let target = Target::parse(wire)?;
                let client = match previous.iter().find(|(kept, _)| *kept == target) {
                    Some((_, client)) => client.clone(),
                    None => self.client(owner, revision, &target)?,
                };
                clients.push((target.clone(), client.clone()));
                Ok::<_, EmbeddingRouteError>((target, client))
            })
            .transpose()
        };
        let (current_target, current_client) = bind(wire.current)?.unzip();
        let (next_target, next_client) = bind(wire.next)?.unzip();
        // A move between two widths of the same model sends identical POST
        // bodies (same model, no `dimensions`) unless at least one side sets
        // `matryoshka: true`. Refuse that unrepresentable route at parsing.
        if let (Some(current), Some(next)) = (&current_target, &next_target)
            && current.model_id == next.model_id
            && !current.matryoshka
            && !next.matryoshka
        {
            return Err(EmbeddingRouteError::new(format!(
                "embedding route cannot move model `{}` across dimensions ({} -> {}) \
                 with matryoshka false on both targets",
                current.model_id, current.dim, next.dim,
            )));
        }
        // `Proxiima.Embeddings.routeOfTargets`.
        let route = match (current_client, next_client) {
            (None, None) => EmbeddingRoute::none(),
            (Some(current), None) => EmbeddingRoute::current(current),
            (current, Some(next)) => EmbeddingRoute::moving(current, next)?,
        }
        .with_revision(wire.revision);
        Ok(Answer {
            revision: wire.revision,
            current: current_target,
            next: next_target,
            route,
            clients,
        })
    }

    fn client(
        self: &Arc<Self>,
        owner: OwnerId,
        revision: u64,
        target: &Target,
    ) -> Result<BoundEmbeddingClient, EmbeddingRouteError> {
        let caps = EmbedCaps::new(target.dim.width_u32(), target.matryoshka)
            .with_max_input_chars(target.max_input_chars);
        let client = self
            .embed_transport
            .client(target.model_id.clone(), caps)
            .map_err(|err| EmbeddingRouteError::new(err.to_string()))?
            .with_owner(owner)
            .with_route_revision(revision);
        let client = RevisionBound {
            client,
            owner,
            revision,
            router: Arc::downgrade(self),
        };
        let mut instructions = QueryInstructions::default();
        if let Some(instruction) = &target.query_instruction {
            instructions = instructions.with_instruction(QueryTask::DEFAULT, instruction.clone());
        }
        Ok(BoundEmbeddingClient::bind(Arc::new(client))?.with_query_instructions(instructions))
    }
}

/// A client of one Owner's route at one revision. The gateway refusing that
/// revision as stale says it published a later one: the refusal supersedes
/// that revision, and no other, in the router's cache. The router is held
/// weakly, since its cache holds this client.
#[derive(Debug)]
struct RevisionBound {
    client: OpenAiCompatEmbeddingClient,
    owner: OwnerId,
    revision: u64,
    router: Weak<Inner>,
}

impl RevisionBound {
    fn read<T>(&self, answer: Result<T, LlmError>) -> Result<T, LlmError> {
        if let Err(LlmError::Retryable {
            status: Some(status),
            ..
        }) = &answer
            && (reqwest::StatusCode::CONFLICT == *status
                || reqwest::StatusCode::PRECONDITION_FAILED == *status)
            && let Some(router) = self.router.upgrade()
        {
            router.lock().supersede(&self.owner, self.revision);
        }
        answer
    }
}

#[async_trait::async_trait]
impl EmbeddingClient for RevisionBound {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        self.read(self.client.embed(text).await)
    }

    async fn embed_query(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        self.read(self.client.embed_query(text).await)
    }

    async fn embed_many(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        self.read(self.client.embed_many(texts).await)
    }

    fn batches_requests(&self) -> bool {
        self.client.batches_requests()
    }

    fn model_id(&self) -> &str {
        self.client.model_id()
    }

    fn dim(&self) -> usize {
        self.client.dim()
    }
}

/// A route answer as the gateway sends it. `current` and `next` must each be
/// present, as `null` or a target: with `deserialize_with`, serde refuses an
/// omitted field instead of reading it as `null`, so a truncated answer is
/// never an absent route.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRoute {
    #[serde(deserialize_with = "Option::deserialize")]
    current: Option<WireEmbeddingTarget>,
    #[serde(deserialize_with = "Option::deserialize")]
    next: Option<WireEmbeddingTarget>,
    revision: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireEmbeddingTarget {
    model_id: String,
    dim: usize,
    #[serde(default)]
    matryoshka: bool,
    #[serde(default)]
    max_input_chars: Option<u32>,
    #[serde(default)]
    query_instruction: Option<String>,
}

const fn default_max_input_chars() -> u32 {
    proxiima_core::ledger!(Proxiima.Embeddings.inputCapDefault)
}

/// One model a route names, checked where the answer enters.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    model_id: String,
    dim: EmbeddingDim,
    matryoshka: bool,
    max_input_chars: NonZeroU32,
    query_instruction: Option<QueryInstruction>,
}

/// Maximum UTF-8 byte length accepted for a routed `model_id`, keeping every
/// composite PostgreSQL B-tree key `(owner_id, entity_id, model_id, dim)` and
/// `(entity_id, model_id, dim, embedding_version, chunk_ordinal)` well inside
/// PostgreSQL's index tuple limit.
pub const MAX_ROUTE_MODEL_ID_BYTES: usize = 256;

impl Target {
    fn parse(wire: WireEmbeddingTarget) -> Result<Self, EmbeddingRouteError> {
        if wire.model_id.trim().is_empty() {
            return Err(EmbeddingRouteError::new("a route target names no model"));
        }
        if wire.model_id.chars().any(char::is_control) {
            return Err(EmbeddingRouteError::new(
                "a route target's model_id must not contain NUL or control characters",
            ));
        }
        if wire.model_id.len() > MAX_ROUTE_MODEL_ID_BYTES {
            return Err(EmbeddingRouteError::new(format!(
                "a route target's model_id is {} bytes, exceeding the \
                 {MAX_ROUTE_MODEL_ID_BYTES}-byte limit",
                wire.model_id.len(),
            )));
        }
        let dim = EmbeddingDim::try_from(wire.dim)?;
        let floor = proxiima_core::embedding::MIN_EMBED_INPUT_CAP_CHARS;
        let raw_max_input_chars = wire.max_input_chars.unwrap_or_else(default_max_input_chars);
        let max_input_chars = NonZeroU32::new(raw_max_input_chars)
            .filter(|max| usize::try_from(max.get()).is_ok_and(|max| max >= floor))
            .ok_or_else(|| {
                EmbeddingRouteError::new(format!(
                    "a route target's max_input_chars {raw_max_input_chars} is below the \
                     {floor}-character floor",
                ))
            })?;
        let query_instruction = wire
            .query_instruction
            .map(QueryInstruction::new)
            .transpose()
            .map_err(|_| {
                EmbeddingRouteError::new(
                    "a route target's query_instruction must contain the {query} placeholder",
                )
            })?;
        if let Some(instruction) = &query_instruction {
            let max_expanded = usize::try_from(max_input_chars.get())
                .unwrap_or(usize::MAX)
                .min(ROUTE_BODY_BYTES);
            let worst_case =
                instruction.rendered_len_chars(proxiima_core::catalog::MAX_QUERY_CHARS);
            if worst_case > max_expanded {
                return Err(EmbeddingRouteError::new(format!(
                    "a route target's query_instruction expands a max-length query to \
                     {worst_case} characters, exceeding the {max_expanded}-character cap",
                )));
            }
        }
        Ok(Self {
            model_id: wire.model_id,
            dim,
            matryoshka: wire.matryoshka,
            max_input_chars,
            query_instruction,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(n: u128) -> OwnerId {
        OwnerId::new(uuid::Uuid::from_u128(n))
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_does_not_take_as_long_as_an_embedding_call_may() {
        let waits = |timeout| {
            let deadline = lookup_deadline(timeout, &owner(1)).expect("deadline");
            deadline - tokio::time::Instant::now()
        };
        let request = proxiima_core::embedding::DEFAULT_EMBED_REQUEST_TIMEOUT;
        assert_eq!(waits(request), ROUTE_LOOKUP_TIMEOUT);
        let shorter = Duration::from_secs(1);
        assert_eq!(waits(shorter), shorter);
    }

    fn answer(revision: u64) -> Answer {
        Answer {
            revision,
            current: None,
            next: None,
            route: EmbeddingRoute::none(),
            clients: Vec::new(),
        }
    }

    fn target(model: &str, dim: EmbeddingDim) -> Target {
        Target {
            model_id: model.to_owned(),
            dim,
            matryoshka: false,
            max_input_chars: NonZeroU32::new(default_max_input_chars()).expect("positive default"),
            query_instruction: None,
        }
    }

    fn answer_with(revision: u64, current: Option<Target>, next: Option<Target>) -> Answer {
        Answer {
            revision,
            current,
            next,
            route: EmbeddingRoute::none(),
            clients: Vec::new(),
        }
    }

    const BOUNDS: (Duration, usize) = (Duration::from_secs(10), 2);

    fn began(state: &mut State, owner: OwnerId) -> u64 {
        state.next_fetch += 1;
        let fetch = futures::future::ready(Ok(Fetched::Answer(Box::new(answer(0)))))
            .boxed()
            .shared();
        state.fetching.insert(
            owner,
            InFlight {
                id: state.next_fetch,
                fetch,
                admitted: true,
                authoritative: false,
                waiters: 1,
                abandoned: Arc::new(tokio::sync::Notify::new()),
                invalidated: Arc::new(tokio::sync::Notify::new()),
            },
        );
        state.next_fetch
    }

    /// The revision of what `store` gave the caller; `None` when superseded.
    fn stored(outcome: Result<Fetched, EmbeddingRouteError>) -> Option<u64> {
        match outcome.expect("an answer, not a refusal") {
            Fetched::Answer(answer) => Some(answer.revision),
            Fetched::Invalidated => None,
        }
    }

    #[test]
    fn an_answer_is_reused_until_it_expires() {
        let mut state = State::default();
        let at = Instant::now();
        let first = began(&mut state, owner(1));
        assert_eq!(
            stored(state.store(owner(1), answer(1), first, at, BOUNDS)),
            Some(1)
        );
        assert!(state.fetching.is_empty(), "the lookup is done");
        assert!(
            state
                .fresh(&owner(1), at + Duration::from_secs(9), BOUNDS.0)
                .is_some()
        );
        assert!(state.fresh(&owner(1), at + BOUNDS.0, BOUNDS.0).is_none());
    }

    #[test]
    fn an_invalidated_lookup_keeps_nothing_and_is_asked_again() {
        let mut state = State::default();
        let at = Instant::now();
        let before = began(&mut state, owner(1));
        let other = began(&mut state, owner(2));
        // Invalidating owner(1) removes only owner(1)'s slot.
        state.routes.remove(&owner(1));
        state.fetching.remove(&owner(1));
        assert_eq!(
            stored(state.store(owner(1), answer(1), before, at, BOUNDS)),
            None
        );
        assert!(state.fresh(&owner(1), at, BOUNDS.0).is_none());
        // Owner(2)'s in-flight lookup is completely unaffected.
        assert_eq!(
            stored(state.store(owner(2), answer(1), other, at, BOUNDS)),
            Some(1)
        );
        assert!(state.fresh(&owner(2), at, BOUNDS.0).is_some());
    }

    #[test]
    fn an_older_revision_never_replaces_a_newer_one() {
        let mut state = State::default();
        let at = Instant::now();
        let newer = began(&mut state, owner(1));
        state
            .store(owner(1), answer(2), newer, at, BOUNDS)
            .expect("kept");
        // An overlapping lookup's older answer gives way to the fresh newer one.
        let older = began(&mut state, owner(1));
        assert_eq!(
            stored(state.store(owner(1), answer(1), older, at, BOUNDS)),
            Some(2)
        );
        // Once the newer answer has expired, an older one is refused, and
        // the newer revision stays kept for the next lookup.
        for _ in 0..2 {
            let later = began(&mut state, owner(1));
            let refused = state
                .store(owner(1), answer(1), later, at + BOUNDS.0, BOUNDS)
                .map(|_| ())
                .expect_err("revision 1 after revision 2");
            assert_eq!(
                refused.stale(),
                Some(proxiima_core::embedding::StaleRouteRevision {
                    received: 1,
                    required: 2,
                })
            );
            assert_eq!(state.routes[&owner(1)].answer.revision, 2);
        }
        let caught_up = began(&mut state, owner(1));
        assert_eq!(
            stored(state.store(owner(1), answer(2), caught_up, at + BOUNDS.0, BOUNDS)),
            Some(2)
        );
    }

    #[test]
    fn a_full_cache_drops_expired_then_oldest_answers() {
        let mut state = State::default();
        let at = Instant::now();
        for (n, seconds) in [(1, 0), (2, 5)] {
            let fetch = began(&mut state, owner(n));
            state
                .store(
                    owner(n),
                    answer(1),
                    fetch,
                    at + Duration::from_secs(seconds),
                    BOUNDS,
                )
                .expect("kept");
        }
        let third = began(&mut state, owner(3));
        state
            .store(
                owner(3),
                answer(1),
                third,
                at + Duration::from_secs(6),
                BOUNDS,
            )
            .expect("kept");
        assert!(!state.routes.contains_key(&owner(1)), "the oldest goes");
        assert_eq!(state.routes.len(), 2);
        let fourth = began(&mut state, owner(4));
        state
            .store(
                owner(4),
                answer(1),
                fourth,
                at + Duration::from_secs(15),
                BOUNDS,
            )
            .expect("kept");
        assert!(
            !state.routes.contains_key(&owner(2)),
            "an expired answer goes"
        );
        assert!(state.routes.contains_key(&owner(3)) && state.routes.contains_key(&owner(4)));
    }

    #[test]
    fn a_conflicting_answer_at_equal_revision_is_refused_and_keeps_the_prior_route() {
        let mut state = State::default();
        let at = Instant::now();
        let m768 = target("m768", EmbeddingDim::D768);
        let m1024 = target("m1024", EmbeddingDim::D1024);

        let initial = began(&mut state, owner(1));
        state
            .store(
                owner(1),
                answer_with(2, Some(m768.clone()), None),
                initial,
                at,
                BOUNDS,
            )
            .expect("initial revision 2 stored");

        // Same revision with matching targets refreshes cleanly.
        let refresh = began(&mut state, owner(1));
        assert_eq!(
            stored(state.store(
                owner(1),
                answer_with(2, Some(m768.clone()), None),
                refresh,
                at + BOUNDS.0,
                BOUNDS,
            )),
            Some(2)
        );

        // Same revision with conflicting targets (absent, different model, or
        // swapped position) is refused both while fresh and after expiry, and
        // retains the prior revision 2 targets.
        for (when, conflicting) in [
            (at + BOUNDS.0, answer_with(2, None, None)),
            (
                at + BOUNDS.0 + BOUNDS.0,
                answer_with(2, Some(m1024.clone()), None),
            ),
            (
                at + BOUNDS.0 + BOUNDS.0,
                answer_with(2, None, Some(m768.clone())),
            ),
        ] {
            let fetch = began(&mut state, owner(1));
            let err = state
                .store(owner(1), conflicting, fetch, when, BOUNDS)
                .map(|_| ())
                .expect_err("conflicting targets at revision 2");
            assert!(
                err.to_string().contains("different targets for revision 2"),
                "{err}"
            );
            assert_eq!(state.routes[&owner(1)].answer.current, Some(m768.clone()));
            assert_eq!(state.routes[&owner(1)].answer.next, None);
        }

        // Raising the revision replaces the route.
        let next_rev = began(&mut state, owner(1));
        assert_eq!(
            stored(state.store(
                owner(1),
                answer_with(3, Some(m1024.clone()), None),
                next_rev,
                at + BOUNDS.0 + BOUNDS.0,
                BOUNDS,
            )),
            Some(3)
        );
        assert_eq!(state.routes[&owner(1)].answer.current, Some(m1024));
    }

    #[test]
    fn route_target_refuses_nul_control_and_overlong_model_ids() {
        for bad in [
            "model\0id".to_owned(),
            "model\nid".to_owned(),
            "a".repeat(MAX_ROUTE_MODEL_ID_BYTES + 1),
        ] {
            let err = Target::parse(WireEmbeddingTarget {
                model_id: bad,
                dim: 768,
                matryoshka: false,
                max_input_chars: None,
                query_instruction: None,
            })
            .expect_err("invalid model_id must be refused at HTTP boundary");
            assert!(
                err.to_string().contains("model_id"),
                "unexpected error message: {err}"
            );
        }

        let boundary = "m".repeat(MAX_ROUTE_MODEL_ID_BYTES);
        let parsed = Target::parse(WireEmbeddingTarget {
            model_id: boundary.clone(),
            dim: 768,
            matryoshka: false,
            max_input_chars: None,
            query_instruction: None,
        })
        .expect("256-byte model_id is valid");
        assert_eq!(parsed.model_id, boundary);
    }
}
