//! Which embedding endpoint serves each Owner.

use async_trait::async_trait;

use super::{BoundEmbeddingClient, EmbeddingClient, EmbeddingSpace, UnsupportedEmbeddingWidth};

/// Where one Owner's memories are embedded.
///
/// A route is the host's answer for the Owner whose memories are written or
/// searched — never the caller's. The engine embeds that Owner's texts and
/// queries only through the route's clients, so a route naming no client
/// means no jobs, no vectors and lexical-only search for the Owner.
///
/// A route has up to two clients. New memories queue work for both through
/// [`Self::write_spaces`], without a provider request. Search uses `current`
/// while `next` fills during a model move, until the host switches the route.
#[derive(Debug, Clone, Default)]
pub struct EmbeddingRoute {
    current: Option<BoundEmbeddingClient>,
    next: Option<BoundEmbeddingClient>,
    revision: Option<u64>,
}

/// The spaces a write queues embedding work for, the Owner whose route named
/// them and that route's revision, or a write whose schema declines a vector.
///
/// A routed value comes only from [`EmbeddingRoute::write_spaces`], which
/// binds the Owner the route was looked up for, and may name no space: a
/// route of [`EmbeddingRoute::none`] still carries its revision. Storage
/// admits a routed write only for that Owner, so spaces routed for one Owner
/// (an alias the write's permit resolved to another) never queue work for
/// another, and only while the Owner's durable minimum route revision admits
/// the revision ([`revision_meets_floor`]), checked under the Owner's route
/// revision lock in the write's own transaction, so a write admitted before
/// a model move's fence or purge cannot commit work for a space the move
/// retired, nor drop the vectors of a space the move enabled. A write admitted
/// above the minimum raises it to its revision in the same transaction, so a
/// purge routed below that revision refuses rather than delete what the
/// write committed. A declined write consulted no route and skips that
/// admission; an unrouted one takes the lock but no minimum, raise or job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteSpaces(WriteAdmission, CatchUp);

/// Whether a write whose route names no space owes its Owner a catch-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatchUp {
    Owed,
    /// The engine has no router, so no drain runs and no route ever names a
    /// space: a host that adds one re-embeds through its own switch.
    NoRouter,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WriteAdmission {
    Declined,
    Unrouted {
        owner: crate::OwnerId,
    },
    Routed {
        owner: crate::OwnerId,
        spaces: Vec<EmbeddingSpace>,
        revision: Option<u64>,
    },
}

impl WriteSpaces {
    /// No embedding work and no route admission: a schema that declines a
    /// vector.
    #[must_use]
    pub const fn declined() -> Self {
        Self(WriteAdmission::Declined, CatchUp::Owed)
    }

    /// No embedding work for `owner`, ingested through a route that
    /// [names nothing](EmbeddingRoute::names_nothing), whatever its minimum
    /// (`Proxiima.Embeddings.storedWithoutRoute`): the write still takes the
    /// Owner's route revision lock shared, in the order a routed write takes
    /// it, but checks no minimum and raises none. With a router, the drain's
    /// catch-up embeds it ([`Self::owes_catch_up`]).
    #[must_use]
    pub const fn unrouted(owner: crate::OwnerId) -> Self {
        Self(WriteAdmission::Unrouted { owner }, CatchUp::Owed)
    }

    /// `spaces` named by `owner`'s route read at `revision`, for storage
    /// fixtures.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub const fn new(
        owner: crate::OwnerId,
        spaces: Vec<EmbeddingSpace>,
        revision: Option<u64>,
    ) -> Self {
        Self(
            WriteAdmission::Routed {
                owner,
                spaces,
                revision,
            },
            CatchUp::Owed,
        )
    }

    /// The Owner whose route named the spaces; `None` for a declined write.
    #[must_use]
    pub const fn owner(&self) -> Option<&crate::OwnerId> {
        match &self.0 {
            WriteAdmission::Declined => None,
            WriteAdmission::Unrouted { owner } | WriteAdmission::Routed { owner, .. } => {
                Some(owner)
            }
        }
    }

    /// The spaces, `current` before `next`; none for a declined write.
    #[must_use]
    pub fn spaces(&self) -> &[EmbeddingSpace] {
        match &self.0 {
            WriteAdmission::Declined | WriteAdmission::Unrouted { .. } => &[],
            WriteAdmission::Routed { spaces, .. } => spaces,
        }
    }

    /// The revision of the route that named the spaces; `None` for a
    /// declined write or an unversioned route.
    #[must_use]
    pub const fn revision(&self) -> Option<u64> {
        match &self.0 {
            WriteAdmission::Declined | WriteAdmission::Unrouted { .. } => None,
            WriteAdmission::Routed { revision, .. } => *revision,
        }
    }

    /// Whether the write consulted no route, so storage skips its route
    /// revision admission.
    #[must_use]
    pub const fn is_declined(&self) -> bool {
        matches!(self.0, WriteAdmission::Declined)
    }

    /// Whether the write's route named nothing ([`Self::unrouted`]), so
    /// storage takes the route revision lock but admits no route.
    #[must_use]
    pub const fn is_unrouted(&self) -> bool {
        matches!(self.0, WriteAdmission::Unrouted { .. })
    }

    /// Whether the write queues no embedding work.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.spaces().is_empty()
    }

    /// The same admission for an engine without a router: storage records
    /// no catch-up for it.
    #[must_use]
    pub fn without_router(self) -> Self {
        Self(self.0, CatchUp::NoRouter)
    }

    /// Whether storage records a catch-up for the write's Owner in the
    /// write's transaction (`Proxiima.Embeddings.catchUpOwed`): its route
    /// named no space and the engine has a router to name one later.
    #[must_use]
    pub fn owes_catch_up(&self) -> bool {
        self.1 == CatchUp::Owed && self.owner().is_some() && self.is_empty()
    }
}

/// Whether a route read at `revision` may still write embedding state for
/// an Owner whose durable minimum route revision is `floor`: always without
/// a floor, at or above it otherwise, and never without a revision once a
/// floor exists.
#[must_use]
pub const fn revision_meets_floor(revision: Option<u64>, floor: Option<u64>) -> bool {
    match (revision, floor) {
        (_, None) => true,
        (Some(revision), Some(floor)) => revision >= floor,
        (None, Some(_)) => false,
    }
}

impl EmbeddingRoute {
    /// No embeddings for this Owner.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            current: None,
            next: None,
            revision: None,
        }
    }

    /// Embed and search this Owner's memories through `client`.
    #[must_use]
    pub const fn current(client: BoundEmbeddingClient) -> Self {
        Self {
            current: Some(client),
            next: None,
            revision: None,
        }
    }

    /// Search through `current` while every memory is also embedded in
    /// `next`'s space. `current: None` starts an Owner that had no
    /// embeddings on `next` without serving semantic search yet.
    ///
    /// # Errors
    ///
    /// [`EmbeddingRouteError`] when both clients embed the same space: that
    /// is no move.
    pub fn moving(
        current: Option<BoundEmbeddingClient>,
        next: BoundEmbeddingClient,
    ) -> Result<Self, EmbeddingRouteError> {
        if current
            .as_ref()
            .is_some_and(|current| current.space() == next.space())
        {
            return Err(EmbeddingRouteError::new(format!(
                "a move needs a new embedding space; both clients embed {}",
                next.space()
            )));
        }
        Ok(Self {
            current,
            next: Some(next),
            revision: None,
        })
    }

    /// Attach the monotonic route revision reported by an external route
    /// gateway so destructive maintenance (such as
    /// [`crate::Engine::purge_embedding_spaces_at_revision`]) can refuse to
    /// act on a lagging gateway replica.
    #[must_use]
    pub const fn with_revision(mut self, revision: u64) -> Self {
        self.revision = Some(revision);
        self
    }

    /// Whether the route names no client and carries no revision, as a
    /// revisioned router answers while its provider is off: a memory ingested
    /// through it is stored with no embedding work
    /// (`Proxiima.Embeddings.storedWithoutRoute`).
    #[must_use]
    pub const fn names_nothing(&self) -> bool {
        self.current.is_none() && self.next.is_none() && self.revision.is_none()
    }

    /// The route revision supplied by the router, if the router versions its
    /// answers.
    #[must_use]
    pub const fn revision(&self) -> Option<u64> {
        self.revision
    }

    /// The current client used by durable work and search queries.
    /// `Proxiima.Embeddings.searchSpace`.
    #[must_use]
    pub const fn current_client(&self) -> Option<&BoundEmbeddingClient> {
        self.current.as_ref()
    }

    /// The client this Owner is moving to, if a move is under way.
    #[must_use]
    pub const fn next_client(&self) -> Option<&BoundEmbeddingClient> {
        self.next.as_ref()
    }

    /// Spaces a new memory of this Owner is queued for: `current`, then
    /// `next`. `Proxiima.Embeddings.writeSpaces`.
    #[must_use]
    pub fn spaces(&self) -> Vec<EmbeddingSpace> {
        self.clients()
            .map(|client| client.space().clone())
            .collect()
    }

    /// [`Self::spaces`] for a write of `owner`, the Owner this route was
    /// looked up for, with the revision the route was read at.
    #[must_use]
    pub fn write_spaces(&self, owner: crate::OwnerId) -> WriteSpaces {
        WriteSpaces(
            WriteAdmission::Routed {
                owner,
                spaces: self.spaces(),
                revision: self.revision,
            },
            CatchUp::Owed,
        )
    }

    /// The client that embeds `space` for this owner, or `None` when the
    /// route does not currently name it.
    #[must_use]
    pub fn client_for(&self, space: &EmbeddingSpace) -> Option<&BoundEmbeddingClient> {
        self.clients().find(|client| client.space() == space)
    }

    fn clients(&self) -> impl Iterator<Item = &BoundEmbeddingClient> {
        self.current.iter().chain(self.next.iter())
    }

    /// Wrap clients without allowing the wrapper to change their bindings.
    pub(crate) fn wrap_clients(
        self,
        mut wrap: impl FnMut(
            &BoundEmbeddingClient,
            std::sync::Arc<dyn EmbeddingClient>,
        ) -> std::sync::Arc<dyn EmbeddingClient>,
    ) -> Self {
        Self {
            current: self.current.map(|bound| bound.wrapped(&mut wrap)),
            next: self.next.map(|bound| bound.wrapped(wrap)),
            revision: self.revision,
        }
    }
}

/// A route the host cannot resolve for an Owner.
///
/// Resolve provider credentials inside the client's `embed`. Its typed
/// [`super::LlmError`] decides whether the drain retries a transient failure
/// or pauses a configuration fault until the host supplies a new client binding.
/// The engine never falls back to another Owner's client or a default; it
/// refuses the write, releases the Owner's jobs, or drops its semantic arm.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct EmbeddingRouteError {
    message: String,
    stale: Option<StaleRouteRevision>,
}

/// A route answer below the revision a router already saw for the Owner: a
/// gateway replica lagging a move, which a later lookup outgrows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleRouteRevision {
    /// The revision the gateway answered.
    pub received: u64,
    /// The revision the router saw for the Owner before.
    pub required: u64,
}

impl EmbeddingRouteError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stale: None,
        }
    }

    /// The router refused `owner`'s answer at revision `received` because
    /// it already saw revision `required` for the Owner.
    #[must_use]
    pub fn stale_revision(owner: &crate::OwnerId, received: u64, required: u64) -> Self {
        Self {
            message: format!(
                "embedding route for {owner}: the gateway answered revision {received} after \
                 revision {required}"
            ),
            stale: Some(StaleRouteRevision { received, required }),
        }
    }

    /// The revisions of a refused stale answer
    /// ([`Self::stale_revision`]); `None` for any other refusal.
    #[must_use]
    pub const fn stale(&self) -> Option<StaleRouteRevision> {
        self.stale
    }
}

/// Host-invoked maintenance reports a route it cannot resolve as an
/// internal storage failure; nothing was read or written. A stale answer is
/// [`StorageError::RouteRevisionStale`](crate::storage::StorageError::RouteRevisionStale),
/// the retryable refusal of a route a move left behind.
impl From<EmbeddingRouteError> for crate::storage::StorageError {
    fn from(err: EmbeddingRouteError) -> Self {
        if err.stale.is_some() {
            Self::RouteRevisionStale(format!("embedding route: {err}"))
        } else {
            Self::Internal(format!("embedding route: {err}"))
        }
    }
}

impl From<UnsupportedEmbeddingWidth> for EmbeddingRouteError {
    fn from(err: UnsupportedEmbeddingWidth) -> Self {
        Self::new(err.to_string())
    }
}

/// Host policy: which embedding endpoint serves each Owner.
///
/// Called for the Owner of the data on every write, drain batch and search,
/// so it must be a cheap lookup of host configuration.
#[async_trait]
pub trait EmbeddingRouter: Send + Sync + std::fmt::Debug {
    /// The route for memories `owner` owns.
    ///
    /// # Errors
    ///
    /// [`EmbeddingRouteError`] when the host cannot say, for this Owner.
    async fn route(&self, owner: &crate::OwnerId) -> Result<EmbeddingRoute, EmbeddingRouteError>;

    /// Authoritative route lookup for `owner`, bypassing any local positive
    /// cache entry.
    ///
    /// Called before single-owner maintenance (`reconcile_embeddings_for_owner`,
    /// `embedding_coverage`, `purge_embedding_spaces_at_revision`) and before
    /// deferring a claimed embedding job whose space is absent from a cached
    /// route, so a stale replica cache observes newly added spaces promptly.
    /// Uncached routers inherit the default implementation delegating to
    /// [`Self::route`].
    ///
    /// # Errors
    ///
    /// [`EmbeddingRouteError`] when the authoritative source cannot confirm
    /// the Owner's route.
    async fn route_fresh(
        &self,
        owner: &crate::OwnerId,
    ) -> Result<EmbeddingRoute, EmbeddingRouteError> {
        self.route(owner).await
    }

    /// The route for `owner` whose revision `floor`, the Owner's durable
    /// minimum route revision, admits ([`revision_meets_floor`]): the
    /// [`Self::route`] answer, else one [`Self::route_fresh`] lookup.
    ///
    /// # Errors
    ///
    /// The router's [`EmbeddingRouteError`], or one naming both revisions
    /// when the fresh route still lags `floor`.
    async fn route_at_floor(
        &self,
        owner: &crate::OwnerId,
        floor: Option<u64>,
    ) -> Result<EmbeddingRoute, EmbeddingRouteError> {
        let route = self.route(owner).await?;
        if revision_meets_floor(route.revision(), floor) {
            return Ok(route);
        }
        let route = self.route_fresh(owner).await?;
        if revision_meets_floor(route.revision(), floor) {
            return Ok(route);
        }
        Err(EmbeddingRouteError::new(format!(
            "embedding route revision {:?} lags owner {owner}'s minimum route revision {floor:?}",
            route.revision()
        )))
    }
}

/// One client for every Owner: the single-endpoint host.
#[derive(Debug, Clone)]
pub struct SingleClientRouter {
    client: BoundEmbeddingClient,
}

impl SingleClientRouter {
    #[must_use]
    pub const fn new(client: BoundEmbeddingClient) -> Self {
        Self { client }
    }

    /// Route every Owner to `client`, bound to its space.
    ///
    /// # Errors
    ///
    /// [`UnsupportedEmbeddingWidth`] when no lane indexes the client's width.
    pub fn bind(
        client: std::sync::Arc<dyn EmbeddingClient>,
    ) -> Result<Self, UnsupportedEmbeddingWidth> {
        BoundEmbeddingClient::bind(client).map(Self::new)
    }

    #[must_use]
    pub const fn client(&self) -> &BoundEmbeddingClient {
        &self.client
    }
}

#[async_trait]
impl EmbeddingRouter for SingleClientRouter {
    async fn route(&self, _owner: &crate::OwnerId) -> Result<EmbeddingRoute, EmbeddingRouteError> {
        Ok(EmbeddingRoute::current(self.client.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::LlmError;
    use super::EmbeddingClient;
    use async_trait::async_trait;

    #[derive(Debug)]
    struct Named(&'static str, usize);

    #[async_trait]
    impl EmbeddingClient for Named {
        async fn embed(&self, _text: &str) -> Result<Vec<f32>, LlmError> {
            Ok(vec![0.0; self.1])
        }

        fn model_id(&self) -> &str {
            self.0
        }

        fn dim(&self) -> usize {
            self.1
        }
    }

    fn named(model: &'static str, dim: usize) -> super::BoundEmbeddingClient {
        super::BoundEmbeddingClient::bind(std::sync::Arc::new(Named(model, dim))).expect("a lane")
    }

    #[test]
    fn a_moving_route_writes_both_spaces_and_searches_current() {
        let old = named("old", 768);
        let new = named("new", 1024);
        let route = super::EmbeddingRoute::moving(Some(old.clone()), new.clone()).expect("a move");
        assert_eq!(route.spaces(), [old.space().clone(), new.space().clone()]);
        assert!(route.current_client().is_some_and(|c| c.same_client(&old)));
        assert!(route.next_client().is_some_and(|c| c.same_client(&new)));
        assert!(
            route
                .client_for(new.space())
                .is_some_and(|c| c.same_client(&new))
        );
        assert!(
            route
                .client_for(old.space())
                .is_some_and(|c| c.same_client(&old))
        );

        let first = super::EmbeddingRoute::moving(None, new.clone()).expect("a first route");
        assert!(first.current_client().is_none(), "nothing to search yet");
        assert_eq!(first.spaces(), [new.space().clone()]);
    }

    #[test]
    fn route_matches_ledger_vectors() {
        let current = named("current", 768);
        let next = named("next", 1024);
        let route_for = |state: &str| match state {
            "absent" => super::EmbeddingRoute::none(),
            "current" => super::EmbeddingRoute::current(current.clone()),
            "nextOnly" => super::EmbeddingRoute::moving(None, next.clone()).expect("next"),
            "moving" => {
                super::EmbeddingRoute::moving(Some(current.clone()), next.clone()).expect("moving")
            }
            other => panic!("unknown route state {other}"),
        };
        let space_for = |position: &str| match position {
            "current" => current.space(),
            "next" => next.space(),
            other => panic!("unknown space {other}"),
        };
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
                .expect("parse ledger vectors");
        for row in vectors["Proxiima.Embeddings.writeSpaces"]
            .as_array()
            .expect("write space vectors")
        {
            let route = route_for(row["in"][0].as_str().expect("route"));
            let expected: Vec<_> = row["out"]
                .as_array()
                .expect("ordered spaces")
                .iter()
                .map(|item| space_for(item.as_str().expect("space")).clone())
                .collect();
            assert_eq!(route.spaces(), expected);
        }
        for row in vectors["Proxiima.Embeddings.searchSpace"]
            .as_array()
            .expect("search space vectors")
        {
            let route = route_for(row["in"][0].as_str().expect("route"));
            assert_eq!(
                route
                    .current_client()
                    .map(super::BoundEmbeddingClient::space),
                row["out"].as_str().map(space_for)
            );
        }
    }

    #[test]
    fn a_move_needs_a_new_space() {
        // Same model at a new width is a move; the same space twice is not.
        let rewidth = super::EmbeddingRoute::moving(Some(named("m", 1024)), named("m", 768));
        assert!(rewidth.is_ok());
        let err = super::EmbeddingRoute::moving(Some(named("m", 1024)), named("m", 1024))
            .expect_err("no move");
        assert!(err.to_string().contains("new embedding space"), "{err}");
    }
}
