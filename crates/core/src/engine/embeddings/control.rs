//! Shared client admission for embedding calls, plus observed queue routes.
//!
//! Admission never queues: a provider takes concurrent requests and queues or
//! refuses what exceeds its capacity. Admission only refuses calls a client
//! has been told to stop: a configuration fault stops every call, a transient
//! backoff stops background work while search queries still go out.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use tokio::time::Instant;

use crate::OwnerId;
use crate::embedding::{
    EmbeddingClient, EmbeddingConfigurationFault, EmbeddingInputRefusal, EmbeddingRoute,
    EmbeddingRuntimePolicy, EmbeddingSpace, LlmError,
};

const MAX_BACKOFF: Duration = Duration::from_mins(15);
/// The longest a provider's `Retry-After` hint holds a client back. A hint beyond a day (or one
/// that overflows a duration) would otherwise stall the route until the process restarts.
const MAX_RETRY_AFTER: Duration = Duration::from_hours(24);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn next_backoff(previous: Option<Duration>, base: Duration) -> Duration {
    previous
        .map_or(base, |delay| delay.saturating_mul(2))
        .min(MAX_BACKOFF.max(base))
}

#[derive(Debug, Clone, Copy)]
struct Wait {
    since: Instant,
    delay: Duration,
    backoff: Duration,
    status: Option<u16>,
}

impl Wait {
    fn remaining(self, now: Instant) -> Duration {
        self.delay
            .saturating_sub(now.saturating_duration_since(self.since))
    }
}

#[derive(Debug, Default)]
enum ClientState {
    #[default]
    Ready,
    Waiting(Wait),
    Paused(EmbeddingConfigurationFault),
}

impl ClientState {
    // `Proxiima.Embeddings.admitCall` uses the active backoff, after checking expiry.
    fn refusal(&self, admission: Admission, now: Instant) -> Option<LlmError> {
        match (self, admission) {
            (Self::Ready, _) | (Self::Waiting(_), Admission::Query) => None,
            (Self::Paused(fault), _) => Some(LlmError::Configuration(*fault)),
            (Self::Waiting(wait), Admission::Background) => {
                let remaining = wait.remaining(now);
                (!remaining.is_zero()).then_some(LlmError::BackedOff {
                    status: wait.status,
                    retry_after: remaining,
                })
            }
        }
    }

    fn settle<T>(&mut self, result: &Result<T, LlmError>, base: Duration, now: Instant) {
        let (status, retry_after) = match result {
            Ok(_)
            | Err(LlmError::InputRefused(
                EmbeddingInputRefusal::PayloadTooLarge
                | EmbeddingInputRefusal::UnprocessableContent
                | EmbeddingInputRefusal::BadRequest,
            )) => {
                *self = Self::Ready;
                return;
            }
            // Neither reached the provider: a local cap refuses before
            // sending, and a backed-off client withholds the call.
            Err(
                LlmError::InputRefused(EmbeddingInputRefusal::LocalCap { .. })
                | LlmError::BackedOff { .. },
            ) => return,
            Err(LlmError::Configuration(fault)) => {
                *self = Self::Paused(*fault);
                return;
            }
            Err(LlmError::Retryable {
                status,
                retry_after,
                ..
            }) => (*status, *retry_after),
            Err(LlmError::Internal(_)) => (None, None),
        };
        let previous = match self {
            Self::Waiting(wait) => Some(wait.backoff),
            Self::Ready | Self::Paused(_) => None,
        };
        let backoff = next_backoff(previous, base);
        *self = Self::Waiting(Wait {
            since: now,
            delay: backoff.max(retry_after.unwrap_or_default().min(MAX_RETRY_AFTER)),
            backoff,
            status,
        });
    }
}

/// What a call is, fixed by the operation the engine invokes: a search query
/// through [`EmbeddingClient::embed_query`], anything else is background work.
#[derive(Debug, Clone, Copy)]
enum Admission {
    /// Indexing and maintenance: owns the client's transient backoff.
    Background,
    /// A search query: one small request a caller waits for. It passes a
    /// backoff that background work published, and its own transient failure
    /// goes back to its caller without backing the client off.
    Query,
}

#[derive(Debug, Default)]
struct SharedState {
    value: ClientState,
    refusal_generation: u64,
}

impl SharedState {
    fn refusal(&self, admission: Admission, now: Instant) -> Option<LlmError> {
        self.value.refusal(admission, now)
    }

    /// Whether the client may accept more background work.
    fn blocked(&self, now: Instant) -> bool {
        self.refusal(Admission::Background, now).is_some()
    }

    fn settle<T>(
        &mut self,
        result: &Result<T, LlmError>,
        admission: Admission,
        generation: u64,
        base: Duration,
        now: Instant,
    ) {
        if matches!(admission, Admission::Query)
            && !matches!(result, Err(LlmError::Configuration(_)))
        {
            return;
        }
        // The generation prevents a stale success from clearing a concurrent refusal.
        // A configuration pause belongs to the original binding.
        let refusal = matches!(
            result,
            Err(LlmError::Configuration(_) | LlmError::Retryable { .. } | LlmError::Internal(_))
        );
        if matches!(self.value, ClientState::Paused(_))
            || (!refusal && generation != self.refusal_generation)
        {
            return;
        }
        let previous_wait = match self.value {
            ClientState::Waiting(wait) if generation != self.refusal_generation => {
                wait.remaining(now)
            }
            _ => Duration::ZERO,
        };
        self.value.settle(result, base, now);
        if refusal {
            self.refusal_generation = self.refusal_generation.wrapping_add(1);
            if let ClientState::Waiting(wait) = &mut self.value {
                wait.delay = wait.delay.max(previous_wait);
            }
        }
    }
}

#[derive(Debug)]
struct ClientControl {
    trace_id: u64,
    state: Mutex<SharedState>,
}

impl Default for ClientControl {
    fn default() -> Self {
        static NEXT_CLIENT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            trace_id: NEXT_CLIENT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            state: Mutex::default(),
        }
    }
}

impl ClientControl {
    async fn call<T>(
        &self,
        policy: EmbeddingRuntimePolicy,
        admission: Admission,
        call: impl std::future::Future<Output = Result<T, LlmError>>,
    ) -> Result<T, LlmError> {
        let generation = {
            let state = lock(&self.state);
            if let Some(error) = state.refusal(admission, Instant::now()) {
                return Err(error);
            }
            state.refusal_generation
        };
        let result = crate::stage_timing::timed(
            "embedding_provider",
            tokio::time::timeout(policy.request_timeout(), call),
        )
        .await
        .unwrap_or_else(|_| {
            Err(LlmError::retryable(format!(
                "request timed out after {} seconds",
                policy.request_timeout().as_secs()
            )))
        });
        lock(&self.state).settle(
            &result,
            admission,
            generation,
            policy.worker_interval(),
            Instant::now(),
        );
        result
    }
}

#[derive(Debug)]
struct ClientEntry {
    origin: Weak<dyn EmbeddingClient>,
    control: Arc<ClientControl>,
}

#[derive(Debug)]
struct Binding {
    space: EmbeddingSpace,
    control: Arc<ClientControl>,
}

#[derive(Debug, Default)]
struct Registry {
    clients: Vec<ClientEntry>,
    owners: HashMap<OwnerId, Vec<Binding>>,
    route_backoff: HashMap<OwnerId, Wait>,
    unrouted_backoff: HashMap<(OwnerId, EmbeddingSpace), Wait>,
    refresh_cursor: Option<OwnerId>,
    refreshing: std::collections::HashSet<OwnerId>,
}

/// The writes admitted and not yet settled, per Owner, with one sequence
/// across Owners. An Owner leaves the table when its last write settles, so
/// the table holds only writes in flight. The revision a write must queue
/// under is durable state (`Engine::write_route`), never this table.
#[derive(Debug, Default)]
struct InFlightWrites {
    owners: HashMap<OwnerId, Vec<u64>>,
    next_seq: u64,
}

/// Per-Owner write admission, so a model move can wait out the writes this
/// process admitted under an older route
/// (`Engine::fence_embedding_writes_at_revision`).
#[derive(Debug, Default)]
struct WriteAdmission {
    table: Mutex<InFlightWrites>,
    settled: tokio::sync::Notify,
}

/// A write admitted on one Owner's route. Hold it until the write commits
/// or is abandoned: a fence raised meanwhile waits for it to drop.
#[must_use = "a write route guard must live until its write commits"]
#[derive(Debug)]
pub(crate) struct WriteRouteGuard {
    admission: Arc<WriteAdmission>,
    owner: OwnerId,
    seq: u64,
}

impl Drop for WriteRouteGuard {
    fn drop(&mut self) {
        {
            let mut table = lock(&self.admission.table);
            if let Some(in_flight) = table.owners.get_mut(&self.owner) {
                in_flight.retain(|seq| *seq != self.seq);
                if in_flight.is_empty() {
                    table.owners.remove(&self.owner);
                }
            }
        }
        self.admission.settled.notify_waiters();
    }
}

/// Shared by manual drains, workers, queries, maintenance and health.
#[derive(Debug, Default)]
pub(crate) struct EmbeddingControl {
    registry: Mutex<Registry>,
    /// When a drain last took the stale-claim reclaim.
    last_reclaim: Mutex<Option<Instant>>,
    write_admission: Arc<WriteAdmission>,
    /// Where a drain's catch-up traversal continues.
    catch_up: Mutex<CatchUpPosition>,
}

/// A drain's catch-up cursor and how often it moved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::engine) struct CatchUpPosition {
    moves: u64,
    pub(in crate::engine) cursor: Option<crate::CatchUpCursor>,
}

impl EmbeddingControl {
    /// Where the next catch-up continues.
    pub(in crate::engine) fn catch_up(&self) -> CatchUpPosition {
        *lock(&self.catch_up)
    }

    /// Move the catch-up to `to`: after an Owner of the traversal, or, once
    /// a read reached its last Owner, `None` for the next traversal. Only
    /// while the position is still `from`, the one this drain read and last
    /// moved: every move counts, so a drain that overlapped another never
    /// moves a later position back, even to an equal cursor. Whether it
    /// moved; `from` then holds the new position.
    pub(in crate::engine) fn advance_catch_up(
        &self,
        from: &mut CatchUpPosition,
        to: Option<crate::CatchUpCursor>,
    ) -> bool {
        let mut position = lock(&self.catch_up);
        if *position != *from {
            return false;
        }
        position.moves = position.moves.wrapping_add(1);
        position.cursor = to;
        *from = *position;
        true
    }

    /// Admit one write on `owner` before its route is resolved, so a fence
    /// raised after this call either waits for the write or is seen by it.
    pub(in crate::engine) fn admit_write(&self, owner: OwnerId) -> WriteRouteGuard {
        let mut table = lock(&self.write_admission.table);
        let seq = table.next_seq;
        table.next_seq += 1;
        table.owners.entry(owner).or_default().push(seq);
        WriteRouteGuard {
            admission: Arc::clone(&self.write_admission),
            owner,
            seq,
        }
    }

    /// Wait until every write on `owner` admitted before this call has
    /// settled. A write admitted after it never holds it up.
    pub(super) async fn drain_admitted_writes(&self, owner: OwnerId) {
        let barrier = lock(&self.write_admission.table).next_seq;
        loop {
            let notified = self.write_admission.settled.notified();
            tokio::pin!(notified);
            // Registered before the check, so a guard dropping in between still wakes us.
            notified.as_mut().enable();
            let drained = lock(&self.write_admission.table)
                .owners
                .get(&owner)
                .is_none_or(|in_flight| in_flight.iter().all(|seq| *seq >= barrier));
            if drained {
                return;
            }
            notified.await;
        }
    }

    /// Whether this drain runs the stale-claim reclaim: the first drain, then
    /// one in every `every`, however many batches are claimed in between.
    pub(super) fn reclaim_due(&self, now: Instant, every: Duration) -> bool {
        let mut last = lock(&self.last_reclaim);
        if last.is_some_and(|at| now.saturating_duration_since(at) < every) {
            return false;
        }
        *last = Some(now);
        true
    }

    fn observe_locked(
        registry: &mut Registry,
        owner: OwnerId,
        route: EmbeddingRoute,
        policy: EmbeddingRuntimePolicy,
    ) -> EmbeddingRoute {
        registry
            .clients
            .retain(|entry| entry.origin.strong_count() > 0);
        registry.route_backoff.remove(&owner);
        let mut bindings = Vec::new();
        let route = route.wrap_clients(|bound, inner| {
            let origin = Arc::downgrade(bound.origin());
            let control = if let Some(entry) = registry
                .clients
                .iter()
                .find(|entry| entry.origin.ptr_eq(&origin))
            {
                Arc::clone(&entry.control)
            } else {
                let control = Arc::new(ClientControl::default());
                registry.clients.push(ClientEntry {
                    origin,
                    control: Arc::clone(&control),
                });
                control
            };
            let space = bound.space().clone();
            registry.unrouted_backoff.remove(&(owner, space.clone()));
            bindings.push(Binding {
                space: space.clone(),
                control: Arc::clone(&control),
            });
            Arc::new(ControlledClient {
                inner,
                space,
                control,
                policy,
            })
        });
        if bindings.is_empty() {
            registry.owners.remove(&owner);
        } else {
            registry.owners.insert(owner, bindings);
        }
        route
    }

    pub(super) fn observe(
        &self,
        owner: OwnerId,
        route: EmbeddingRoute,
        policy: EmbeddingRuntimePolicy,
    ) -> EmbeddingRoute {
        let mut registry = lock(&self.registry);
        Self::observe_locked(&mut registry, owner, route, policy)
    }

    /// Claim up to `limit` (minus any already in-flight background refreshes)
    /// blocked Owners whose route backoff has elapsed, chosen round-robin so a
    /// bounded refresh batch never starves later Owners, never duplicates an
    /// in-flight lookup, and bounds total concurrent background refreshes.
    pub(super) fn claim_owners_to_refresh(&self, now: Instant, limit: usize) -> Vec<OwnerId> {
        let mut registry = lock(&self.registry);
        let available = limit.saturating_sub(registry.refreshing.len());
        if available == 0 {
            return Vec::new();
        }
        let mut eligible: Vec<OwnerId> = registry
            .owners
            .iter()
            .filter_map(|(owner, bindings)| {
                if registry.refreshing.contains(owner) {
                    return None;
                }
                let in_route_backoff = registry
                    .route_backoff
                    .get(owner)
                    .is_some_and(|wait| !wait.remaining(now).is_zero());
                if in_route_backoff {
                    return None;
                }
                bindings
                    .iter()
                    .any(|binding| lock(&binding.control.state).blocked(now))
                    .then_some(*owner)
            })
            .collect();
        if eligible.is_empty() {
            registry.refresh_cursor = None;
            return Vec::new();
        }
        eligible.sort_unstable();
        let start = registry.refresh_cursor.map_or(0, |cursor| {
            eligible.partition_point(|owner| *owner <= cursor)
        });
        let mut selected = Vec::with_capacity(available.min(eligible.len()));
        for index in 0..eligible.len().min(available) {
            let owner = eligible[(start + index) % eligible.len()];
            registry.refreshing.insert(owner);
            selected.push(owner);
        }
        registry.refresh_cursor = selected.last().copied();
        selected
    }

    /// Apply a completed background route refresh for `owner` and return `true`
    /// only when the refresh unblocked or added a ready embedding space (so an
    /// unchanged paused route does not emit a write wake that keeps an idle
    /// worker polling PostgreSQL).
    pub(super) fn complete_refresh_ok(
        &self,
        owner: OwnerId,
        route: EmbeddingRoute,
        policy: EmbeddingRuntimePolicy,
        now: Instant,
    ) -> bool {
        let mut registry = lock(&self.registry);
        let mut prev_blocked = std::collections::HashSet::new();
        let mut prev_ready = std::collections::HashSet::new();
        if let Some(bindings) = registry.owners.get(&owner) {
            for binding in bindings {
                if lock(&binding.control.state).blocked(now) {
                    prev_blocked.insert(binding.space.clone());
                } else {
                    prev_ready.insert(binding.space.clone());
                }
            }
        }
        let _ = Self::observe_locked(&mut registry, owner, route, policy);
        registry.refreshing.remove(&owner);
        registry.owners.get(&owner).is_some_and(|bindings| {
            bindings.iter().any(|binding| {
                !lock(&binding.control.state).blocked(now)
                    && (prev_blocked.contains(&binding.space)
                        || !prev_ready.contains(&binding.space))
            })
        })
    }

    pub(super) fn complete_refresh_err(&self, owner: OwnerId, base: Duration, now: Instant) {
        let mut registry = lock(&self.registry);
        Self::route_failed_locked(&mut registry, owner, base, now);
        registry.refreshing.remove(&owner);
    }

    pub(super) fn cancel_refresh(&self, owner: OwnerId) {
        lock(&self.registry).refreshing.remove(&owner);
    }

    pub(super) fn blocked_pairs(&self, now: Instant) -> Vec<(OwnerId, EmbeddingSpace)> {
        let registry = lock(&self.registry);
        let mut pairs: Vec<(OwnerId, EmbeddingSpace)> = registry
            .owners
            .iter()
            .flat_map(|(owner, bindings)| {
                bindings
                    .iter()
                    .filter(|binding| lock(&binding.control.state).blocked(now))
                    .map(move |binding| (*owner, binding.space.clone()))
            })
            .collect();
        for ((owner, space), wait) in &registry.unrouted_backoff {
            if !wait.remaining(now).is_zero() {
                pairs.push((*owner, space.clone()));
            }
        }
        pairs
    }

    pub(super) fn space_unrouted(
        &self,
        owner: OwnerId,
        space: EmbeddingSpace,
        base: Duration,
        now: Instant,
    ) -> Duration {
        let mut registry = lock(&self.registry);
        let key = (owner, space);
        let previous = registry.unrouted_backoff.get(&key).copied();
        registry
            .unrouted_backoff
            .retain(|k, wait| k == &key || !wait.remaining(now).is_zero());
        if let Some(wait) = previous {
            let remaining = wait.remaining(now);
            if !remaining.is_zero() {
                return remaining;
            }
        }
        let backoff = next_backoff(previous.map(|wait| wait.backoff), base);
        registry.unrouted_backoff.insert(
            key,
            Wait {
                since: now,
                delay: backoff,
                backoff,
                status: None,
            },
        );
        backoff
    }

    pub(super) fn blocked_owners(&self, now: Instant) -> Vec<OwnerId> {
        lock(&self.registry)
            .route_backoff
            .iter()
            .filter_map(|(owner, wait)| (!wait.remaining(now).is_zero()).then_some(*owner))
            .collect()
    }

    fn route_failed_locked(
        registry: &mut Registry,
        owner: OwnerId,
        base: Duration,
        now: Instant,
    ) -> Duration {
        if let Some(wait) = registry.route_backoff.get(&owner) {
            let remaining = wait.remaining(now);
            if !remaining.is_zero() {
                return remaining;
            }
        }
        let backoff = next_backoff(
            registry.route_backoff.get(&owner).map(|wait| wait.backoff),
            base,
        );
        registry.route_backoff.insert(
            owner,
            Wait {
                since: now,
                delay: backoff,
                backoff,
                status: None,
            },
        );
        backoff
    }

    pub(super) fn route_failed(&self, owner: OwnerId, base: Duration, now: Instant) -> Duration {
        let mut registry = lock(&self.registry);
        Self::route_failed_locked(&mut registry, owner, base, now)
    }

    pub(super) fn configuration_faults(&self) -> Vec<EmbeddingConfigurationFault> {
        lock(&self.registry)
            .owners
            .values()
            .flatten()
            .filter_map(|binding| match lock(&binding.control.state).value {
                ClientState::Paused(fault) => Some(fault),
                ClientState::Ready | ClientState::Waiting(_) => None,
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

#[derive(Debug)]
struct ControlledClient {
    inner: Arc<dyn EmbeddingClient>,
    space: EmbeddingSpace,
    control: Arc<ClientControl>,
    policy: EmbeddingRuntimePolicy,
}

impl ControlledClient {
    // `Proxiima.Embeddings.validateVector`.
    fn validate(&self, vector: Vec<f32>) -> Result<Vec<f32>, LlmError> {
        if vector.len() != self.space.dim().width() {
            return Err(LlmError::Configuration(
                EmbeddingConfigurationFault::VectorWidth {
                    expected: self.space.dim().width(),
                    received: vector.len(),
                },
            ));
        }
        if vector.iter().any(|value| !value.is_finite()) {
            return Err(LlmError::retryable(
                "embedding contains a non-finite component",
            ));
        }
        Ok(vector)
    }

    async fn embed_one(
        &self,
        admission: Admission,
        text: &str,
        kind: &'static str,
    ) -> Result<Vec<f32>, LlmError> {
        use tracing::Instrument as _;
        self.control
            .call(self.policy, admission, async {
                let vector = match admission {
                    Admission::Background => self.inner.embed(text).await?,
                    Admission::Query => self.inner.embed_query(text).await?,
                };
                self.validate(vector)
            })
            .instrument(
                tracing::debug_span!(target: "proxiima::stage_timing", "embedding_call",
                call = %uuid::Uuid::now_v7(), client = self.control.trace_id, kind),
            )
            .await
    }
}

#[async_trait::async_trait]
impl EmbeddingClient for ControlledClient {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        self.embed_one(Admission::Background, text, "single").await
    }

    async fn embed_query(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        self.embed_one(Admission::Query, text, "query").await
    }

    async fn embed_many(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        use tracing::Instrument as _;
        self.control.call(self.policy, Admission::Background, async {
            let vectors = self.inner.embed_many(texts).await?;
            if vectors.len() != texts.len() {
                return Err(LlmError::retryable(format!("embedding batch cardinality mismatch: sent {} texts but received {} vectors", texts.len(), vectors.len())));
            }
            vectors.into_iter().map(|vector| self.validate(vector)).collect()
        }).instrument(tracing::debug_span!(target: "proxiima::stage_timing", "embedding_call",
            call = %uuid::Uuid::now_v7(), client = self.control.trace_id, kind = "batch")).await
    }

    fn batches_requests(&self) -> bool {
        self.inner.batches_requests()
    }

    fn model_id(&self) -> &str {
        self.space.model_id()
    }

    fn dim(&self) -> usize {
        self.space.dim().width()
    }
}

#[cfg(test)]
#[path = "control_tests.rs"]
mod tests;
