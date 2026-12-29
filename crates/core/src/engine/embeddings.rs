//! Owner routes, durable embedding work, and host maintenance.

use std::sync::Arc;

use tracing::Instrument as _;

use super::Engine;
use crate::authz::AuthzContext;
use crate::embedding::{
    BoundEmbeddingClient, EmbeddingConfigurationFault, EmbeddingInputRefusal, EmbeddingRoute,
    EmbeddingRouteError, EmbeddingRouter, EmbeddingSpace, LlmError,
};
use crate::error::ProtocolError;
use crate::storage::{EmbeddingJobClaim, StorageError};
use crate::storage_ports::{EmbeddingJobHandle, EmbeddingWrite};
use crate::{EmbeddableEntityRef, MemoryId, MemoryKind, OwnerId};

mod control;
#[cfg(test)]
#[path = "embeddings/tests.rs"]
mod tests;
pub(crate) use control::{EmbeddingControl, WriteRouteGuard};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmbeddingDrainOutcome {
    pub processed: usize,
    pub failed: usize,
    /// Active observed client faults, sorted and deduplicated for health.
    pub configuration_faults: Vec<EmbeddingConfigurationFault>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmbedStep {
    Embedded,
    NothingToEmbed,
}

enum DrainAction {
    Publish(Vec<Vec<f32>>),
    Isolate(EmbeddingInputRefusal),
    Stop(Stop),
}

// `Proxiima.Embeddings.drainAction`.
fn drain_action(result: Result<Vec<Vec<f32>>, LlmError>) -> DrainAction {
    match result {
        Ok(vectors) => DrainAction::Publish(vectors),
        Err(LlmError::InputRefused(refusal)) => DrainAction::Isolate(refusal),
        Err(err) => DrainAction::Stop(Stop::of(err)),
    }
}

/// How a provider failure leaves the claims its call was for. The claims
/// after them in the batch were not sent and keep their place.
enum Stop {
    /// The provider failed the call: its claims wait behind the queue.
    Defer(LlmError),
    /// Nothing reached the provider, or its configuration is at fault: the
    /// claims keep their place.
    Release(LlmError),
}

impl Stop {
    // `Proxiima.Embeddings.drainAction`, past publication and isolation, which
    // settles every input refusal as a terminal failure of its claim first, so
    // one that arrives here keeps its claims in place.
    fn of(error: LlmError) -> Self {
        match error {
            LlmError::Retryable { .. } | LlmError::Internal(_) => Self::Defer(error),
            LlmError::Configuration(_) | LlmError::BackedOff { .. } | LlmError::InputRefused(_) => {
                Self::Release(error)
            }
        }
    }
}

/// Where a provider failure stopped a batch.
struct Stopped {
    /// The claims the failed call was for.
    sent: Vec<EmbeddingJobClaim>,
    stop: Stop,
    /// The batch's claims after them, never sent.
    unsent: Vec<EmbeddingJobClaim>,
}

/// The route a drain batch or an inline embedding embeds under: every
/// provider call of the batch, isolation included, every
/// inline call, and every permanent failure a batch settles first reads
/// `owner`'s durable minimum revision and stops with
/// [`StorageError::RouteRevisionStale`] once that minimum passed
/// `route_revision`, so no further text reaches a model a move retired. A
/// permanent failure also hands `route_revision` to the store, which refuses
/// it the same way under the Owner's shared route revision lock.
#[derive(Debug, Clone, Copy)]
struct DrainFence {
    owner: OwnerId,
    route_revision: Option<u64>,
}

/// Why a fenced provider call of a drain did not answer.
enum DrainCallError {
    /// The provider failed the call, which had `texts` texts.
    Llm { error: LlmError, texts: usize },
    /// The call was not sent: the store refused it, or the Owner's minimum
    /// revision passed the batch's route ([`DrainFence`]).
    Store(StorageError),
}

/// A claim and the passages its text is embedded as.
struct ClaimedText {
    claim: EmbeddingJobClaim,
    passages: Vec<String>,
}

impl ClaimedText {
    fn of((claim, text): (EmbeddingJobClaim, String)) -> Self {
        let passages = passages_of(&text);
        Self { claim, passages }
    }
}

fn passages_of(text: &str) -> Vec<String> {
    let passages = crate::embedding::passages(text).into_iter();
    passages.map(|at| text[at].to_owned()).collect()
}

/// `run` in groups, each at most `most` passages or one claim that has more.
fn grouped(run: Vec<ClaimedText>, most: usize) -> Vec<Vec<ClaimedText>> {
    let mut groups: Vec<Vec<ClaimedText>> = Vec::new();
    let mut held = 0;
    for item in run {
        held += item.passages.len();
        match groups.last_mut() {
            Some(group) if held <= most => group.push(item),
            _ => {
                held = item.passages.len();
                groups.push(vec![item]);
            }
        }
    }
    groups
}

/// Claims in queue order as the drain sends them: consecutive fresh claims
/// in one call, a deferred claim alone, so a job the provider failed before
/// cannot fail other jobs' call again.
enum ClaimRun {
    Fresh(Vec<ClaimedText>),
    Deferred(ClaimedText),
}

impl ClaimRun {
    fn split(batch: Vec<(EmbeddingJobClaim, String)>) -> Vec<Self> {
        let mut runs: Vec<Self> = Vec::new();
        for item in batch.into_iter().map(ClaimedText::of) {
            if item.claim.deferred {
                runs.push(Self::Deferred(item));
            } else if let Some(Self::Fresh(fresh)) = runs.last_mut() {
                fresh.push(item);
            } else {
                runs.push(Self::Fresh(vec![item]));
            }
        }
        runs
    }

    fn into_claims(self) -> Vec<EmbeddingJobClaim> {
        match self {
            Self::Fresh(items) => items.into_iter().map(|item| item.claim).collect(),
            Self::Deferred(item) => vec![item.claim],
        }
    }
}

/// Why no route at or above an Owner's durable minimum revision was found
/// ([`Engine::embedding_route_at_floor`]).
#[derive(Debug)]
pub(crate) enum FloorRouteError {
    /// The router refused the Owner.
    Route(EmbeddingRouteError),
    /// The durable minimum could not be read.
    Floor(StorageError),
    /// Past the cache, the route still lags the durable minimum.
    Lags {
        required: u64,
        route: Box<EmbeddingRoute>,
    },
}

impl std::fmt::Display for FloorRouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Route(err) => write!(f, "embedding route: {err}"),
            Self::Floor(err) => write!(f, "embedding route minimum revision unreadable: {err}"),
            Self::Lags { required, route } => write!(
                f,
                "embedding route revision {:?} lags the owner's minimum revision {required}",
                route.revision()
            ),
        }
    }
}

impl From<FloorRouteError> for StorageError {
    fn from(err: FloorRouteError) -> Self {
        match err {
            FloorRouteError::Route(err) => err.into(),
            FloorRouteError::Floor(err) => err,
            lags @ FloorRouteError::Lags { .. } => Self::RouteRevisionStale(lags.to_string()),
        }
    }
}

struct EmbeddingClaimHeartbeat {
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for EmbeddingClaimHeartbeat {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn spawn_embedding_claim_heartbeat(
    jobs: EmbeddingJobHandle,
    claims: Vec<EmbeddingJobClaim>,
    interval: std::time::Duration,
) -> EmbeddingClaimHeartbeat {
    let handle = tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            if let Err(err) = jobs.renew_embedding_jobs(&claims).await {
                tracing::warn!(error = %err, "embedding claim heartbeat failed");
            }
        }
    });
    EmbeddingClaimHeartbeat { handle }
}

/// Group `items` by `key`, keeping first-seen order of keys and items.
fn group_claims<T, K: PartialEq>(items: Vec<T>, key: impl Fn(&T) -> K) -> Vec<(K, Vec<T>)> {
    let mut groups: Vec<(K, Vec<T>)> = Vec::new();
    for item in items {
        let item_key = key(&item);
        match groups.iter_mut().find(|(group, _)| *group == item_key) {
            Some((_, members)) => members.push(item),
            None => groups.push((item_key, vec![item])),
        }
    }
    groups
}

/// Page every Owner in stable order, resolve each Owner's route with bounded
/// concurrency, group Owners by write space and route revision, and
/// reconcile each group within `limit` (defaulting to
/// [`crate::EMBEDDING_RECONCILE_DEFAULT_LIMIT`]). `reconcile_space` receives
/// the space, the revision of the routes that named it, the Owners and the
/// remaining budget.
///
/// An Owner whose route fails is logged and skipped
/// (`Proxiima.Embeddings.routeFailure`). A group whose reconcile storage
/// refuses as [`StorageError::RouteRevisionStale`] is reconciled again Owner
/// by Owner, each routed anew, and an Owner refused again is skipped.
///
/// # Errors
///
/// Returns storage errors from owner paging or space reconciliation.
pub async fn reconcile_routed_owners<
    PageFn,
    PageFut,
    RouteFn,
    RouteFut,
    ReconcileFn,
    ReconcileFut,
>(
    limit: Option<i64>,
    owner_page: PageFn,
    route_owner: RouteFn,
    reconcile_space: ReconcileFn,
) -> Result<crate::EmbeddingReconcileOutcome, StorageError>
where
    PageFn: FnMut(Option<OwnerId>, i64) -> PageFut,
    PageFut: std::future::Future<Output = Result<Vec<OwnerId>, StorageError>>,
    RouteFn: Fn(OwnerId) -> RouteFut,
    RouteFut: std::future::Future<Output = Result<EmbeddingRoute, EmbeddingRouteError>>,
    ReconcileFn: FnMut(EmbeddingSpace, Option<u64>, Vec<OwnerId>, i64) -> ReconcileFut,
    ReconcileFut:
        std::future::Future<Output = Result<crate::EmbeddingReconcileOutcome, StorageError>>,
{
    let never = crate::storage_ports::ReconcileStop::never();
    let mut owner_page = owner_page;
    let mut reconcile_space = reconcile_space;
    match reconcile_routed_owners_until(
        limit,
        &never,
        |after, page_limit| {
            let fut = owner_page(after, page_limit);
            async move { fut.await.map(crate::OwnerPageUntilOutcome::Settled) }
        },
        route_owner,
        |space, revision, owners, budget| {
            let fut = reconcile_space(space, revision, owners, budget);
            async move { fut.await.map(crate::ReconcileUntilOutcome::Settled) }
        },
    )
    .await?
    {
        crate::ReconcileUntilOutcome::Settled(outcome)
        | crate::ReconcileUntilOutcome::Stopped(outcome) => Ok(outcome),
        crate::ReconcileUntilOutcome::Unsettled(_) => Err(StorageError::Unavailable(
            "reconcile transaction outcome remained unconfirmed".into(),
        )),
    }
}

/// A space and the route revision an Owner was routed to it under.
type RevisionedSpace = (EmbeddingSpace, Option<u64>);

fn group_routed_owners(
    batch: Vec<(OwnerId, Result<EmbeddingRoute, EmbeddingRouteError>)>,
) -> Vec<(RevisionedSpace, Vec<OwnerId>)> {
    let mut current_routed: Vec<(RevisionedSpace, OwnerId)> = Vec::new();
    let mut next_routed: Vec<(RevisionedSpace, OwnerId)> = Vec::new();
    // `Proxiima.Embeddings.writeSpaces`: group each ready batch by route
    // position (`current` before `next`) and space so crossed moves (`X -> Y`
    // and `Y -> X`) never spend a tight limit on an Owner's `next` space ahead
    // of `current` bindings.
    for (owner, route) in batch {
        match route {
            Ok(route) => {
                if let Some(client) = route.current_client() {
                    current_routed.push(((client.space().clone(), route.revision()), owner));
                }
                if let Some(client) = route.next_client() {
                    next_routed.push(((client.space().clone(), route.revision()), owner));
                }
            }
            Err(err) => tracing::warn!(
                owner = %owner.to_string(),
                error = %err,
                "embedding route refused; not reconciling this owner"
            ),
        }
    }
    group_claims(current_routed, |(key, _)| key.clone())
        .into_iter()
        .chain(group_claims(next_routed, |(key, _)| key.clone()))
        .map(|(key, owners)| (key, owners.into_iter().map(|(_, owner)| owner).collect()))
        .collect()
}

/// [`reconcile_routed_owners`] with cooperative early stop `stop` (for example
/// startup budget expiry, quiesce, or shutdown).
///
/// Completed route lookups are reconciled in bounded batches as they arrive so
/// one stalled route does not block healthy Owners on the same page. `stop`
/// interrupts pending route lookups immediately, and the caller passes the
/// same [`crate::storage_ports::ReconcileStop`] into both `owner_page` and
/// `reconcile_space` so every already-started database transaction finishes
/// bounded cleanup and reports whether PostgreSQL confirmed settlement (or
/// propagates [`crate::ReconcileUntilOutcome::Stopped`] when stopped cleanly on
/// deadline/stop or [`crate::ReconcileUntilOutcome::Unsettled`] when an
/// owner-page or write transaction ended without confirmed settlement).
///
/// # Errors
///
/// Returns storage errors from owner paging or space reconciliation.
pub async fn reconcile_routed_owners_until<
    PageFn,
    PageFut,
    RouteFn,
    RouteFut,
    ReconcileFn,
    ReconcileFut,
>(
    limit: Option<i64>,
    stop: &crate::storage_ports::ReconcileStop,
    mut owner_page: PageFn,
    route_owner: RouteFn,
    mut reconcile_space: ReconcileFn,
) -> Result<crate::ReconcileUntilOutcome, StorageError>
where
    PageFn: FnMut(Option<OwnerId>, i64) -> PageFut,
    PageFut: std::future::Future<Output = Result<crate::OwnerPageUntilOutcome, StorageError>>,
    RouteFn: Fn(OwnerId) -> RouteFut,
    RouteFut: std::future::Future<Output = Result<EmbeddingRoute, EmbeddingRouteError>>,
    ReconcileFn: FnMut(EmbeddingSpace, Option<u64>, Vec<OwnerId>, i64) -> ReconcileFut,
    ReconcileFut: std::future::Future<Output = Result<crate::ReconcileUntilOutcome, StorageError>>,
{
    use futures::FutureExt as _;
    use futures::stream::{FuturesUnordered, StreamExt as _};
    const OWNER_PAGE: i64 = crate::ledger!(Proxiima.Embeddings.reconcileOwnerPageSize);
    const ROUTE_LOOKUP_CONCURRENCY: usize = 16;

    let mut total = crate::EmbeddingReconcileOutcome::default();
    let mut budget = limit.unwrap_or(crate::EMBEDDING_RECONCILE_DEFAULT_LIMIT);
    let mut after: Option<OwnerId> = None;
    while budget > 0 {
        if stop.is_stopped() || stop.deadline_expired() {
            return Ok(crate::ReconcileUntilOutcome::Stopped(total));
        }
        // Let the stop-aware owner-page call finish its own bounded rollback or
        // discard instead of dropping the future mid-transaction.
        let page = match owner_page(after, OWNER_PAGE).await? {
            crate::OwnerPageUntilOutcome::Settled(page) => page,
            crate::OwnerPageUntilOutcome::Stopped => {
                return Ok(crate::ReconcileUntilOutcome::Stopped(total));
            }
            crate::OwnerPageUntilOutcome::Unsettled => {
                return Ok(crate::ReconcileUntilOutcome::Unsettled(total));
            }
        };
        let Some(last) = page.last().copied() else {
            if stop.is_stopped() || stop.deadline_expired() {
                return Ok(crate::ReconcileUntilOutcome::Stopped(total));
            }
            break;
        };
        let page_len = page.len();
        let start_route = |owner: OwnerId| {
            let fut = route_owner(owner);
            async move { (owner, fut.await) }
        };
        let mut pending_owners = page.into_iter();
        let mut in_flight = FuturesUnordered::new();
        // Lookups that finished while a group reconciled, in finishing order.
        let mut buffered = Vec::new();
        while budget > 0 {
            if stop.is_stopped() || stop.deadline_expired() {
                return Ok(crate::ReconcileUntilOutcome::Stopped(total));
            }
            let mut batch = Vec::with_capacity(ROUTE_LOOKUP_CONCURRENCY);
            if buffered.is_empty() {
                let refill = ROUTE_LOOKUP_CONCURRENCY.saturating_sub(in_flight.len());
                for owner in pending_owners.by_ref().take(refill) {
                    in_flight.push(start_route(owner));
                }
                if in_flight.is_empty() {
                    break;
                }
                let first = tokio::select! {
                    biased;
                    () = stop.wait() => return Ok(crate::ReconcileUntilOutcome::Stopped(total)),
                    next = in_flight.next() => next,
                };
                let Some(first) = first else {
                    break;
                };
                batch.push(first);
            } else {
                let take = buffered.len().min(ROUTE_LOOKUP_CONCURRENCY);
                batch.extend(buffered.drain(..take));
            }
            while batch.len() < ROUTE_LOOKUP_CONCURRENCY {
                let Some(ready) = in_flight.next().now_or_never().flatten() else {
                    break;
                };
                batch.push(ready);
            }
            for group in group_routed_owners(batch) {
                if budget <= 0 {
                    return Ok(crate::ReconcileUntilOutcome::Settled(total));
                }
                if stop.is_stopped() || stop.deadline_expired() {
                    return Ok(crate::ReconcileUntilOutcome::Stopped(total));
                }
                // Settle every started write transaction before observing `stop`.
                let end = drive_while_draining_routes(
                    reconcile_group(
                        group,
                        stop,
                        &route_owner,
                        &mut reconcile_space,
                        &mut total,
                        &mut budget,
                    ),
                    &mut in_flight,
                    &mut buffered,
                )
                .await?;
                if let Some(end) = end {
                    return Ok(end);
                }
            }
        }
        if i64::try_from(page_len).unwrap_or(i64::MAX) < OWNER_PAGE {
            break;
        }
        after = Some(last);
    }
    Ok(crate::ReconcileUntilOutcome::Settled(total))
}

/// Await `group` while polling `in_flight` on the same task, collecting the
/// lookups that finish into `buffered` without starting new ones.
///
/// A lookup holding a pooled connection that `group` also waits for releases
/// it only when polled, so leaving `in_flight` unpolled while `group` runs
/// deadlocks a pool smaller than the lookup concurrency until it times out.
/// `group` is never dropped early: a started write transaction settles
/// before the caller observes `stop`.
async fn drive_while_draining_routes<G, S>(
    group: G,
    in_flight: &mut S,
    buffered: &mut Vec<S::Item>,
) -> G::Output
where
    G: std::future::Future,
    S: futures::Stream + Unpin,
{
    use futures::StreamExt as _;
    let mut group = std::pin::pin!(group);
    std::future::poll_fn(|cx| {
        loop {
            if let std::task::Poll::Ready(output) = group.as_mut().poll(cx) {
                return std::task::Poll::Ready(output);
            }
            let mut released = false;
            while let std::task::Poll::Ready(Some(item)) = in_flight.poll_next_unpin(cx) {
                buffered.push(item);
                released = true;
            }
            // A lookup that finished may have released what `group` waits
            // for: poll `group` again before yielding.
            if !released {
                return std::task::Poll::Pending;
            }
        }
    })
    .await
}

/// Reconcile one group of Owners routed to one space at one revision, and
/// answer the outcome that ends the reconcile, if one does.
///
/// A group storage refuses as [`StorageError::RouteRevisionStale`], one whose
/// Owner's minimum route revision rose after routing, is reconciled again
/// Owner by Owner ([`reconcile_owners_alone`]), so one lagging Owner holds up
/// no other. Every other error, such as a lost lease or a store that is down,
/// ends the reconcile.
async fn reconcile_group<RouteFn, RouteFut, ReconcileFn, ReconcileFut>(
    ((space, revision), owners): (RevisionedSpace, Vec<OwnerId>),
    stop: &crate::storage_ports::ReconcileStop,
    route_owner: &RouteFn,
    reconcile_space: &mut ReconcileFn,
    total: &mut crate::EmbeddingReconcileOutcome,
    budget: &mut i64,
) -> Result<Option<crate::ReconcileUntilOutcome>, StorageError>
where
    RouteFn: Fn(OwnerId) -> RouteFut,
    RouteFut: std::future::Future<Output = Result<EmbeddingRoute, EmbeddingRouteError>>,
    ReconcileFn: FnMut(EmbeddingSpace, Option<u64>, Vec<OwnerId>, i64) -> ReconcileFut,
    ReconcileFut: std::future::Future<Output = Result<crate::ReconcileUntilOutcome, StorageError>>,
{
    match reconcile_space(space.clone(), revision, owners.clone(), *budget).await {
        Ok(pass) => Ok(count_pass(total, budget, &pass)),
        Err(StorageError::RouteRevisionStale(err)) => {
            tracing::warn!(
                %space,
                error = %err,
                "grouped embedding reconcile refused; reconciling its owners one by one"
            );
            reconcile_owners_alone(
                &space,
                owners,
                stop,
                route_owner,
                reconcile_space,
                total,
                budget,
            )
            .await
        }
        Err(err) => Err(err),
    }
}

/// Route each of `owners` again and reconcile it alone in `space`, skipping
/// an Owner whose route no longer names `space`, fails, or whose reconcile
/// storage refuses as [`StorageError::RouteRevisionStale`]; answers the
/// outcome that ends the reconcile, if one does.
async fn reconcile_owners_alone<RouteFn, RouteFut, ReconcileFn, ReconcileFut>(
    space: &EmbeddingSpace,
    owners: Vec<OwnerId>,
    stop: &crate::storage_ports::ReconcileStop,
    route_owner: &RouteFn,
    reconcile_space: &mut ReconcileFn,
    total: &mut crate::EmbeddingReconcileOutcome,
    budget: &mut i64,
) -> Result<Option<crate::ReconcileUntilOutcome>, StorageError>
where
    RouteFn: Fn(OwnerId) -> RouteFut,
    RouteFut: std::future::Future<Output = Result<EmbeddingRoute, EmbeddingRouteError>>,
    ReconcileFn: FnMut(EmbeddingSpace, Option<u64>, Vec<OwnerId>, i64) -> ReconcileFut,
    ReconcileFut: std::future::Future<Output = Result<crate::ReconcileUntilOutcome, StorageError>>,
{
    for owner in owners {
        if *budget <= 0 {
            return Ok(Some(crate::ReconcileUntilOutcome::Settled(*total)));
        }
        if stop.is_stopped() || stop.deadline_expired() {
            return Ok(Some(crate::ReconcileUntilOutcome::Stopped(*total)));
        }
        let route = tokio::select! {
            biased;
            () = stop.wait() => return Ok(Some(crate::ReconcileUntilOutcome::Stopped(*total))),
            route = route_owner(owner) => route,
        };
        let route = match route {
            Ok(route) if route.client_for(space).is_some() => route,
            Ok(_) => continue,
            Err(err) => {
                tracing::warn!(
                    owner = %owner,
                    error = %err,
                    "embedding route refused; not reconciling this owner"
                );
                continue;
            }
        };
        let pass =
            match reconcile_space(space.clone(), route.revision(), vec![owner], *budget).await {
                Ok(pass) => pass,
                Err(StorageError::RouteRevisionStale(err)) => {
                    tracing::warn!(
                        owner = %owner,
                        error = %err,
                        "embedding reconcile refused; not reconciling this owner"
                    );
                    continue;
                }
                Err(err) => return Err(err),
            };
        if let Some(end) = count_pass(total, budget, &pass) {
            return Ok(Some(end));
        }
    }
    Ok(None)
}

/// Count `pass` into `total` and `budget`, and answer the outcome that ends
/// the reconcile when `pass` stopped or did not settle.
fn count_pass(
    total: &mut crate::EmbeddingReconcileOutcome,
    budget: &mut i64,
    pass: &crate::ReconcileUntilOutcome,
) -> Option<crate::ReconcileUntilOutcome> {
    let outcome = pass.counts();
    *budget = budget.saturating_sub(i64::try_from(outcome.scanned).unwrap_or(i64::MAX));
    total.scanned += outcome.scanned;
    total.enqueued += outcome.enqueued;
    total.skipped += outcome.skipped;
    if pass.is_unsettled() {
        return Some(crate::ReconcileUntilOutcome::Unsettled(*total));
    }
    if pass.is_stopped() {
        return Some(crate::ReconcileUntilOutcome::Stopped(*total));
    }
    None
}

struct DrainStopState<'a, F> {
    fut: Option<std::pin::Pin<&'a mut F>>,
    parent_waker: Option<std::task::Waker>,
}

/// Cooperative stop latch shared across concurrent chunks inside one
/// [`Engine::drain_embedding_jobs_until`] call without requiring `F: Send` on
/// the public signature. The wrapped stop future is polled exclusively with the
/// parent task's waker — never with a `join_all` / `FuturesOrdered` sub-waker —
/// so completing sibling batches cannot drop or hijack the stop wakeup while
/// another batch is waiting on a route lookup.
struct DrainStop<'a, F> {
    state: std::sync::Mutex<DrainStopState<'a, F>>,
    tx: tokio::sync::watch::Sender<bool>,
    rx: tokio::sync::watch::Receiver<bool>,
}

impl<'a, F: std::future::Future<Output = ()>> DrainStop<'a, F> {
    fn new(fut: std::pin::Pin<&'a mut F>) -> Self {
        let (tx, rx) = tokio::sync::watch::channel(false);
        Self {
            state: std::sync::Mutex::new(DrainStopState {
                fut: Some(fut),
                parent_waker: None,
            }),
            tx,
            rx,
        }
    }

    fn poll_from_parent(&self, cx: &mut std::task::Context<'_>) -> bool {
        if *self.rx.borrow() {
            return true;
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.parent_waker.as_mut() {
            Some(waker) => waker.clone_from(cx.waker()),
            None => guard.parent_waker = Some(cx.waker().clone()),
        }
        if let Some(fut) = guard.fut.as_mut()
            && fut.as_mut().poll(cx).is_ready()
        {
            guard.fut = None;
            let _ = self.tx.send(true);
            return true;
        }
        false
    }

    fn is_stopped(&self) -> bool {
        if *self.rx.borrow() {
            return true;
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(waker) = guard.parent_waker.clone() else {
            return false;
        };
        let mut parent_cx = std::task::Context::from_waker(&waker);
        if let Some(fut) = guard.fut.as_mut()
            && fut.as_mut().poll(&mut parent_cx).is_ready()
        {
            guard.fut = None;
            let _ = self.tx.send(true);
            return true;
        }
        false
    }

    async fn wait(&self) {
        let mut rx = self.rx.clone();
        if self.is_stopped() {
            return;
        }
        let _ = rx.wait_for(|&stopped| stopped).await;
    }
}

impl Engine {
    /// The route for memories `owner` owns, every client behind the host's
    /// request deadline. No router means [`EmbeddingRoute::none`].
    ///
    /// `owner` is the Owner of the data being written or searched, never
    /// the caller: the engine embeds an Owner's texts and queries only
    /// through this route.
    ///
    /// # Errors
    ///
    /// The router's [`EmbeddingRouteError`]; callers fail closed on it.
    pub async fn embedding_route(
        &self,
        owner: &OwnerId,
    ) -> Result<EmbeddingRoute, EmbeddingRouteError> {
        let Some(router) = &self.embedding_router else {
            return Ok(EmbeddingRoute::none());
        };
        let route = router.route(owner).await?;
        Ok(self
            .embedding_control
            .observe(*owner, route, self.embedding_runtime_policy))
    }

    /// Authoritative route lookup bypassing positive caches, used before
    /// destructively retiring a claimed embedding job whose space is absent
    /// from a cached route, and before resuming a vector-search cursor.
    pub(crate) async fn embedding_route_fresh(
        &self,
        owner: &OwnerId,
    ) -> Result<EmbeddingRoute, EmbeddingRouteError> {
        let Some(router) = &self.embedding_router else {
            return Ok(EmbeddingRoute::none());
        };
        let route = router.route_fresh(owner).await?;
        Ok(self
            .embedding_control
            .observe(*owner, route, self.embedding_runtime_policy))
    }

    /// The durable minimum route revision of each of `owners` that has one
    /// (`Self::fence_embedding_writes_at_revision`). Without a router no
    /// route carries a revision, so no Owner has one.
    pub(crate) async fn embedding_route_min_revisions(
        &self,
        owners: &[OwnerId],
    ) -> Result<std::collections::HashMap<OwnerId, u64>, StorageError> {
        if self.embedding_router.is_none() || owners.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        self.storage
            .owner_inverse
            .embedding_maintenance
            .embedding_route_min_revisions(
                owners,
                crate::storage_ports::OperatorMaintenanceProof::new(),
            )
            .await
    }

    /// Raise `owner`'s durable minimum route revision to `revision`, routing
    /// `routed` again, or refuse with [`StorageError::RouteRevisionStale`]
    /// when it is higher.
    async fn advance_embedding_route_revision(
        &self,
        owner: &OwnerId,
        revision: u64,
        routed: &[EmbeddingSpace],
    ) -> Result<u64, StorageError> {
        self.storage
            .owner_inverse
            .embedding_maintenance
            .advance_embedding_route_revision(
                owner,
                revision,
                routed,
                crate::storage_ports::OperatorMaintenanceProof::new(),
            )
            .await
    }

    /// Configuration faults on currently observed bindings. This snapshot
    /// never calls a provider or waits for an in-flight embedding request.
    /// Route changes are observed by ordinary route lookup and the drain.
    #[must_use]
    pub fn embedding_configuration_faults(&self) -> Vec<EmbeddingConfigurationFault> {
        self.embedding_control.configuration_faults()
    }

    fn spawn_blocked_route_refresh(
        &self,
        router: &Arc<dyn EmbeddingRouter>,
        owner: OwnerId,
    ) -> tokio::sync::oneshot::Receiver<()> {
        struct RefreshGuard {
            owner: OwnerId,
            control: Arc<EmbeddingControl>,
            active: bool,
            done: Option<tokio::sync::oneshot::Sender<()>>,
        }

        impl Drop for RefreshGuard {
            fn drop(&mut self) {
                if self.active {
                    self.control.cancel_refresh(self.owner);
                }
                if let Some(done) = self.done.take() {
                    let _ = done.send(());
                }
            }
        }

        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let router = Arc::clone(router);
        let control = Arc::clone(&self.embedding_control);
        let policy = self.embedding_runtime_policy;
        let detached_timeout =
            policy
                .request_timeout()
                .max(std::time::Duration::from_secs(crate::ledger!(
                    Proxiima.Embeddings.blockedRouteRefreshSeconds
                )));
        let mut shutdown_rx = self.refresh_shutdown.subscribe();
        tokio::spawn(async move {
            let mut guard = RefreshGuard {
                owner,
                control: Arc::clone(&control),
                active: true,
                done: Some(done_tx),
            };
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {}
                () = tokio::time::sleep(detached_timeout) => {
                    guard.active = false;
                    control.complete_refresh_err(
                        owner,
                        policy.worker_interval(),
                        tokio::time::Instant::now(),
                    );
                    tracing::warn!(
                        %owner,
                        timeout_secs = detached_timeout.as_secs(),
                        "detached blocked embedding route refresh timed out; releasing slot"
                    );
                }
                res = router.route(&owner) => {
                    guard.active = false;
                    match res {
                        Ok(route) => {
                            let unblocked = control.complete_refresh_ok(
                                owner,
                                route,
                                policy,
                                tokio::time::Instant::now(),
                            );
                            // Drop `guard` before waking drains so any caller waiting
                            // on `done_rx` sees the updated control state immediately.
                            drop(guard);
                            if unblocked {
                                let _ = crate::write_wake::commit_and_wake(
                                    std::future::ready(Ok::<(), std::convert::Infallible>(())),
                                )
                                .await;
                            }
                        }
                        Err(err) => {
                            control.complete_refresh_err(
                                owner,
                                policy.worker_interval(),
                                tokio::time::Instant::now(),
                            );
                            tracing::warn!(
                                %owner,
                                error = %err,
                                "blocked embedding owner route could not be refreshed"
                            );
                        }
                    }
                }
            }
        });
        done_rx
    }

    /// Refresh up to `Proxiima.Embeddings.blockedRouteRefreshBatch` eligible
    /// blocked Owners concurrently, bounding how long this drain pass waits at
    /// `Proxiima.Embeddings.blockedRouteRefreshSeconds` while letting slow
    /// refreshes finish in the background and apply their result to
    /// `EmbeddingControl` (so a valid route arriving after the pass budget
    /// still unblocks the Owner instead of expiring unused). Yields
    /// immediately to `stop` (quiesce or shutdown) before any jobs are claimed.
    ///
    /// Returns `true` when `stop` fired and the drain should yield before
    /// claiming.
    async fn refresh_blocked_embedding_routes_until<F: std::future::Future<Output = ()>>(
        &self,
        stop: &DrainStop<'_, F>,
    ) -> bool {
        use futures::stream::{FuturesUnordered, StreamExt as _};

        const MAX_PER_PASS: usize = crate::ledger!(Proxiima.Embeddings.blockedRouteRefreshBatch);
        const REFRESH_BUDGET: std::time::Duration = std::time::Duration::from_secs(crate::ledger!(
            Proxiima.Embeddings.blockedRouteRefreshSeconds
        ));

        if stop.is_stopped() {
            return true;
        }
        let Some(router) = self.embedding_router.as_ref() else {
            return false;
        };
        let now = tokio::time::Instant::now();
        let owners = self
            .embedding_control
            .claim_owners_to_refresh(now, MAX_PER_PASS);
        if owners.is_empty() {
            return false;
        }
        let mut in_flight: FuturesUnordered<tokio::sync::oneshot::Receiver<()>> = owners
            .into_iter()
            .map(|owner| self.spawn_blocked_route_refresh(router, owner))
            .collect();
        let deadline = tokio::time::Instant::now() + REFRESH_BUDGET;
        let sleep = tokio::time::sleep_until(deadline);
        tokio::pin!(sleep);

        loop {
            if in_flight.is_empty() {
                return false;
            }
            tokio::select! {
                biased;
                () = stop.wait() => {
                    return true;
                }
                () = &mut sleep => {
                    tracing::warn!(
                        budget_secs = REFRESH_BUDGET.as_secs(),
                        "blocked embedding route refresh exceeded pass budget; continuing to drain while refresh finishes"
                    );
                    return false;
                }
                Some(_) = in_flight.next() => {}
            }
        }
    }

    /// The spaces `owner`'s route names for a write of `owner`, bound to it
    /// ([`EmbeddingRoute::write_spaces`]), and the guard that admits the
    /// write: hold it until the write commits. `owner` is the Owner the write
    /// lands on, the permit's resolved Owner, never an alias the caller
    /// named. A route the host refuses refuses the write. The host's message
    /// can name its own configuration, so it stays in the log.
    ///
    /// The route is [`Self::embedding_route_at_floor`]'s: one below `owner`'s
    /// durable minimum revision ([`Self::fence_embedding_writes_at_revision`])
    /// refuses the write, and so does a minimum that cannot be read. Storage
    /// checks the minimum once more under the Owner's route revision lock in
    /// the write's own transaction ([`crate::WriteSpaces`]).
    /// `Proxiima.Embeddings.routeFailure`.
    pub(in crate::engine) async fn write_route(
        &self,
        owner: &OwnerId,
    ) -> Result<(crate::WriteSpaces, WriteRouteGuard), ProtocolError> {
        let guard = self.embedding_control.admit_write(*owner);
        let route = refused_write(owner, self.embedding_route_at_floor(owner).await)?;
        Ok((self.routed(route.write_spaces(*owner)), guard))
    }

    /// [`Self::held_ingest_spaces`] for a write of `schema_id`: `None` too
    /// when the schema takes no vector.
    pub(in crate::engine) async fn held_write_spaces(
        &self,
        owner: &OwnerId,
        schema_id: &str,
    ) -> Result<Option<(crate::WriteSpaces, WriteRouteGuard)>, ProtocolError> {
        if !self.registry().schema_is_embeddable(schema_id) {
            return Ok(None);
        }
        self.held_ingest_spaces(owner).await
    }

    /// The spaces of the route this process holds for `owner`, whatever its
    /// durable minimum revision, and the guard that admits the write. `None`
    /// when [`Self::ingest_route_in`] has to decide, because the route names
    /// no space. A route the host refuses refuses the write, as there.
    async fn held_ingest_spaces(
        &self,
        owner: &OwnerId,
    ) -> Result<Option<(crate::WriteSpaces, WriteRouteGuard)>, ProtocolError> {
        let guard = self.embedding_control.admit_write(*owner);
        let route = self.held_route(owner).await?;
        if route.spaces().is_empty() {
            return Ok(None);
        }
        Ok(Some((self.routed(route.write_spaces(*owner)), guard)))
    }

    /// Run `write`, one storage transaction of new Goal versions of `owner`,
    /// with the spaces those versions are queued for: the spaces a new memory
    /// of an embeddable schema is queued for ([`Self::ingest_route_in`]).
    /// Every Goal schema is embeddable, so a transition or an achievement,
    /// which knows its Goal's schema only once it read the prior version,
    /// needs none here.
    pub(in crate::engine) async fn in_goal_write_spaces<T, F>(
        &self,
        owner: &OwnerId,
        write: impl Fn(crate::WriteSpaces) -> F,
    ) -> Result<Result<T, StorageError>, ProtocolError>
    where
        F: Future<Output = Result<T, StorageError>>,
    {
        routed_write(
            self.held_ingest_spaces(owner).await?,
            self.ingest_route_in(owner, None),
            write,
        )
        .await
    }

    /// Run `write`, one storage transaction that puts a stored memory under
    /// `owner`, with the spaces of `owner`'s route ([`Self::write_route`]).
    pub(in crate::engine) async fn in_write_route<T, F>(
        &self,
        owner: &OwnerId,
        write: impl Fn(crate::WriteSpaces) -> F,
    ) -> Result<Result<T, StorageError>, ProtocolError>
    where
        F: Future<Output = Result<T, StorageError>>,
    {
        let guard = self.embedding_control.admit_write(*owner);
        let spaces = self.held_route(owner).await?.write_spaces(*owner);
        routed_write(
            Some((self.routed(spaces), guard)),
            self.write_route(owner),
            write,
        )
        .await
    }

    /// The route this process holds for a write of `owner`, whatever its
    /// durable minimum revision.
    async fn held_route(&self, owner: &OwnerId) -> Result<EmbeddingRoute, ProtocolError> {
        let route = self.embedding_route(owner).await;
        refused_write(owner, route.map_err(FloorRouteError::Route))
    }

    /// `spaces` as this engine routes them: without a router, a write owes
    /// no catch-up, since no drain runs to settle it.
    fn routed(&self, spaces: crate::WriteSpaces) -> crate::WriteSpaces {
        if self.embedding_router.is_some() {
            spaces
        } else {
            spaces.without_router()
        }
    }

    /// [`Self::write_route`] for a memory a write ingests, reading the
    /// minimum in `session` when a unit of work holds one open: its
    /// connection may be the pool's last. Through a route that
    /// [names nothing](EmbeddingRoute::names_nothing), at or below `owner`'s
    /// durable minimum, the write is unrouted instead of being refused: the
    /// memory is stored, searchable by words, and
    /// [`Self::reconcile_embeddings`] queues it once a route names a space.
    /// Every other route admits the write as [`Self::write_route`] does.
    /// `Proxiima.Embeddings.storedWithoutRoute`.
    pub(in crate::engine) async fn ingest_route_in(
        &self,
        owner: &OwnerId,
        session: Option<&mut dyn crate::storage_ports::WriteSession>,
    ) -> Result<(crate::WriteSpaces, WriteRouteGuard), ProtocolError> {
        let guard = self.embedding_control.admit_write(*owner);
        let route = match session {
            None => self.embedding_route_at_floor(owner).await,
            // Only a unit passes its session: a conflict the floor read meets
            // there is the unit's to run again, as on every step of it.
            Some(session) => match self.embedding_route_at_session_floor(owner, session).await {
                Err(FloorRouteError::Floor(err)) => {
                    return Err(super::unit_of_work::unit_storage_error(|err| {
                        route_refusal(owner, &FloorRouteError::Floor(err))
                    })(err));
                }
                route => route,
            },
        };
        // Whatever minimum was read before the write's transaction: a fence
        // that commits in between raises it, and storage would then refuse a
        // routed write that names nothing.
        let spaces = match route {
            Ok(route) if route.names_nothing() => crate::WriteSpaces::unrouted(*owner),
            Err(FloorRouteError::Lags { route, .. }) if route.names_nothing() => {
                crate::WriteSpaces::unrouted(*owner)
            }
            route => refused_write(owner, route)?.write_spaces(*owner),
        };
        Ok((self.routed(spaces), guard))
    }

    /// `owner`'s route at or above its durable minimum revision
    /// ([`Self::fence_embedding_writes_at_revision`]): a cached route below
    /// it is looked up once more past the cache.
    ///
    /// # Errors
    ///
    /// [`FloorRouteError`]: the router refused `owner`, the minimum could
    /// not be read, or the authoritative route still lags it.
    pub(crate) async fn embedding_route_at_floor(
        &self,
        owner: &OwnerId,
    ) -> Result<EmbeddingRoute, FloorRouteError> {
        let route = self
            .embedding_route(owner)
            .await
            .map_err(FloorRouteError::Route)?;
        let floor = self
            .embedding_route_min_revisions(std::slice::from_ref(owner))
            .await
            .map_err(FloorRouteError::Floor)?
            .get(owner)
            .copied();
        self.embedding_route_meeting(owner, route, floor).await
    }

    /// [`Self::embedding_route_at_floor`] with the minimum read in `session`.
    async fn embedding_route_at_session_floor(
        &self,
        owner: &OwnerId,
        session: &mut dyn crate::storage_ports::WriteSession,
    ) -> Result<EmbeddingRoute, FloorRouteError> {
        let route = self
            .embedding_route(owner)
            .await
            .map_err(FloorRouteError::Route)?;
        let floor = session
            .embedding_route_min_revision(owner)
            .await
            .map_err(FloorRouteError::Floor)?;
        self.embedding_route_meeting(owner, route, floor).await
    }

    /// `route` if it meets `floor`, otherwise `owner`'s authoritative route
    /// if that does ([`Self::embedding_route_at_floor`], for a caller that
    /// read the floor already).
    pub(crate) async fn embedding_route_meeting(
        &self,
        owner: &OwnerId,
        route: EmbeddingRoute,
        floor: Option<u64>,
    ) -> Result<EmbeddingRoute, FloorRouteError> {
        if crate::revision_meets_floor(route.revision(), floor) {
            return Ok(route);
        }
        let route = self
            .embedding_route_fresh(owner)
            .await
            .map_err(FloorRouteError::Route)?;
        match floor {
            Some(required) if !crate::revision_meets_floor(route.revision(), floor) => {
                Err(FloorRouteError::Lags {
                    required,
                    route: Box::new(route),
                })
            }
            _ => Ok(route),
        }
    }

    /// Host-invoked during a model move: record `revision` as `owner`'s
    /// minimum route revision durably, and wait until every write this
    /// process admitted before the call has committed or failed. It acts at
    /// exactly `revision` (`Proxiima.Embeddings.exactRevision`), so it never
    /// records a minimum above the revision it was asked for.
    ///
    /// The minimum lives in the store and only rises, so after this returns
    /// every write on `owner`, on any replica and after any restart, queues
    /// for the spaces of revision `revision` or later. Raising it takes
    /// `owner`'s route revision lock exclusively in `PostgreSQL`, which every
    /// write transaction that queues embedding work holds shared, so it also
    /// waits for each such transaction already in `PostgreSQL`, on any
    /// replica and whatever became of the future that opened it. Writes
    /// another replica admitted that have not reached `PostgreSQL` are
    /// drained only by calling this on that replica too, so a final
    /// [`Self::reconcile_embeddings_for_owner_at_revision`] sees every row a
    /// lagging route wrote. The procedure is in `docs/host-integration.md`.
    ///
    /// Answers the route it fenced, or [`crate::AtRevision::RouteMoved`],
    /// recording nothing, when the authoritative route (`route_fresh`) is
    /// past `revision` or the stored minimum, read under the exclusive lock,
    /// already is.
    ///
    /// # Errors
    ///
    /// [`StorageError::Unavailable`] when no embedding router is installed,
    /// or when the lookup fails or omits a revision;
    /// [`StorageError::RouteRevisionStale`] when the route lags `revision`,
    /// or when the router refuses the answer as older than one it saw
    /// ([`EmbeddingRouteError::stale`]). The minimum is then not raised. A
    /// storage error from recording the minimum.
    pub async fn fence_embedding_writes_at_revision(
        &self,
        owner: &OwnerId,
        revision: u64,
    ) -> Result<crate::AtRevision<EmbeddingRoute>, StorageError> {
        let route = match self.route_at(owner, revision, "fence writes").await {
            Ok(Some(route)) => route,
            Ok(None) => return Ok(crate::AtRevision::RouteMoved),
            Err(err @ (StorageError::RouteRevisionStale(_) | StorageError::Unavailable(_))) => {
                return Err(err);
            }
            Err(err) => {
                return Err(StorageError::Unavailable(format!(
                    "embedding route lookup: {err}"
                )));
            }
        };
        let raised = self
            .advance_embedding_route_revision(owner, revision, &route.spaces())
            .await;
        if let crate::AtRevision::RouteMoved = moved_past(raised)? {
            return Ok(crate::AtRevision::RouteMoved);
        }
        self.embedding_control.drain_admitted_writes(*owner).await;
        Ok(crate::AtRevision::Done(route))
    }

    /// `owner`'s route for a search: a route the host refuses reads as
    /// [`EmbeddingRoute::none`], so the search runs without a semantic arm
    /// instead of failing.
    /// `Proxiima.Embeddings.routeFailure`.
    pub async fn search_route(&self, owner: &OwnerId) -> EmbeddingRoute {
        self.embedding_route(owner).await.unwrap_or_else(|err| {
            tracing::warn!(
                owner = %owner.to_string(),
                error = %err,
                "embedding route refused; searching without a semantic arm"
            );
            EmbeddingRoute::none()
        })
    }

    /// Best-effort Fact embedding. Missing text or missing embedding
    /// client is a no-op; storage/LLM failures are returned to callers
    /// that explicitly requested embedding/backfill.
    ///
    /// # Errors
    ///
    /// Returns storage errors from text load/upsert and `Internal` for
    /// client failures, including the managed width fault in
    /// `Proxiima.Embeddings.validateVector`;
    /// [`StorageError::RouteRevisionStale`], with no provider call, when the
    /// Owner's minimum route revision passed the route's while the text
    /// loaded.
    /// A Fact whose schema resolves to no embed unit is left alone:
    /// this is a no-op for it, not a forced vector.
    pub async fn ensure_fact_embedding(
        &self,
        owner: &OwnerId,
        memory_id: MemoryId,
    ) -> Result<(), StorageError> {
        let entity = EmbeddableEntityRef::Memory {
            kind: MemoryKind::Fact,
            memory_id,
        };
        self.ensure_embedding(owner, entity).await?;
        Ok(())
    }

    async fn ensure_embedding(
        &self,
        owner: &OwnerId,
        entity: EmbeddableEntityRef,
    ) -> Result<bool, StorageError> {
        let route = self.embedding_route_at_floor(owner).await?;
        let Some(client) = route.current_client() else {
            return Ok(false);
        };
        let step = self
            .embed_entity(client, route.revision(), owner, entity)
            .await?;
        Ok(matches!(step, EmbedStep::Embedded))
    }

    async fn embed_entity(
        &self,
        client: &BoundEmbeddingClient,
        route_revision: Option<u64>,
        owner: &OwnerId,
        entity: EmbeddableEntityRef,
    ) -> Result<EmbedStep, StorageError> {
        // This path holds an id and never passes through the job
        // queue, so the enqueue-side exclusions do not apply to it. The
        // schema's declaration is enforced here instead.
        let Some(text) = self
            .storage
            .ingest
            .embedding_text
            .load_embedding_texts_for_host(
                &[(*owner, entity)],
                self.registry().non_embeddable_schema_ids(),
                crate::storage_ports::OperatorMaintenanceProof::new(),
            )
            .await?
            .into_iter()
            .next()
            .flatten()
        else {
            return Ok(EmbedStep::NothingToEmbed);
        };
        // The route was read before the text: a move may have raised the
        // Owner's minimum while the text loaded. It is read again right before
        // a text leaves, so none reaches a model the move retired.
        let fence = DrainFence {
            owner: *owner,
            route_revision,
        };
        let most = self.texts_of_a_request(client);
        let vectors = self
            .fenced_embed(client, fence, &passages_of(&text), most)
            .instrument(
                tracing::debug_span!(target: "proxiima::stage_timing", "embedding_index",
                work = "index"),
            )
            .await
            .map_err(|failure| match failure {
                DrainCallError::Llm { error, .. } => {
                    StorageError::Internal(format!("embed text: {error}"))
                }
                DrainCallError::Store(err) => err,
            })?;
        self.storage
            .ingest
            .embedding_write
            .insert_embedding(
                owner,
                entity,
                &super::memory_authoring::space_vectors(client, vectors)?,
                route_revision,
                crate::storage_ports::EmbeddingWriteProof::new(),
            )
            .await?;
        Ok(EmbedStep::Embedded)
    }

    /// Owner-scoped, idempotent backfill enqueue for memories and current
    /// Goal versions missing an embedding in a space `owner`'s route names.
    ///
    /// Covers Facts *and* derived memories. Derived rows matter because a
    /// spiice can materialize Abstractions through its own sidecar path with
    /// no embedding client in scope (bulk ingest can), leaving them
    /// semantically invisible until someone ran a global reconcile. Only
    /// the kinds up to the caller's write limit are queued, and Goals where
    /// the caller works them.
    ///
    /// # Errors
    ///
    /// Returns authorization failures with their protocol category
    /// (e.g. `Forbidden`) rather than an internal-error string, and
    /// storage errors from enqueueing missing jobs as `Internal`.
    pub async fn backfill_missing_embeddings(
        &self,
        authz: &AuthzContext,
        owner: &OwnerId,
        limit: usize,
    ) -> Result<usize, ProtocolError> {
        self.operation_authority(authz)?;
        let limit = i64::try_from(limit)
            .map_err(|_| ProtocolError::invalid_argument("limit", "too large"))?;
        let permit = self.authorize_write_limit(authz, owner).await?;
        // Route the Owner the permit resolved `owner` to: the jobs land there.
        let permit = permit.owner_write_permit();
        let (spaces, _guard) = self.write_route(permit.owner()).await?;
        let enqueued = self
            .storage
            .ingest
            .embedding_job
            .enqueue_missing_embedding_jobs(
                permit,
                &spaces,
                limit,
                self.registry().non_embeddable_schema_ids(),
            )
            .await
            .map_err(|err| ProtocolError::internal(err.to_string()))?;
        usize::try_from(enqueued)
            .map_err(|_| ProtocolError::internal("enqueued count does not fit usize"))
    }

    /// Drain at most `limit` claimed jobs through each Owner's configured
    /// current and next clients. Stale spaces and missing text complete as
    /// no-ops. A heartbeat protects live claims; stale claims are reclaimed.
    /// Up to the policy's `drain_concurrency` batches are in flight at once.
    ///
    /// Blocked clients release unsettled work and do not block other spaces.
    /// Only typed input refusals enter isolation, where a text with a refused
    /// passage goes terminal. A retryable failure defers the jobs its call was
    /// for behind the queue; a configuration fault releases them in place. Both
    /// keep pending work.
    ///
    /// # Errors
    ///
    /// Returns storage errors from claiming or final job-state writes. A
    /// storage error after a batch is claimed triggers best-effort release
    /// of its outstanding claims. A failed release leaves them for lease expiry.
    /// See `Proxiima.Embeddings.claimRecovery`.
    /// Completed jobs and terminal input refusals count as processed;
    /// released and deferred jobs do not. Active observed configuration faults are
    /// returned even when no job completed.
    pub async fn drain_embedding_jobs(
        &self,
        limit: usize,
    ) -> Result<EmbeddingDrainOutcome, StorageError> {
        self.drain_embedding_jobs_until(limit, std::future::pending())
            .await
    }

    /// [`Self::drain_embedding_jobs`], yielding to `stop` during pre-claim
    /// blocked-owner route refreshes, before claiming new batches, and during
    /// each Owner's route lookup or before its next space inside a claimed
    /// batch (releasing unstarted claims through the fenced release path) so a
    /// stalled route gateway cannot delay quiesce or shutdown.
    ///
    /// # Errors
    ///
    /// Same storage error semantics as [`Self::drain_embedding_jobs`].
    pub async fn drain_embedding_jobs_until<F>(
        &self,
        limit: usize,
        stop: F,
    ) -> Result<EmbeddingDrainOutcome, StorageError>
    where
        F: std::future::Future<Output = ()>,
    {
        let stop_fut = std::pin::pin!(stop);
        let drain_stop = DrainStop::new(stop_fut);
        let mut work = std::pin::pin!(self.drain_embedding_jobs_inner(limit, &drain_stop));
        std::future::poll_fn(|cx| {
            let _ = drain_stop.poll_from_parent(cx);
            work.as_mut().poll(cx)
        })
        .await
    }

    async fn drain_embedding_jobs_inner<F: std::future::Future<Output = ()>>(
        &self,
        limit: usize,
        stop: &DrainStop<'_, F>,
    ) -> Result<EmbeddingDrainOutcome, StorageError> {
        if stop.is_stopped() {
            return Ok(EmbeddingDrainOutcome {
                configuration_faults: self.embedding_configuration_faults(),
                ..EmbeddingDrainOutcome::default()
            });
        }
        // Each pass pays the index debt head changes left since the last. A
        // host index that refuses or is down keeps its debt for the next
        // pass and holds no job back.
        let debt = i64::try_from(limit)
            .map_err(|_| StorageError::ConstraintViolation("limit too large".into()))?;
        if let Err(error) = self
            .storage
            .ingest
            .embedding_job
            .drain_vector_index_debt(debt)
            .await
        {
            tracing::warn!(error = %error, "vector index debt not paid this pass");
        }
        if self.embedding_router.is_none() {
            return Ok(EmbeddingDrainOutcome::default());
        }
        let policy = self.embedding_runtime_policy();
        self.reclaim_stale_embedding_claims(policy).await?;
        if self.refresh_blocked_embedding_routes_until(stop).await {
            return Ok(EmbeddingDrainOutcome {
                configuration_faults: self.embedding_configuration_faults(),
                ..EmbeddingDrainOutcome::default()
            });
        }
        // A catch-up that cannot run keeps every Owner it did not clear owed
        // for the next pass, and holds no job back.
        if let Err(error) = self.catch_up_owed_owners(stop).await {
            tracing::warn!(error = %error, "embedding catch-up not run this pass");
        }
        let mut outcome = EmbeddingDrainOutcome::default();
        let mut remaining = limit;
        while remaining > 0 {
            if stop.is_stopped() {
                break;
            }
            let take = i64::try_from(remaining.min(policy.drain_pass_size()))
                .map_err(|_| StorageError::ConstraintViolation("limit too large".into()))?;
            let now = tokio::time::Instant::now();
            let skip_owners = self.embedding_control.blocked_owners(now);
            let skip_owner_spaces = self.embedding_control.blocked_pairs(now);
            let claims = self
                .storage
                .ingest
                .embedding_job
                .claim_pending_embedding_jobs(take, &skip_owners, &skip_owner_spaces)
                .await?;
            if claims.is_empty() {
                break;
            }
            remaining = remaining.saturating_sub(claims.len());
            let _heartbeat = spawn_embedding_claim_heartbeat(
                self.storage.ingest.embedding_job.clone(),
                claims.clone(),
                policy.claim_heartbeat_interval(),
            );
            let batches = claims.chunks(policy.batch_size()).map(|batch| async move {
                let mut settled = EmbeddingDrainOutcome::default();
                let result = self
                    .drain_claimed(batch.to_vec(), policy, stop, &mut settled)
                    .await;
                (batch, settled, result)
            });
            let mut failure = None;
            for (batch, settled, result) in futures::future::join_all(batches).await {
                outcome.processed += settled.processed;
                outcome.failed += settled.failed;
                if let Err(err) = result {
                    self.release_unsettled(batch, &err).await;
                    failure.get_or_insert(err);
                }
            }
            if let Some(err) = failure {
                return Err(err);
            }
        }
        outcome.configuration_faults = self.embedding_configuration_faults();
        Ok(outcome)
    }

    /// Queue the memories and Goals of the Owners that writes through a route
    /// naming no space left owing a catch-up, before the drain claims
    /// (`Proxiima.Embeddings.catchUpOwed`). Each such write recorded its
    /// catch-up in its own transaction, so a memory or Goal that commits after
    /// a host's catch-up sweep finished is still found here. The catch-ups an
    /// Owner's read named are cleared once its route names no space, whose
    /// catch-up the host runs when a route names one again, or once its
    /// reconcile queued every memory and Goal its route's spaces lack; a write
    /// recorded since stays owed. An Owner whose route fails, lags its durable
    /// minimum, moves under the reconcile or has more left stays owed. Each
    /// pass reads one page of a traversal bounded by the newest catch-up stored
    /// when it began, and the next pass continues after the last Owner this one
    /// reached; a short page ends the traversal and the next pass begins
    /// another. So no Owner holds the others back, and one still owed is
    /// reached again within the next traversal however many catch-ups are
    /// recorded meanwhile. A stop ends the pass before the next Owner, and
    /// drops one in flight, which then clears nothing.
    async fn catch_up_owed_owners<F: std::future::Future<Output = ()>>(
        &self,
        stop: &DrainStop<'_, F>,
    ) -> Result<(), StorageError> {
        const WRITES: i64 = 256;
        let maintenance = &self.storage.owner_inverse.embedding_maintenance;
        let proof = crate::storage_ports::OperatorMaintenanceProof::new;
        let mut position = self.embedding_control.catch_up();
        let page = maintenance
            .embedding_catch_ups(position.cursor, WRITES, proof())
            .await?;
        let read: usize = page.owed.iter().map(|catch_up| catch_up.writes.len()).sum();
        let full = i64::try_from(read).unwrap_or(i64::MAX) >= WRITES;
        let Some(until) = page.until else {
            self.embedding_control.advance_catch_up(&mut position, None);
            return Ok(());
        };
        for catch_up in page.owed {
            let caught_up = tokio::select! {
                biased;
                () = stop.wait() => return Ok(()),
                caught_up = self.catch_up_owner(&catch_up.owner) => caught_up,
            };
            self.embedding_control.advance_catch_up(
                &mut position,
                Some(crate::CatchUpCursor {
                    after: catch_up.owner,
                    until,
                }),
            );
            match caught_up {
                Ok(true) => {
                    if let Err(error) = maintenance
                        .settle_embedding_catch_up(&catch_up, proof())
                        .await
                    {
                        tracing::warn!(owner = %catch_up.owner, error = %error, "embedding catch-up not cleared");
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(owner = %catch_up.owner, error = %error, "embedding catch-up stays owed");
                }
            }
        }
        if !full {
            self.embedding_control.advance_catch_up(&mut position, None);
        }
        Ok(())
    }

    /// Reconcile `owner` in every space its authoritative route names:
    /// whether nothing is left to queue (`Proxiima.Embeddings.catchUpOwed`).
    /// A route that names no space leaves nothing to queue only at or above
    /// the durable minimum: one below it is a lagging answer, and the
    /// revision published above it may name a space.
    async fn catch_up_owner(&self, owner: &OwnerId) -> Result<bool, StorageError> {
        let route = self.embedding_route_fresh(owner).await?;
        if route.spaces().is_empty() {
            let floor = self
                .embedding_route_min_revisions(std::slice::from_ref(owner))
                .await?
                .get(owner)
                .copied();
            return Ok(crate::embedding::revision_meets_floor(
                route.revision(),
                floor,
            ));
        }
        let limit = crate::EMBEDDING_RECONCILE_DEFAULT_LIMIT;
        match self
            .reconcile_owner_route(
                owner,
                &route,
                crate::EmbeddingReconcileScope::MissingOnly,
                Some(limit),
                crate::OpenWrites::Skip,
            )
            .await
        {
            Ok(outcome) => Ok(outcome.scanned < limit.unsigned_abs()),
            Err(StorageError::RouteRevisionStale(_) | StorageError::Retryable(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Settle one claimed batch: pair it with its texts, then embed its Owners
    /// side by side. Claims come in queue order, so a batch from interleaved
    /// Owners holds one small group per Owner; embedding the groups one after
    /// another would make each a provider call awaited after the last. A batch
    /// holds at most `batch_size` groups, so a drain pass has at most
    /// `drain_pass_size` calls in flight. Every group runs to its end, then the
    /// first error returns. Once `stop` fires, a group not yet started releases its
    /// claims through the fenced release path. The one place a storage
    /// error leaves claims behind; the caller releases whatever this left
    /// `processing`.
    async fn drain_claimed<F: std::future::Future<Output = ()>>(
        &self,
        claims: Vec<EmbeddingJobClaim>,
        policy: crate::EmbeddingRuntimePolicy,
        stop: &DrainStop<'_, F>,
        outcome: &mut EmbeddingDrainOutcome,
    ) -> Result<(), StorageError> {
        if stop.is_stopped() {
            self.release_claims_fenced(&claims, "embedding drain stopped")
                .await;
            return Ok(());
        }
        let batch = self.texted_claims(claims, outcome).await?;
        let groups = group_claims(batch, |(claim, _)| claim.owner)
            .into_iter()
            .map(|(owner, owner_batch)| async move {
                let mut settled = EmbeddingDrainOutcome::default();
                if stop.is_stopped() {
                    let unstarted: Vec<EmbeddingJobClaim> =
                        owner_batch.into_iter().map(|(claim, _)| claim).collect();
                    self.release_claims_fenced(&unstarted, "embedding drain stopped")
                        .await;
                    return (settled, Ok(()));
                }
                let result = self
                    .drain_owner_batch(owner, owner_batch, policy, stop, &mut settled)
                    .await;
                (settled, result)
            });
        let mut failure = None;
        for (settled, result) in futures::future::join_all(groups).await {
            outcome.processed += settled.processed;
            outcome.failed += settled.failed;
            if let Err(err) = result {
                failure.get_or_insert(err);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    /// `Proxiima.Embeddings.claimRecovery`.
    ///
    /// One fenced release per claim: a claim this batch already completed or
    /// failed answers `Conflict` and stays as it is. A release that fails for
    /// any other reason is logged and ends the sweep; `cause` is still what
    /// the caller returns, and the stale-claim timeout reclaims the rest.
    async fn release_unsettled(&self, claims: &[EmbeddingJobClaim], cause: &StorageError) {
        let reason = format!("embedding drain aborted: {cause}");
        self.release_claims_fenced(claims, &reason).await;
    }

    /// `Proxiima.Embeddings.claimRecovery`: one fenced release per claim,
    /// ignoring `Conflict` for claims already settled and logging any other
    /// storage failure for stale-claim lease expiry.
    async fn release_claims_fenced(&self, claims: &[EmbeddingJobClaim], reason: &str) {
        for claim in claims {
            match self
                .storage
                .ingest
                .embedding_job
                .release_embedding_jobs(std::slice::from_ref(claim), reason)
                .await
            {
                Ok(()) | Err(StorageError::Conflict(_)) => {}
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        reason,
                        "could not release unsettled embedding claims; \
                         the stale-claim timeout reclaims them"
                    );
                    return;
                }
            }
        }
    }

    /// Pair each claim with the embeddable text of its memory or Goal
    /// version, completing the claims that no longer yield any.
    ///
    /// Also excluded here, not just at enqueue: a job queued before its
    /// schema stopped resolving an embed unit completes as a no-op instead
    /// of embedding what now declines a vector.
    async fn texted_claims(
        &self,
        claims: Vec<EmbeddingJobClaim>,
        outcome: &mut EmbeddingDrainOutcome,
    ) -> Result<Vec<(EmbeddingJobClaim, String)>, StorageError> {
        let items: Vec<(OwnerId, EmbeddableEntityRef)> = claims
            .iter()
            .map(|claim| (claim.owner, claim.entity))
            .collect();
        let texts = self
            .storage
            .ingest
            .embedding_text
            .load_embedding_texts_for_host(
                &items,
                self.registry().non_embeddable_schema_ids(),
                crate::storage_ports::OperatorMaintenanceProof::new(),
            )
            .await?;
        let mut batch = Vec::with_capacity(claims.len());
        for (claim, text) in claims.into_iter().zip(texts) {
            if let Some(text) = text {
                batch.push((claim, text));
            } else {
                self.complete_unembedded(&claim, outcome).await?;
            }
        }
        Ok(batch)
    }

    /// `owner`'s route for a drain batch at or above `floor`, and whether it
    /// was looked up past the cache. `None` once the batch's `claims` went
    /// back to the queue on a stop, or the Owner backed off because its route
    /// failed or still lags `floor`.
    async fn drain_route<F: std::future::Future<Output = ()>>(
        &self,
        owner: OwnerId,
        floor: Option<u64>,
        claims: &[EmbeddingJobClaim],
        policy: crate::EmbeddingRuntimePolicy,
        stop: &DrainStop<'_, F>,
    ) -> Result<Option<(EmbeddingRoute, bool)>, StorageError> {
        let cached = tokio::select! {
            biased;
            () = stop.wait() => None,
            route = self.embedding_route(&owner) => Some(route),
        };
        match cached {
            None => {
                self.release_claims_fenced(claims, "embedding drain stopped")
                    .await;
                return Ok(None);
            }
            Some(Err(err)) => {
                self.back_off_owner(owner, policy, claims, &format!("embedding route: {err}"))
                    .await?;
                return Ok(None);
            }
            Some(Ok(route)) if crate::revision_meets_floor(route.revision(), floor) => {
                return Ok(Some((route, false)));
            }
            Some(Ok(_)) => {}
        }
        Ok(self
            .drain_fresh_route(owner, floor, claims, policy, stop)
            .await?
            .map(|route| (route, true)))
    }

    /// `owner`'s authoritative route at or above `floor`: the only route a
    /// drain looks up past the cache, so no refresh hands memory text to a
    /// model a lagging gateway still names after the Owner moved past it.
    /// `None` once `claims` went back to the queue on a stop, or the Owner
    /// backed off because its route failed or lags `floor`.
    async fn drain_fresh_route<F: std::future::Future<Output = ()>>(
        &self,
        owner: OwnerId,
        floor: Option<u64>,
        claims: &[EmbeddingJobClaim],
        policy: crate::EmbeddingRuntimePolicy,
        stop: &DrainStop<'_, F>,
    ) -> Result<Option<EmbeddingRoute>, StorageError> {
        let fresh = tokio::select! {
            biased;
            () = stop.wait() => None,
            fresh = self.embedding_route_fresh(&owner) => Some(fresh),
        };
        let reason = match fresh {
            None => {
                self.release_claims_fenced(claims, "embedding drain stopped")
                    .await;
                return Ok(None);
            }
            Some(Ok(route)) if crate::revision_meets_floor(route.revision(), floor) => {
                return Ok(Some(route));
            }
            Some(Ok(route)) => format!(
                "embedding route revision {:?} lags the owner's minimum revision {floor:?}",
                route.revision()
            ),
            Some(Err(err)) => format!("embedding route: {err}"),
        };
        self.back_off_owner(owner, policy, claims, &reason).await?;
        Ok(None)
    }

    /// `owner`'s durable minimum route revision, read now.
    async fn owner_route_floor(&self, owner: OwnerId) -> Result<Option<u64>, StorageError> {
        Ok(self
            .embedding_route_min_revisions(&[owner])
            .await?
            .get(&owner)
            .copied())
    }

    /// Embed one Owner's claims through that Owner's route, space by space.
    ///
    /// The Owner's durable minimum revision is read before its route and
    /// again before each space after a provider call, so a model move that
    /// fenced or purged the Owner while an earlier Owner or space of the
    /// batch was embedding is seen before any text leaves for a retired
    /// model. A route below the minimum is looked up once more past the
    /// cache; one that still lags backs the Owner off. Within a space, every
    /// provider call and permanent failure checks the minimum again through
    /// the batch's [`DrainFence`].
    /// `Proxiima.Embeddings.routeFailure`.
    async fn drain_owner_batch<F: std::future::Future<Output = ()>>(
        &self,
        owner: OwnerId,
        batch: Vec<(EmbeddingJobClaim, String)>,
        policy: crate::EmbeddingRuntimePolicy,
        stop: &DrainStop<'_, F>,
        outcome: &mut EmbeddingDrainOutcome,
    ) -> Result<(), StorageError> {
        let claims: Vec<EmbeddingJobClaim> = batch.iter().map(|(claim, _)| claim.clone()).collect();
        let mut floor = self.owner_route_floor(owner).await?;
        let Some((mut route, mut refreshed_route)) = self
            .drain_route(owner, floor, &claims, policy, stop)
            .await?
        else {
            return Ok(());
        };
        let mut embedded_since_floor = false;
        let mut space_groups = group_claims(batch, |(claim, _)| claim.space.clone()).into_iter();
        while let Some((space, space_batch)) = space_groups.next() {
            if stop.is_stopped() {
                let unstarted = Self::collect_remaining_claims(space_batch, space_groups);
                self.release_claims_fenced(&unstarted, "embedding drain stopped")
                    .await;
                return Ok(());
            }
            if embedded_since_floor {
                floor = self.owner_route_floor(owner).await?;
                embedded_since_floor = false;
            }
            let below_floor = !crate::revision_meets_floor(route.revision(), floor);
            if below_floor || (route.client_for(&space).is_none() && !refreshed_route) {
                let remaining: Vec<EmbeddingJobClaim> = space_batch
                    .iter()
                    .chain(space_groups.as_slice().iter().flat_map(|(_, group)| group))
                    .map(|(claim, _)| claim.clone())
                    .collect();
                let Some(fresh) = self
                    .drain_fresh_route(owner, floor, &remaining, policy, stop)
                    .await?
                else {
                    return Ok(());
                };
                route = fresh;
                refreshed_route = true;
            }
            let Some(client) = route.client_for(&space) else {
                // Keep unrouted claims retryable at the tail of the queue
                // instead of deleting them: a concurrent route change plus
                // `reconcile_embeddings_for_owner` between the gateway read
                // and settlement would skip a `processing` row and lose the
                // backfill job if the drainer deleted it. Genuine retirement
                // removes unrouted jobs via `Engine::purge_embedding_spaces`.
                let claims: Vec<EmbeddingJobClaim> =
                    space_batch.into_iter().map(|(claim, _)| claim).collect();
                self.defer_unrouted_space(owner, space, policy, &claims)
                    .await?;
                continue;
            };
            let fence = DrainFence {
                owner,
                route_revision: route.revision(),
            };
            let claims: Vec<EmbeddingJobClaim> =
                space_batch.iter().map(|(claim, _)| claim.clone()).collect();
            embedded_since_floor = true;
            match self
                .embed_claim_batch(client, fence, space_batch, outcome)
                .instrument(
                    tracing::debug_span!(target: "proxiima::stage_timing", "embedding_index",
                    batch = %uuid::Uuid::now_v7(), work = "index"),
                )
                .await
            {
                Ok(()) => {}
                // A model move raised the minimum while the provider
                // embedded: the fence stopped the next call or permanent
                // failure, or storage refused the vectors, so the claims go
                // back to the queue, where the moved route defers them until
                // the purge removes them.
                Err(StorageError::RouteRevisionStale(reason)) => {
                    tracing::info!(
                        owner = %owner.to_string(),
                        reason,
                        "embedding route moved past this batch; releasing its claims"
                    );
                    let reason = "embedding route moved past this batch";
                    self.release_claims_fenced(&claims, reason).await;
                    let unstarted = Self::collect_remaining_claims(Vec::new(), space_groups);
                    self.release_claims_fenced(&unstarted, reason).await;
                    return Ok(());
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    fn collect_remaining_claims(
        current: Vec<(EmbeddingJobClaim, String)>,
        rest: impl Iterator<Item = (EmbeddingSpace, Vec<(EmbeddingJobClaim, String)>)>,
    ) -> Vec<EmbeddingJobClaim> {
        let mut claims: Vec<EmbeddingJobClaim> =
            current.into_iter().map(|(claim, _)| claim).collect();
        for (_, group) in rest {
            claims.extend(group.into_iter().map(|(claim, _)| claim));
        }
        claims
    }

    /// A route lookup failure backs off the Owner, independently of clients.
    async fn back_off_owner(
        &self,
        owner: OwnerId,
        policy: crate::EmbeddingRuntimePolicy,
        claims: &[EmbeddingJobClaim],
        reason: &str,
    ) -> Result<(), StorageError> {
        let retry_in = self.embedding_control.route_failed(
            owner,
            policy.worker_interval(),
            tokio::time::Instant::now(),
        );
        tracing::warn!(
            owner = %owner.to_string(),
            ?retry_in,
            reason,
            "embedding owner backed off; releasing its jobs"
        );
        if claims.is_empty() {
            return Ok(());
        }
        self.storage
            .ingest
            .embedding_job
            .release_embedding_jobs(claims, reason)
            .await
    }

    /// Defer claims for a space absent from the owner's current/next route and
    /// back off only that `(owner, space)` pair so active spaces keep draining
    /// without spinning while keeping the jobs retryable if the space is
    /// concurrently enabled (and removable via [`Self::purge_embedding_spaces`]
    /// once retired).
    async fn defer_unrouted_space(
        &self,
        owner: OwnerId,
        space: EmbeddingSpace,
        policy: crate::EmbeddingRuntimePolicy,
        claims: &[EmbeddingJobClaim],
    ) -> Result<(), StorageError> {
        let retry_in = self.embedding_control.space_unrouted(
            owner,
            space.clone(),
            policy.worker_interval(),
            tokio::time::Instant::now(),
        );
        tracing::debug!(
            owner = %owner.to_string(),
            model = space.model_id(),
            dim = space.dim().width(),
            ?retry_in,
            count = claims.len(),
            "embedding space not in owner route; deferring claims"
        );
        if claims.is_empty() {
            return Ok(());
        }
        self.storage
            .ingest
            .embedding_job
            .defer_embedding_jobs(claims, "owner route does not name space")
            .await
    }

    /// Complete a claim without a vector because its memory or Goal yields no
    /// embeddable text.
    async fn complete_unembedded(
        &self,
        claim: &EmbeddingJobClaim,
        outcome: &mut EmbeddingDrainOutcome,
    ) -> Result<(), StorageError> {
        outcome.processed += 1;
        self.storage
            .ingest
            .embedding_job
            .complete_embedding_job(claim)
            .await
    }

    /// Embed one Owner's claims in one space, run by run in queue order
    /// ([`ClaimRun`]). The first provider failure ends the batch.
    async fn embed_claim_batch(
        &self,
        client: &BoundEmbeddingClient,
        fence: DrainFence,
        batch: Vec<(EmbeddingJobClaim, String)>,
        outcome: &mut EmbeddingDrainOutcome,
    ) -> Result<(), StorageError> {
        let mut runs = ClaimRun::split(batch).into_iter();
        while let Some(run) = runs.next() {
            let stopped = match run {
                ClaimRun::Fresh(items) => {
                    self.embed_fresh_run(client, fence, items, outcome).await?
                }
                ClaimRun::Deferred(item) => {
                    self.embed_claims_individually(client, fence, vec![item], outcome)
                        .await?
                }
            };
            if let Some(mut stopped) = stopped {
                stopped.unsent.extend(runs.flat_map(ClaimRun::into_claims));
                return self.settle_stopped(stopped).await;
            }
        }
        Ok(())
    }

    /// Embed consecutive fresh claims together where the client submits a batch
    /// in one request, as many passages in one as the policy allows; otherwise
    /// settle each job individually, so an error mid-run never defers untouched
    /// jobs after it.
    async fn embed_fresh_run(
        &self,
        client: &BoundEmbeddingClient,
        fence: DrainFence,
        run: Vec<ClaimedText>,
        outcome: &mut EmbeddingDrainOutcome,
    ) -> Result<Option<Stopped>, StorageError> {
        if !client.batches_requests() {
            return self
                .embed_claims_individually(client, fence, run, outcome)
                .await;
        }
        let most = self.texts_of_a_request(client);
        let mut groups = grouped(run, most).into_iter();
        while let Some(group) = groups.next() {
            let stopped = self.embed_together(client, fence, group, outcome).await?;
            if let Some(mut stopped) = stopped {
                let unsent = groups.flatten().map(|item| item.claim);
                stopped.unsent.extend(unsent);
                return Ok(Some(stopped));
            }
        }
        Ok(None)
    }

    async fn embed_together(
        &self,
        client: &BoundEmbeddingClient,
        fence: DrainFence,
        group: Vec<ClaimedText>,
        outcome: &mut EmbeddingDrainOutcome,
    ) -> Result<Option<Stopped>, StorageError> {
        let texts = group.iter().flat_map(|item| item.passages.clone());
        let texts: Vec<String> = texts.collect();
        let most = self.texts_of_a_request(client);
        let (vectors, asked) = match self.fenced_embed(client, fence, &texts, most).await {
            Ok(vectors) => (Ok(vectors), texts.len()),
            Err(DrainCallError::Llm { error, texts }) => (Err(error), texts),
            Err(DrainCallError::Store(err)) => return Err(err),
        };
        match drain_action(vectors) {
            DrainAction::Publish(vectors) => {
                let mut vectors = vectors.into_iter();
                let stored: Vec<_> = group
                    .iter()
                    .map(|item| {
                        let passages = vectors.by_ref().take(item.passages.len());
                        (&item.claim, passages.collect())
                    })
                    .collect();
                let count = stored.len();
                self.store_claim_embeddings(client, fence.route_revision, stored)
                    .await?;
                outcome.processed += count;
                Ok(None)
            }
            // A passage alone in its request would only be refused again. A group
            // that takes several requests is one claim.
            DrainAction::Isolate(refusal) if asked == 1 => {
                for item in &group {
                    self.fail_refused(fence, &item.claim, refusal, outcome)
                        .await?;
                }
                Ok(None)
            }
            DrainAction::Isolate(_) => {
                self.embed_claims_individually(client, fence, group, outcome)
                    .await
            }
            DrainAction::Stop(stop) => Ok(Some(Stopped {
                sent: group.into_iter().map(|item| item.claim).collect(),
                stop,
                unsent: Vec::new(),
            })),
        }
    }

    /// Defer or release the claims a failure stopped at, and release the
    /// claims after them.
    async fn settle_stopped(&self, stopped: Stopped) -> Result<(), StorageError> {
        let jobs = &self.storage.ingest.embedding_job;
        let Stopped {
            mut sent,
            stop,
            unsent,
        } = stopped;
        match stop {
            Stop::Defer(error) => {
                let reason = format!("embed text: {error}");
                jobs.defer_embedding_jobs(&sent, &reason).await?;
                if unsent.is_empty() {
                    return Ok(());
                }
                jobs.release_embedding_jobs(&unsent, &reason).await
            }
            Stop::Release(error) => {
                sent.extend(unsent);
                jobs.release_embedding_jobs(&sent, &format!("embed text: {error}"))
                    .await
            }
        }
    }

    /// Reclaim once per `Proxiima.Embeddings.heartbeatDivisor` interval,
    /// so a worker draining a backlog avoids a reclaim query on each batch.
    async fn reclaim_stale_embedding_claims(
        &self,
        policy: crate::EmbeddingRuntimePolicy,
    ) -> Result<(), StorageError> {
        if !self.embedding_control.reclaim_due(
            tokio::time::Instant::now(),
            policy.claim_heartbeat_interval(),
        ) {
            return Ok(());
        }
        let reclaimed = self
            .storage
            .ingest
            .embedding_job
            .reclaim_stale_embedding_jobs(policy.stale_claim_timeout_seconds())
            .await?;
        if reclaimed > 0 {
            tracing::info!(
                reclaimed,
                stale_after_seconds = policy.stale_claim_timeout_seconds(),
                "reclaimed abandoned processing embedding jobs before draining"
            );
        }
        Ok(())
    }

    // `Proxiima.Embeddings.publishChunks`.
    async fn store_claim_embeddings(
        &self,
        client: &BoundEmbeddingClient,
        route_revision: Option<u64>,
        stored: Vec<(&EmbeddingJobClaim, Vec<Vec<f32>>)>,
    ) -> Result<(), StorageError> {
        let mut vectors = Vec::with_capacity(stored.len());
        for (_, chunks) in &stored {
            vectors.push(super::memory_authoring::space_vectors(
                client,
                chunks.clone(),
            )?);
        }
        let writes: Vec<EmbeddingWrite<'_>> = stored
            .iter()
            .zip(&vectors)
            .map(|((claim, _), vectors)| EmbeddingWrite {
                owner: &claim.owner,
                entity: claim.entity,
                vectors,
                route_revision,
                proof: crate::storage_ports::EmbeddingWriteProof::for_claim(claim),
            })
            .collect();
        self.storage
            .ingest
            .embedding_write
            .insert_embeddings(&writes)
            .await?;
        Ok(())
    }

    /// `Err(StorageError::RouteRevisionStale)` once `fence`'s Owner's durable
    /// minimum revision passed the batch's route revision ([`DrainFence`]).
    async fn check_drain_fence(&self, fence: DrainFence) -> Result<(), StorageError> {
        let floor = self.owner_route_floor(fence.owner).await?;
        if crate::revision_meets_floor(fence.route_revision, floor) {
            return Ok(());
        }
        Err(StorageError::RouteRevisionStale(format!(
            "embedding route revision {:?} lags the owner's minimum revision {floor:?}",
            fence.route_revision
        )))
    }

    /// The most texts `client` sends in one request.
    fn texts_of_a_request(&self, client: &BoundEmbeddingClient) -> usize {
        if client.batches_requests() {
            self.embedding_runtime_policy().batch_size()
        } else {
            1
        }
    }

    /// The vectors of `texts`, `most` of them in one provider call, each call
    /// sent only while `fence` holds.
    async fn fenced_embed(
        &self,
        client: &BoundEmbeddingClient,
        fence: DrainFence,
        texts: &[String],
        most: usize,
    ) -> Result<Vec<Vec<f32>>, DrainCallError> {
        let mut vectors = Vec::with_capacity(texts.len());
        for texts in texts.chunks(most) {
            self.check_drain_fence(fence)
                .await
                .map_err(DrainCallError::Store)?;
            let answered = match texts {
                [text] if most == 1 => client.embed(text).await.map(|vector| vec![vector]),
                texts => client.embed_many(texts).await,
            };
            vectors.extend(answered.map_err(|error| DrainCallError::Llm {
                error,
                texts: texts.len(),
            })?);
        }
        Ok(vectors)
    }

    /// Isolate an input-refused group, or send a deferred claim alone, one
    /// passage in each call. A refused passage fails its claim for good: a
    /// memory is covered whole or not at all. Another failure stops at the
    /// current job; the jobs after it were not sent. Every call and every
    /// permanent failure goes through `fence`.
    async fn embed_claims_individually(
        &self,
        client: &BoundEmbeddingClient,
        fence: DrainFence,
        batch: Vec<ClaimedText>,
        outcome: &mut EmbeddingDrainOutcome,
    ) -> Result<Option<Stopped>, StorageError> {
        let mut pending = batch.into_iter();
        while let Some(ClaimedText { claim, passages }) = pending.next() {
            match self.fenced_embed(client, fence, &passages, 1).await {
                Ok(vectors) => {
                    let stored = vec![(&claim, vectors)];
                    self.store_claim_embeddings(client, fence.route_revision, stored)
                        .await?;
                    outcome.processed += 1;
                }
                Err(DrainCallError::Llm {
                    error: LlmError::InputRefused(refusal),
                    ..
                }) => self.fail_refused(fence, &claim, refusal, outcome).await?,
                Err(DrainCallError::Llm { error, .. }) => {
                    return Ok(Some(Stopped {
                        sent: vec![claim],
                        stop: Stop::of(error),
                        unsent: pending.map(|item| item.claim).collect(),
                    }));
                }
                Err(DrainCallError::Store(err)) => return Err(err),
            }
        }
        Ok(None)
    }

    /// Fail the claim of a text the provider refused.
    async fn fail_refused(
        &self,
        fence: DrainFence,
        claim: &EmbeddingJobClaim,
        refusal: EmbeddingInputRefusal,
        outcome: &mut EmbeddingDrainOutcome,
    ) -> Result<(), StorageError> {
        // The read ends the batch early on any store; the store checks the
        // revision again with the update, so a purge that raises the minimum in
        // between still fails nothing.
        self.check_drain_fence(fence).await?;
        self.storage
            .ingest
            .embedding_job
            .fail_embedding_job_permanently(
                claim,
                fence.route_revision,
                &format!("embed text: {refusal}"),
            )
            .await?;
        outcome.processed += 1;
        outcome.failed += 1;
        Ok(())
    }

    /// Host-invoked reconciliation: enqueue durable embedding jobs for
    /// metadata-eligible heads in `scope` for a space their Owner's route names.
    /// The drain resolves their text. Complements [`Self::drain_embedding_jobs`]:
    /// drain heals the queue, reconcile heals the *absence* of queue entries
    /// (memories written while an Owner had no route, route changes,
    /// `failed` jobs whose retries are exhausted). Idempotent; like drain,
    /// the caller controls invocation — no worker or timer is spawned.
    ///
    /// Owners are read a page at a time and routed; Owners whose routes name
    /// the same space are reconciled in one pass. An Owner the host cannot
    /// route is skipped and logged: reconcile only heals, so there is no
    /// write to refuse.
    ///
    /// # Errors
    ///
    /// Returns storage errors from the owner scan and the
    /// reconciliation scan/enqueue. `limit: None` uses
    /// [`crate::EMBEDDING_RECONCILE_DEFAULT_LIMIT`]; it bounds the selected
    /// enqueue candidates across all Owners. The keyset walk stops at that
    /// budget or at exhaustion. No cursor survives the call.
    /// `Proxiima.Embeddings.routeFailure`.
    pub async fn reconcile_embeddings(
        &self,
        scope: crate::EmbeddingReconcileScope,
        limit: Option<i64>,
    ) -> Result<crate::EmbeddingReconcileOutcome, StorageError> {
        match self
            .reconcile_embeddings_until(
                scope,
                limit,
                std::future::pending(),
                None,
                &crate::storage_ports::ReconcileCursor::default(),
                &crate::storage_ports::UnsettledBackends::default(),
            )
            .await?
        {
            crate::ReconcileUntilOutcome::Settled(outcome)
            | crate::ReconcileUntilOutcome::Stopped(outcome) => Ok(outcome),
            crate::ReconcileUntilOutcome::Unsettled(_) => Err(StorageError::Unavailable(
                "reconcile transaction outcome remained unconfirmed".into(),
            )),
        }
    }

    /// [`Self::reconcile_embeddings`] with cooperative early stop `stop` and an
    /// optional wall-clock `deadline`: pending route lookups and connection
    /// waits yield immediately when `stop` resolves or `deadline` expires,
    /// admitted write transactions carry transaction-local timeouts capped to
    /// the remaining budget and settle (commit or roll back) before returning,
    /// and no new transaction opens afterward. If a started write transaction
    /// disconnects without confirmed settlement from PostgreSQL, returns
    /// [`crate::ReconcileUntilOutcome::Unsettled`] so the caller does not
    /// acknowledge quiescence or start draining while PostgreSQL may still
    /// hold that transaction's locks; `unsettled` then names the backends
    /// that ran them, for the caller to end
    /// ([`Self::end_reconcile_backend`]). Each Owner's scan resumes after
    /// `cursor` and advances it, so a later pass with the same cursor reads
    /// on from where this one stopped.
    ///
    /// # Errors
    ///
    /// Returns storage errors from owner paging or reconciliation.
    pub async fn reconcile_embeddings_until<F>(
        &self,
        scope: crate::EmbeddingReconcileScope,
        limit: Option<i64>,
        stop: F,
        deadline: Option<tokio::time::Instant>,
        cursor: &crate::storage_ports::ReconcileCursor,
        unsettled: &crate::storage_ports::UnsettledBackends,
    ) -> Result<crate::ReconcileUntilOutcome, StorageError>
    where
        F: std::future::Future<Output = ()> + Send,
    {
        if self.embedding_router.is_none() {
            return Ok(crate::ReconcileUntilOutcome::Settled(
                crate::EmbeddingReconcileOutcome::default(),
            ));
        }
        let maintenance = &self.storage.owner_inverse.embedding_maintenance;
        crate::storage_ports::ReconcileStop::drive_with_deadline(
            stop,
            deadline,
            |stop| async move {
                let stop = stop.with_unsettled(unsettled.clone());
                // The minimum route revision of each Owner of the page being
                // routed, read once with the page. A first lookup takes its
                // Owner's entry; a lookup again after a stale refusal finds
                // none and reads the minimum afresh.
                let floors = std::sync::Mutex::new(std::collections::HashMap::new());
                reconcile_routed_owners_until(
                    limit,
                    &stop,
                    |after, page_limit| {
                        let stop = &stop;
                        let floors = &floors;
                        async move {
                            self.reconcile_owner_page_with_floors(after, page_limit, stop, floors)
                                .await
                        }
                    },
                    // An Owner whose route still lags its durable minimum
                    // revision is skipped like one the host cannot route.
                    |owner| {
                        let floor = floors
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&owner);
                        async move {
                            match floor {
                                Some(floor) => match self.embedding_route(&owner).await {
                                    Ok(route) => {
                                        self.embedding_route_meeting(&owner, route, floor).await
                                    }
                                    Err(err) => Err(FloorRouteError::Route(err)),
                                },
                                None => self.embedding_route_at_floor(&owner).await,
                            }
                            .map_err(|err| EmbeddingRouteError::new(err.to_string()))
                        }
                    },
                    |space, revision, owners, budget| {
                        let stop = &stop;
                        async move {
                            maintenance
                                .reconcile_embeddings_until(
                                    crate::EmbeddingReconcileOptions {
                                        space: &space,
                                        owners: Some(&owners),
                                        scope,
                                        limit: Some(budget),
                                        route_revision: revision,
                                        non_embeddable_schemas: self
                                            .registry()
                                            .non_embeddable_schema_ids(),
                                    },
                                    self.embedding_runtime_policy(),
                                    stop,
                                    cursor,
                                    crate::storage_ports::OperatorMaintenanceProof::new(),
                                )
                                .await
                        }
                    },
                )
                .await
            },
        )
        .await
    }

    /// End a backend a reconcile pass left unconfirmed, if it still runs,
    /// and answer whether it is seen gone.
    ///
    /// # Errors
    ///
    /// Returns storage errors from the probe.
    pub async fn end_reconcile_backend(
        &self,
        backend: &crate::storage_ports::ReconcileBackend,
    ) -> Result<crate::storage_ports::ReconcileBackendProbe, StorageError> {
        self.storage
            .owner_inverse
            .embedding_maintenance
            .end_reconcile_backend(
                backend,
                crate::storage_ports::OperatorMaintenanceProof::new(),
            )
            .await
    }

    async fn reconcile_owner_page_with_floors(
        &self,
        after: Option<OwnerId>,
        page_limit: i64,
        stop: &crate::storage_ports::ReconcileStop,
        floors: &std::sync::Mutex<std::collections::HashMap<OwnerId, Option<u64>>>,
    ) -> Result<crate::OwnerPageUntilOutcome, StorageError> {
        let maintenance = &self.storage.owner_inverse.embedding_maintenance;
        let outcome = maintenance
            .embedding_owner_page_until(
                after,
                page_limit,
                stop,
                crate::storage_ports::OperatorMaintenanceProof::new(),
            )
            .await?;
        let crate::OwnerPageUntilOutcome::Settled(page) = &outcome else {
            return Ok(outcome);
        };
        if page.is_empty() {
            return Ok(outcome);
        }
        if stop.is_stopped() || stop.deadline_expired() {
            return Ok(crate::OwnerPageUntilOutcome::Stopped);
        }
        let page_floors = match maintenance
            .embedding_route_min_revisions_until(
                page,
                stop,
                crate::storage_ports::OperatorMaintenanceProof::new(),
            )
            .await?
        {
            crate::RouteFloorsUntilOutcome::Settled(floors) => floors,
            crate::RouteFloorsUntilOutcome::Stopped => {
                return Ok(crate::OwnerPageUntilOutcome::Stopped);
            }
            crate::RouteFloorsUntilOutcome::Unsettled => {
                return Ok(crate::OwnerPageUntilOutcome::Unsettled);
            }
        };
        *floors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = page
            .iter()
            .map(|owner| (*owner, page_floors.get(owner).copied()))
            .collect();
        Ok(outcome)
    }

    /// [`Self::reconcile_embeddings`] for one Owner: enqueue `owner`'s
    /// missing jobs in every space its unrevisioned route names, current then
    /// next, without reading any other Owner. A host calls it when it moved
    /// that Owner's route, so the next space fills without a sweep of every
    /// Owner. No router, or a route naming no space, reconciles nothing.
    ///
    /// For revisioned routers (such as the HTTP route gateway, whose
    /// [`EmbeddingRoute::revision`] is `Some`), use
    /// [`Self::reconcile_embeddings_for_owner_at_revision`] with the published
    /// route revision; this unguarded entry point refuses revisioned routes
    /// fail-closed so a lagging gateway replica cannot accept an older revision
    /// and report zero enqueues as success.
    ///
    /// # Errors
    ///
    /// `Internal` when the host cannot route `owner`: unlike the sweep,
    /// a named Owner that cannot be routed is the caller's answer, not a
    /// skip (`Proxiima.Embeddings.routeFailure`). `ConstraintViolation` when
    /// the router returns a revisioned route (call
    /// [`Self::reconcile_embeddings_for_owner_at_revision`]), and for a
    /// negative `limit` before the route is read. Storage errors
    /// from the scan and enqueue. `limit` bounds the candidates across both
    /// spaces as it does across Owners in the sweep. Under
    /// [`EmbeddingReconcileScope::IncludeStale`](crate::EmbeddingReconcileScope::IncludeStale)
    /// the heads missing from any routed space take the budget first, so a
    /// bounded pass never refreshes covered `current` heads while `next`
    /// lacks one; the refresh of covered heads gets what is left.
    /// `Proxiima.Embeddings.writeSpaces`.
    pub async fn reconcile_embeddings_for_owner(
        &self,
        owner: &OwnerId,
        scope: crate::EmbeddingReconcileScope,
        limit: Option<i64>,
    ) -> Result<crate::EmbeddingReconcileOutcome, StorageError> {
        refuse_negative_limit(limit)?;
        if self.embedding_router.is_none() {
            return Ok(crate::EmbeddingReconcileOutcome::default());
        }
        let route = self.embedding_route_fresh(owner).await?;
        refuse_revisioned(
            "reconcile_embeddings_for_owner",
            "reconcile_embeddings_for_owner_at_revision",
            route.revision(),
        )?;
        if route.spaces().is_empty() || limit == Some(0) {
            return Ok(crate::EmbeddingReconcileOutcome::default());
        }
        self.reconcile_owner_route(owner, &route, scope, limit, crate::OpenWrites::Wait)
            .await
    }

    /// [`Self::reconcile_embeddings_for_owner`] for revisioned route gateways,
    /// at exactly `revision`, the revision published for the route change
    /// (`Proxiima.Embeddings.exactRevision`): it resolves an authoritative
    /// route (`route_fresh`) and queues, in one transaction across the route's
    /// spaces, only while `owner`'s durable minimum, read under its route
    /// revision lock in that transaction, is at most `revision`. A host's
    /// publication of a newer revision raises that minimum under the same
    /// lock (`Proxiima.Embeddings.nothing_written_after_a_publication`), so a reconcile that
    /// meets a moved route writes nothing and answers
    /// [`crate::AtRevision::RouteMoved`].
    ///
    /// # Errors
    ///
    /// [`StorageError::RouteRevisionStale`] without scanning or enqueuing if
    /// the gateway serves a revision below `revision`, or one the router
    /// refuses as older than an answer it saw ([`EmbeddingRouteError::stale`]);
    /// [`StorageError::Unavailable`] if no router is installed or it omits a
    /// revision; otherwise the same errors as
    /// [`Self::reconcile_embeddings_for_owner`].
    pub async fn reconcile_embeddings_for_owner_at_revision(
        &self,
        owner: &OwnerId,
        scope: crate::EmbeddingReconcileScope,
        limit: Option<i64>,
        revision: u64,
    ) -> Result<crate::AtRevision<crate::EmbeddingReconcileOutcome>, StorageError> {
        refuse_negative_limit(limit)?;
        let Some(route) = self.route_at(owner, revision, "reconcile").await? else {
            return Ok(crate::AtRevision::RouteMoved);
        };
        moved_past(
            self.reconcile_owner_route(owner, &route, scope, limit, crate::OpenWrites::Wait)
                .await,
        )
    }

    /// Queue `owner`'s missing jobs in the spaces `route` names, current then
    /// next, `limit` bounding the candidates across both, in one transaction.
    async fn reconcile_owner_route(
        &self,
        owner: &OwnerId,
        route: &EmbeddingRoute,
        scope: crate::EmbeddingReconcileScope,
        limit: Option<i64>,
        open_writes: crate::OpenWrites,
    ) -> Result<crate::EmbeddingReconcileOutcome, StorageError> {
        let spaces = route.spaces();
        self.storage
            .owner_inverse
            .embedding_maintenance
            .reconcile_owner_embeddings(
                crate::OwnerReconcileOptions {
                    owner,
                    spaces: &spaces,
                    scope,
                    limit: Some(limit.unwrap_or(crate::EMBEDDING_RECONCILE_DEFAULT_LIMIT)),
                    route_revision: route.revision(),
                    non_embeddable_schemas: self.registry().non_embeddable_schema_ids(),
                    open_writes,
                },
                self.embedding_runtime_policy(),
                crate::storage_ports::OperatorMaintenanceProof::new(),
            )
            .await
    }

    /// Host-invoked: `owner`'s embedding state in every space its unrevisioned
    /// route names and every space it still has vectors, heads, jobs or host
    /// index debt in.
    ///
    /// Read it while an Owner moves to a new model: once the `Next` space's
    /// counts [embed every head](crate::EmbeddingSpaceCounts::every_head_embedded)
    /// the host can flip the route to `current(next)` and search moves with
    /// it. `Unrouted` rows are what [`Self::purge_embedding_spaces`] (or
    /// [`Self::purge_embedding_spaces_at_revision`]) deletes; one stays listed
    /// until it [is cleared](crate::EmbeddingSpaceCounts::is_cleared), its
    /// host index debt paid by the embedding drain included.
    ///
    /// For revisioned routers (whose [`EmbeddingRoute::revision`] is `Some`),
    /// use [`Self::embedding_coverage_at_revision`] with the expected route
    /// revision so a lagging gateway replica cannot misclassify the new space
    /// as `Unrouted`.
    ///
    /// # Errors
    ///
    /// Storage errors from the counts; `Internal` when the host cannot
    /// route `owner`; `ConstraintViolation` when the router returns a
    /// revisioned route (call [`Self::embedding_coverage_at_revision`]).
    pub async fn embedding_coverage(
        &self,
        owner: &OwnerId,
    ) -> Result<Vec<crate::EmbeddingSpaceCoverage>, StorageError> {
        let route = self.embedding_route_fresh(owner).await?;
        refuse_revisioned(
            "embedding_coverage",
            "embedding_coverage_at_revision",
            route.revision(),
        )?;
        self.coverage_of_route(owner, &route).await
    }

    /// [`Self::embedding_coverage`] for revisioned route gateways, at exactly
    /// `revision` (`Proxiima.Embeddings.exactRevision`): the counts of the
    /// route an authoritative lookup (`route_fresh`) answers at `revision`,
    /// read by storage in one statement with `owner`'s durable minimum under
    /// its route revision lock, while that minimum is at most `revision`.
    ///
    /// # Errors
    ///
    /// [`StorageError::RouteRevisionStale`] if the gateway serves a revision
    /// below `revision`, or one the router refuses as older than an answer it
    /// saw ([`EmbeddingRouteError::stale`]); [`StorageError::Unavailable`] if
    /// no router is installed or it omits a revision; otherwise the same
    /// errors as [`Self::embedding_coverage`].
    pub async fn embedding_coverage_at_revision(
        &self,
        owner: &OwnerId,
        revision: u64,
    ) -> Result<crate::AtRevision<Vec<crate::EmbeddingSpaceCoverage>>, StorageError> {
        let Some(route) = self.route_at(owner, revision, "coverage").await? else {
            return Ok(crate::AtRevision::RouteMoved);
        };
        moved_past(self.coverage_of_route(owner, &route).await)
    }

    async fn coverage_of_route(
        &self,
        owner: &OwnerId,
        route: &EmbeddingRoute,
    ) -> Result<Vec<crate::EmbeddingSpaceCoverage>, StorageError> {
        let rows = self
            .storage
            .owner_inverse
            .embedding_maintenance
            .embedding_coverage(
                owner,
                &route.spaces(),
                self.registry().non_embeddable_schema_ids(),
                route.revision(),
                crate::storage_ports::OperatorMaintenanceProof::new(),
            )
            .await?;
        let serves = |client: Option<&BoundEmbeddingClient>, space: &EmbeddingSpace| {
            client.is_some_and(|client| client.space() == space)
        };
        Ok(rows
            .into_iter()
            .map(|(space, counts)| {
                let role = if serves(route.current_client(), &space) {
                    crate::EmbeddingSpaceRole::Current
                } else if serves(route.next_client(), &space) {
                    crate::EmbeddingSpaceRole::Next
                } else {
                    crate::EmbeddingSpaceRole::Unrouted
                };
                crate::EmbeddingSpaceCoverage {
                    space,
                    role,
                    counts,
                }
            })
            .collect())
    }

    /// Host-invoked: delete one batch of `owner`'s vectors, heads and jobs in
    /// every space its unrevisioned route no longer names — the last step of
    /// a model move, and the offboarding step when an Owner's route becomes
    /// `none()`. Call it again while the batch says [more](crate::EmbeddingPurgeBatch::more)
    /// may be left, so cleanup never holds a caller's other work.
    ///
    /// For revisioned routers (such as the HTTP route gateway, whose
    /// [`EmbeddingRoute::revision`] is `Some`), use
    /// [`Self::purge_embedding_spaces_at_revision`] with the revision from the
    /// completed cutover; this unguarded entry point refuses revisioned routes
    /// fail-closed so a lagging gateway replica cannot cause purge to delete
    /// the active embedding space.
    ///
    /// It resolves an authoritative route (`route_fresh`) first. Because
    /// external route state lives outside the database transaction, hosts
    /// must serialize enabling a new space on `owner`'s route against running
    /// purge for that same Owner. A `processing` job stays: its drain defers
    /// it back to `pending`, and a later purge removes it. A drain batch that
    /// resolved the route before the host flipped it can still land a vector
    /// in the old space after this returns; [`Self::embedding_coverage`]
    /// shows it and a later purge removes it.
    ///
    /// # Errors
    ///
    /// `Internal` when no embedding router is installed — the engine would
    /// read that as "no spaces" and delete everything — or when the host
    /// cannot route `owner`; `ConstraintViolation` when the router returns a
    /// revisioned route (call [`Self::purge_embedding_spaces_at_revision`]);
    /// neither deletes anything. A storage error deletes nothing of the
    /// batch. `Proxiima.Embeddings.routeFailure`.
    pub async fn purge_embedding_spaces(
        &self,
        owner: &OwnerId,
    ) -> Result<crate::EmbeddingPurgeBatch, StorageError> {
        refuse_purge_without_router(self.embedding_router.is_some())?;
        let route = self.embedding_route_fresh(owner).await?;
        refuse_revisioned(
            "purge_embedding_spaces",
            "purge_embedding_spaces_at_revision",
            route.revision(),
        )?;
        self.purge_route_batch(owner, &route).await
    }

    /// [`Self::purge_embedding_spaces`] for revisioned route gateways, at
    /// exactly `revision`, the revision committed by the completed cutover
    /// (`Proxiima.Embeddings.exactRevision`): the batch deletes in the spaces
    /// outside the route an authoritative lookup (`route_fresh`) answers at
    /// `revision`. Its transaction takes `owner`'s route revision lock
    /// exclusively and deletes only while the durable minimum is at most
    /// `revision`, raising it to `revision` before deleting, so no writer and
    /// no vector search on any replica uses a purged space again.
    ///
    /// # Errors
    ///
    /// [`StorageError::RouteRevisionStale`] if the gateway serves a revision
    /// below `revision`, or one the router refuses as older than an answer it
    /// saw ([`EmbeddingRouteError::stale`]); [`StorageError::Unavailable`] if
    /// it omits a revision; otherwise the same errors as
    /// [`Self::purge_embedding_spaces`]. None of them deletes anything.
    pub async fn purge_embedding_spaces_at_revision(
        &self,
        owner: &OwnerId,
        revision: u64,
    ) -> Result<crate::AtRevision<crate::EmbeddingPurgeBatch>, StorageError> {
        refuse_purge_without_router(self.embedding_router.is_some())?;
        let Some(route) = self.route_at(owner, revision, "purge").await? else {
            return Ok(crate::AtRevision::RouteMoved);
        };
        moved_past(self.purge_route_batch(owner, &route).await)
    }

    /// One purge batch in the spaces outside `route`, in one transaction.
    /// Storage raises the durable minimum to the route's revision in it,
    /// after waiting for every write admitted under an older one, and
    /// refuses a revision below the minimum.
    async fn purge_route_batch(
        &self,
        owner: &OwnerId,
        route: &EmbeddingRoute,
    ) -> Result<crate::EmbeddingPurgeBatch, StorageError> {
        const BATCH: i64 = 1_000;
        let deleted = self
            .storage
            .owner_inverse
            .embedding_maintenance
            .purge_embedding_spaces(
                owner,
                &route.spaces(),
                BATCH,
                route.revision(),
                crate::storage_ports::OperatorMaintenanceProof::new(),
            )
            .await?;
        let cut = u64::try_from(BATCH).unwrap_or(u64::MAX);
        Ok(crate::EmbeddingPurgeBatch {
            deleted,
            more: deleted.vectors >= cut || deleted.heads >= cut || deleted.jobs >= cut,
        })
    }

    /// `owner`'s authoritative route if it is at `revision`; `None` once it
    /// moved past it. `op` names the call in the refusals. With the storage
    /// refusal [`moved_past`] reads, a call acts at no revision but its own
    /// (`Proxiima.Embeddings.acts_only_at_its_revision`).
    async fn route_at(
        &self,
        owner: &OwnerId,
        revision: u64,
        op: &str,
    ) -> Result<Option<EmbeddingRoute>, StorageError> {
        if self.embedding_router.is_none() {
            return Err(StorageError::Unavailable(format!(
                "no embedding router is installed; cannot {op} at route revision {revision}"
            )));
        }
        let route = self.embedding_route_fresh(owner).await?;
        match route.revision() {
            None => Err(StorageError::Unavailable(format!(
                "embedding router returned no revision; cannot {op} at route revision {revision}"
            ))),
            Some(actual) if actual < revision => Err(StorageError::RouteRevisionStale(format!(
                "embedding route gateway returned stale revision {actual} below revision \
                 {revision}; refusing {op}"
            ))),
            Some(actual) => Ok((actual == revision).then_some(route)),
        }
    }
}

/// Run `write` through the `held` route, then once more through the one
/// `at_floor` answers if the held one lags its Owner's minimum revision.
///
/// The write's own transaction checks that minimum under its lock, so a held
/// route needs no read of the minimum first. One below it is refused with
/// nothing written. Each guard is held until its write answered.
pub(in crate::engine) async fn routed_write<T, F>(
    held: Option<(crate::WriteSpaces, WriteRouteGuard)>,
    at_floor: impl Future<Output = Result<(crate::WriteSpaces, WriteRouteGuard), ProtocolError>>,
    write: impl Fn(crate::WriteSpaces) -> F,
) -> Result<Result<T, StorageError>, ProtocolError>
where
    F: Future<Output = Result<T, StorageError>>,
{
    if let Some((spaces, _write_guard)) = held {
        match write(spaces).await {
            Err(StorageError::RouteRevisionStale(_)) => {}
            outcome => return Ok(outcome),
        }
    }
    let (spaces, _write_guard) = at_floor.await?;
    Ok(write(spaces).await)
}

/// The route a write is admitted through, or the refusal it answers. The
/// host's message can name its own configuration, so it stays in the log.
fn refused_write(
    owner: &OwnerId,
    route: Result<EmbeddingRoute, FloorRouteError>,
) -> Result<EmbeddingRoute, ProtocolError> {
    route.map_err(|err| route_refusal(owner, &err))
}

fn route_refusal(owner: &OwnerId, err: &FloorRouteError) -> ProtocolError {
    tracing::warn!(
        owner = %owner.to_string(),
        error = %err,
        "embedding route refused for a write"
    );
    ProtocolError::internal(match err {
        FloorRouteError::Route(_) => "no embedding route for this owner",
        FloorRouteError::Floor(_) => "embedding route minimum revision unavailable",
        FloorRouteError::Lags { .. } => "embedding route lags this owner's minimum revision",
    })
}

fn refuse_negative_limit(limit: Option<i64>) -> Result<(), StorageError> {
    if limit.is_some_and(|limit| limit < 0) {
        return Err(StorageError::ConstraintViolation(
            "embedding reconcile limit must not be negative".into(),
        ));
    }
    Ok(())
}

fn refuse_purge_without_router(installed: bool) -> Result<(), StorageError> {
    if installed {
        return Ok(());
    }
    Err(StorageError::Internal(
        "no embedding router is installed; refusing to purge every space".into(),
    ))
}

/// An unguarded call refuses a revisioned route: its caller is a revisioned
/// host that must name the revision.
fn refuse_revisioned(
    unguarded_op: &str,
    guarded_op: &str,
    revision: Option<u64>,
) -> Result<(), StorageError> {
    match revision {
        None => Ok(()),
        Some(rev) => Err(StorageError::ConstraintViolation(format!(
            "{unguarded_op} refuses revisioned route (revision {rev}): \
             use {guarded_op} with the route's revision"
        ))),
    }
}

/// Storage's refusal of a route revision below `owner`'s durable minimum,
/// read under the route revision lock in the call's own transaction: a
/// fence, purge or write recorded a later revision, so the route moved past
/// the one the call acts at.
fn moved_past<T>(result: Result<T, StorageError>) -> Result<crate::AtRevision<T>, StorageError> {
    match result {
        Ok(value) => Ok(crate::AtRevision::Done(value)),
        Err(StorageError::RouteRevisionStale(_)) => Ok(crate::AtRevision::RouteMoved),
        Err(err) => Err(err),
    }
}
