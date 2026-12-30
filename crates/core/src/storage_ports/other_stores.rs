//! Read access to other stores, addressed by the number carried in each memory UUID.
//!
//! A host wires one [`OtherStores`] port through `RuntimeBuilder::other_stores`;
//! tools find it as [`OtherStoresService`] in the request's service bag.
//! Display names describe stores; routing and durable origins use their numbers.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::{self, StreamExt};
use schemars::JsonSchema;
use serde::Serialize;
use uuid::Uuid;

use crate::catalog::core_tools::memory_spaces::ResolvedMemorySpace;
use crate::catalog::core_tools::recall::RecallOutput;
use crate::catalog::core_tools::turn::{Turn, TurnCopy};
use crate::verbs::query::{
    EntityKind, SearchMode, SearchOrder, SearchTimeBasis, SupersessionStatus, TagMatch,
};
use crate::{AuthzContext, EdgeKind, NextTurn, OwnerId, SchemaVersion, WriterAttribution};

/// How long a search waits for one other store before reporting it as
/// unanswered.
pub const DEFAULT_REMOTE_TIMEOUT: Duration =
    Duration::from_secs(crate::ledger!(Proxiima.Query.remoteTimeoutSeconds));

/// Maximum time one tool call may spend reading other-store origins.
pub const DEFAULT_REMOTE_BATCH_DEADLINE: Duration =
    Duration::from_secs(crate::ledger!(Proxiima.Query.remoteBatchDeadlineSeconds));

/// Maximum number of origin reads in flight for one other store per call.
pub const MAX_REMOTE_READS_PER_STORE: usize = crate::ledger!(Proxiima.Query.maxRemoteReadsPerStore);

/// Maximum distinct foreign origins read for one lineage page; remaining
/// origins render unavailable with an explicit reason.
pub const MAX_LINEAGE_REMOTE_ORIGINS: usize = crate::ledger!(Proxiima.Edges.maxRemoteLeaves);

/// Reciprocal-rank-fusion constant used to merge store result lists.
pub const STORE_RRF_K: f32 = {
    let value: u8 = crate::ledger!(Proxiima.Search.rankOffset);
    value as f32
};

/// Who is asking: the store decides what this caller may see.
#[derive(Debug, Clone, Copy)]
pub struct StoreCaller<'a> {
    pub owner: OwnerId,
    pub authz: &'a AuthzContext,
}

/// One store the caller may read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreInfo {
    pub number: u16,
    pub name: String,
    pub description: String,
    /// Schema ids the store holds; a search filtered to a `schema_id`
    /// exactly one store declares goes to that store only.
    pub schema_ids: Vec<String>,
}

/// A checked inventory of remote stores for one local store.
///
/// Remote numbers are unique and exclude this store's number. Routing and
/// schema rendering share this inventory without choosing a local number again.
///
/// ```compile_fail
/// use proxiima_core::storage_ports::other_stores::StoreInventory;
/// StoreInventory { local_number: 0, remotes: Vec::new() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreInventory {
    local_number: u16,
    remotes: Vec<StoreInfo>,
}

impl StoreInventory {
    /// Check an inventory where it enters from an other-stores port.
    ///
    /// # Errors
    ///
    /// Refuses a local number or a repeated remote number.
    pub fn new(local_number: u16, remotes: Vec<StoreInfo>) -> Result<Self, OtherStoresError> {
        // `Proxiima.Query.acceptsInventory`.
        let mut numbers = std::collections::HashSet::with_capacity(remotes.len());
        for info in &remotes {
            if info.number == local_number {
                return Err(OtherStoresError::LocalStoreInInventory(info.number));
            }
            if !numbers.insert(info.number) {
                return Err(OtherStoresError::DuplicateStoreInInventory(info.number));
            }
        }
        Ok(Self {
            local_number,
            remotes,
        })
    }

    pub(crate) const fn empty(local_number: u16) -> Self {
        Self {
            local_number,
            remotes: Vec::new(),
        }
    }

    #[must_use]
    pub const fn local_number(&self) -> u16 {
        self.local_number
    }

    #[must_use]
    pub fn remotes(&self) -> &[StoreInfo] {
        &self.remotes
    }
}

/// The search a remote store is asked to run.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteSearch {
    /// Optional query; `None` requests a recency listing.
    pub query: Option<String>,
    /// The spaces the search asked, as the caller's read gate resolved them:
    /// one entry per distinct Owner, `current` when none were named.
    pub spaces: Vec<ResolvedMemorySpace>,
    pub limit: u32,
    pub kind: Option<EntityKind>,
    pub schema_id: Option<String>,
    /// Schema ids excluded before paging.
    pub exclude_schema_ids: Vec<String>,
    pub tags: Vec<String>,
    pub tag_match: TagMatch,
    /// Requested mode; each store resolves its own embedding availability.
    pub mode: SearchMode,
    /// The clock of the window and of recency order, which
    /// [`Self::time_of`] reads.
    pub time_basis: SearchTimeBasis,
    /// The first and the last instant of the window, both inside.
    pub since: Option<time::OffsetDateTime>,
    pub until: Option<time::OffsetDateTime>,
    pub order: SearchOrder,
    pub supersession: SupersessionStatus,
    pub min_score: Option<f32>,
    pub semantic_weight: Option<f32>,
    /// Return each hit's body when requested.
    pub include_body: bool,
    /// Effective cap for requested bodies in Unicode scalar values (Rust
    /// `char`s), resolved by core.
    pub body_max_chars: usize,
    /// Which one-hop edges touching this store's hits to return.
    pub neighbor_edges: crate::NeighborEdges,
}

impl RemoteSearch {
    /// The time the window and the order of recency read of a memory, with
    /// its `turn` where it is one. `None` for a turn that no window holds and
    /// that stands after every other hit: a query on the observed clock asks
    /// for the time said, and nobody sent one
    /// (`Proxiima.Search.windowHoldsTurn`,
    /// `Proxiima.Search.standsAfterDatedTurns`).
    #[must_use]
    pub fn time_of(
        &self,
        turn: Option<&Turn>,
        occurred_at: Option<time::OffsetDateTime>,
        created_at: time::OffsetDateTime,
    ) -> Option<time::OffsetDateTime> {
        match (self.time_basis, turn) {
            (SearchTimeBasis::Observed, Some(turn)) if self.query.is_some() => turn.said_at,
            (clock, _) => Some(clock.time_of(occurred_at, created_at)),
        }
    }
}

/// The question a recall asks another store: the arguments of its own
/// `core_recall`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRecall {
    pub query: String,
    /// The query in other words. A server whose `core_recall` does not take it
    /// is asked without.
    pub other_words: Option<String>,
    pub kind: Option<EntityKind>,
    pub limit: u32,
}

/// One store's answer, including lexical fallback even when it found no hits.
///
/// The fallback fact is required for an empty answer too.
///
/// ```compile_fail,E0063
/// use proxiima_core::storage_ports::other_stores::RemoteSearchResult;
/// let _ = RemoteSearchResult { hits: Vec::new(), neighbor_edges: Vec::new() };
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteSearchResult {
    pub hits: Vec<RemoteHit>,
    /// One-hop edges, each touching one of `hits` or a copy it names; empty
    /// unless requested.
    pub neighbor_edges: Vec<RemoteEdge>,
    pub degraded_to_lexical: bool,
}

/// A requested remote body, with whether the store truncated its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteBody {
    pub text: String,
    pub truncated: bool,
}

/// One remote search hit, in the requested order within its store.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteHit {
    pub handle: Uuid,
    /// The series the version belongs to; the same on every version of it.
    pub series: Uuid,
    /// Whether this version is the head of its series as the issuing store
    /// shows it to the caller.
    pub is_current: bool,
    /// The memory's owner in the issuing store, independent of its writer.
    pub owner: OwnerId,
    pub writer: WriterAttribution,
    pub kind: EntityKind,
    pub schema_id: String,
    pub snippet: String,
    /// Present only when the search requested a body.
    pub body: Option<RemoteBody>,
    pub created_at: time::OffsetDateTime,
    pub tags: Vec<String>,
    /// The object the hit cites, when it is a Fact that cites one.
    pub citation: Option<crate::verbs::query::FactCitationReadback>,
    pub title: Option<String>,
    /// When the observation occurred, as [`RemoteMemory::occurred_at`].
    pub occurred_at: Option<time::OffsetDateTime>,
    /// Who said a conversation turn, where, with which tool and when. A hit
    /// of schema `core/utterance-v1` without it is left out of the answer and
    /// its store reported as unanswered.
    pub turn: Option<Turn>,
    /// The first line of the turn after this one, as
    /// `Proxiima.Search.showsNextTurn` allows; `None` when no turn follows.
    pub next_turn: Option<NextTurn>,
    /// The other turns that store this turn's message, as the store joined
    /// them.
    pub copies: Vec<TurnCopy>,
}

impl RemoteHit {
    /// A Fact of its own one-version series, for tests that need a valid hit
    /// and name only the fields they care about.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn fixture(handle: Uuid) -> Self {
        let memory = RemoteMemory::fixture(handle);
        Self {
            handle,
            series: memory.series,
            is_current: true,
            owner: memory.owner,
            writer: memory.writer,
            kind: memory.kind,
            schema_id: memory.schema_id,
            snippet: memory.body,
            body: None,
            created_at: memory.created_at,
            tags: memory.tags,
            citation: None,
            title: memory.title,
            occurred_at: memory.occurred_at,
            turn: None,
            next_turn: None,
            copies: Vec::new(),
        }
    }
}

/// One remote memory, as read.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteMemory {
    /// The version this is: the requested one for an exact read, the series
    /// head for a head read.
    pub handle: Uuid,
    /// The series the version belongs to; the same on every version of it.
    pub series: Uuid,
    /// The memory's owner in the issuing store, independent of its writer.
    pub owner: OwnerId,
    pub writer: WriterAttribution,
    pub kind: EntityKind,
    pub schema_id: String,
    pub schema_version: SchemaVersion,
    /// The stored payload, independently of its display title and body.
    pub payload: serde_json::Value,
    pub title: Option<String>,
    pub body: String,
    pub created_at: time::OffsetDateTime,
    /// When the observation occurred: `Some` for every Fact, `None` for an
    /// Abstraction or Perspective. This is independent of the write time.
    pub occurred_at: Option<time::OffsetDateTime>,
    pub tags: Vec<String>,
}

impl RemoteMemory {
    /// A readable Fact of its own one-version series, for tests that need a
    /// valid value and name only the fields they care about.
    #[cfg(any(test, feature = "testkit"))]
    #[must_use]
    pub fn fixture(handle: Uuid) -> Self {
        Self {
            handle,
            series: handle,
            owner: OwnerId::new(Uuid::from_u128(2)),
            writer: WriterAttribution {
                by: Uuid::from_u128(3),
                via: None,
            },
            kind: EntityKind::Fact,
            schema_id: "test/fact-v1".into(),
            schema_version: SchemaVersion::new(1),
            payload: serde_json::json!({"observation": {"count": 7, "unit": "sample"}}),
            title: None,
            body: String::new(),
            created_at: time::OffsetDateTime::UNIX_EPOCH,
            occurred_at: Some(time::OffsetDateTime::UNIX_EPOCH - time::Duration::days(1)),
            tags: Vec::new(),
        }
    }
}

/// A memory of another store that this caller read through the port: what
/// a derived memory may name in another store
/// (`DerivedMemory::external_origins`). Only [`OtherStoresService`] makes
/// one, so every such name was readable by its caller when the write was
/// prepared, and its layer is the one the store reported.
///
/// ```compile_fail
/// use proxiima_core::storage_ports::other_stores::ReadOrigin;
/// fn forge(handle: uuid::Uuid) -> ReadOrigin {
///     ReadOrigin { handle, kind: proxiima_core::verbs::query::EntityKind::Fact }
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadOrigin {
    handle: Uuid,
    kind: EntityKind,
    /// The store reported a `core/goal-change-v1` Fact.
    goal_change: bool,
}

impl ReadOrigin {
    fn read(handle: Uuid, memory: &RemoteMemory) -> Self {
        Self {
            handle,
            kind: memory.kind,
            goal_change: memory.schema_id
                == <crate::memory::payloads::GoalChangeV1 as crate::FactPayload>::SCHEMA_ID,
        }
    }

    #[must_use]
    pub const fn handle(&self) -> Uuid {
        self.handle
    }

    /// The handle a write may declare as a pin in `field`. A goal-change
    /// Fact is no pin target (`Proxiima.Goals.changeFactRead`).
    ///
    /// # Errors
    ///
    /// `invalid_argument` on `field` for a goal-change Fact.
    pub fn pin_target(&self, field: &str) -> Result<Uuid, crate::error::ProtocolError> {
        if self.goal_change {
            return Err(crate::error::ProtocolError::invalid_argument(
                field,
                format!(
                    "{} is a goal-change Fact, which is no pin target",
                    self.handle
                ),
            ));
        }
        Ok(self.handle)
    }

    /// Whether a write keeps it as a certified read: a goal-change Fact is
    /// left out (`Proxiima.Goals.changeFactRead`).
    #[must_use]
    pub const fn kept_as_read(&self) -> bool {
        !self.goal_change
    }

    /// The layer the store reported for it.
    #[must_use]
    pub const fn kind(&self) -> EntityKind {
        self.kind
    }

    /// A read this crate's unit tests stand in for, without a port.
    #[cfg(test)]
    pub(crate) const fn for_tests(handle: Uuid, kind: EntityKind) -> Self {
        Self {
            handle,
            kind,
            goal_change: false,
        }
    }

    /// A read of another store's goal-change Fact, for this crate's unit tests.
    #[cfg(test)]
    pub(crate) const fn goal_change_for_tests(handle: Uuid) -> Self {
        Self {
            handle,
            kind: EntityKind::Fact,
            goal_change: true,
        }
    }
}

/// The outcome of reading one remote handle.
#[derive(Debug, Clone, PartialEq)]
pub enum RemoteRead {
    Found(Box<RemoteMemory>),
    /// Unknown to the store, or not readable by this caller; the two are
    /// deliberately indistinguishable, as for a local handle.
    NotFound,
    /// The memory existed and was erased.
    Erased,
}

/// A bounded read result that carries the authenticated origin witness.
#[derive(Debug, Clone, PartialEq)]
pub enum RemoteOriginRead {
    Found(ReadOrigin, Box<RemoteMemory>),
    NotFound,
    Erased,
}

/// The owning store's answer to a graph read about one of its memories,
/// admitted as the caller exactly as [`OtherStores::read`] admits the memory.
#[derive(Debug, Clone, PartialEq)]
pub enum RemoteGraphRead<T> {
    Found(T),
    /// Unknown to the store, or not readable by this caller; as
    /// [`RemoteRead::NotFound`].
    NotFound,
    /// The memory existed and was erased.
    Erased,
}

/// The target of an edge as the owning store projects it to the caller:
/// a target the caller may not read crosses only as its sentinel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteEdgeTarget {
    Visible(Uuid),
    Redacted,
    Forgotten,
    Erased,
}

/// One edge touching a remote memory, as the owning store admits it to
/// the caller for a search or a read with `neighbor_edges`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteEdge {
    pub source: Uuid,
    pub target: RemoteEdgeTarget,
    pub kind: EdgeKind,
}

impl RemoteEdge {
    /// One hop from `memory`: either end is the memory itself.
    pub(crate) fn touches(&self, memory: Uuid) -> bool {
        self.source == memory || self.target == RemoteEdgeTarget::Visible(memory)
    }
}

/// One ancestors page the owning store is asked for, with the limits the
/// local walk applies. `cursor` is the owning store's own `next_cursor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAncestorsPage {
    pub depth: u8,
    pub limit: u32,
    pub edges: crate::EdgeScope,
    pub cursor: Option<String>,
}

/// One ancestors page from a start in the owning store, as its
/// `core_walk_memory_lineage` answers the caller.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteAncestors {
    pub nodes: Vec<RemoteLineageNode>,
    pub edges: Vec<RemoteLineageEdge>,
    /// The owning store's cursor for the next page; `None` on the last page.
    pub next_cursor: Option<String>,
}

/// `status` of a walk node that is not rendered from a read. The walk never
/// fails on such a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    /// The other store erased the memory.
    Erased,
    /// An other-store memory that could not be read; see
    /// [`UnavailableReason`].
    Unavailable,
    /// A local memory the caller could read but which is forgotten.
    Forgotten,
}

/// Why an `unavailable` other-store memory was not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, JsonSchema)]
pub enum UnavailableReason {
    /// The store answered that the caller cannot read it, or there is no
    /// such store.
    #[serde(rename = "not readable")]
    NotReadable,
    /// The store failed; retry later.
    #[serde(rename = "store unavailable")]
    StoreUnavailable,
    /// The call-wide deadline passed before the store answered.
    #[serde(rename = "deadline exceeded")]
    DeadlineExceeded,
    /// The page cap on other-store reads was reached.
    #[serde(rename = "origin limit exceeded")]
    OriginLimitExceeded,
}

/// One node of a remote ancestors page.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteLineageNode {
    /// The memory, as the store names it to the caller: an erased or unread
    /// memory of a further store crosses as its sentinel.
    pub memory: RemoteEdgeTarget,
    /// The memory's owner; `None` on a node the store could not read.
    pub owner: Option<OwnerId>,
    pub kind: String,
    pub schema_id: String,
    pub snippet: String,
    pub distance: u8,
    pub status: Option<NodeStatus>,
    pub unavailable_reason: Option<UnavailableReason>,
}

/// One edge of a remote ancestors page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteLineageEdge {
    pub source: Uuid,
    pub target: RemoteEdgeTarget,
    pub kind: EdgeKind,
    pub distance: u8,
    /// Why a `Redacted` target was not read, as its `unavailable` node says; `None` for every
    /// other edge and for a target its store refused the caller.
    pub unavailable_reason: Option<UnavailableReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OtherStoresError {
    #[error("unknown store '{0}'")]
    UnknownStore(u16),
    #[error("other-store inventory includes local store '{0}'")]
    LocalStoreInInventory(u16),
    #[error("other-store inventory repeats store '{0}'")]
    DuplicateStoreInInventory(u16),
    #[error("store returned memory {returned} for requested memory {requested}")]
    MismatchedMemory { requested: Uuid, returned: Uuid },
    #[error(
        "store returned edge kind '{}' outside requested edge scope '{}'",
        returned.as_str(),
        requested.as_str()
    )]
    UnexpectedEdgeKind {
        requested: crate::EdgeScope,
        returned: EdgeKind,
    },
    #[error("store unavailable: {0}")]
    Unavailable(String),
    #[error("store cannot honor search: {0}")]
    UnsupportedSearch(String),
    #[error("origin batch deadline exceeded")]
    DeadlineExceeded,
}

/// Which version of a memory's series one read returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadAt {
    /// The version as written: the one the id names.
    Version,
    /// The newest version of the series the id names, as far as this caller
    /// may read it.
    SeriesHead,
}

/// Read access to memory stores beside this one.
pub trait OtherStores: Send + Sync {
    /// The stores `caller` may read.
    fn stores<'a>(
        &'a self,
        caller: StoreCaller<'a>,
    ) -> BoxFuture<'a, Result<Vec<StoreInfo>, OtherStoresError>>;

    /// Search one store as `caller`, in the requested order. Every supplied
    /// filter, score and output option, including an optional `query`,
    /// `exclude_schema_ids`, `include_body`, `body_max_chars` and
    /// `neighbor_edges`, must be honored or refused with
    /// [`OtherStoresError::UnsupportedSearch`]; never retry a weaker request.
    ///
    /// Every question with a query that names no schema also excludes the
    /// schema of the conversation turns, and a second question asks for that
    /// schema alone. An adapter passes the exclusion on, and returns `turn`
    /// and `copies` of each turn as the store answers them.
    fn search<'a>(
        &'a self,
        caller: StoreCaller<'a>,
        store: u16,
        args: &'a RemoteSearch,
    ) -> BoxFuture<'a, Result<RemoteSearchResult, OtherStoresError>>;

    /// What `store`'s own `core_recall` answers `caller`, so that the question
    /// is embedded there, by the route of each space, and finds the Goals and
    /// the related memories a recall there finds. An adapter asks for that store
    /// alone (`stores: [store]`): two stores that can read each other would
    /// otherwise ask in a circle. A server that knows no such argument asks no
    /// other store. A port that cannot serve the recall refuses it as
    /// [`OtherStoresError::Unavailable`], never with an empty answer.
    fn recall<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        _store: u16,
        _asked: &'a RemoteRecall,
    ) -> BoxFuture<'a, Result<RecallOutput, OtherStoresError>> {
        Box::pin(async { Err(OtherStoresError::Unavailable("recall not served".into())) })
    }

    /// Read one memory of one store as `caller`: the version `id` names, or
    /// the head of its series. [`RemoteMemory::handle`] says which version
    /// came back, and [`RemoteMemory::series`] its series.
    fn read<'a>(
        &'a self,
        caller: StoreCaller<'a>,
        id: Uuid,
        at: ReadAt,
    ) -> BoxFuture<'a, Result<RemoteRead, OtherStoresError>>;

    /// The one-hop edges of the memory `id` names, in both directions, as
    /// its store admits them to `caller`: an edge the caller may not read
    /// never crosses. A port that cannot serve the read refuses it as
    /// [`OtherStoresError::Unavailable`], never with an empty list.
    fn neighbor_edges<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        _id: Uuid,
        _scope: crate::EdgeScope,
    ) -> BoxFuture<'a, Result<RemoteGraphRead<Vec<RemoteEdge>>, OtherStoresError>> {
        Box::pin(async {
            Err(OtherStoresError::Unavailable(
                "neighbor edges not served".into(),
            ))
        })
    }

    /// One ancestors page of the lineage walk from the memory `id` names, as
    /// its store admits it to `caller`. A port that cannot serve the read
    /// refuses it as [`OtherStoresError::Unavailable`], never with an empty
    /// page.
    fn ancestors<'a>(
        &'a self,
        _caller: StoreCaller<'a>,
        _id: Uuid,
        _page: &'a RemoteAncestorsPage,
    ) -> BoxFuture<'a, Result<RemoteGraphRead<RemoteAncestors>, OtherStoresError>> {
        Box::pin(async { Err(OtherStoresError::Unavailable("ancestors not served".into())) })
    }
}

/// The wired port plus its per-store time bound, as tools find it in the
/// service bag.
#[derive(Clone)]
pub struct OtherStoresService {
    port: Arc<dyn OtherStores>,
    timeout: Duration,
}

impl fmt::Debug for OtherStoresService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OtherStoresService")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl OtherStoresService {
    #[must_use]
    pub fn new(port: Arc<dyn OtherStores>) -> Self {
        Self {
            port,
            timeout: DEFAULT_REMOTE_TIMEOUT,
        }
    }

    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    #[must_use]
    pub fn port(&self) -> &dyn OtherStores {
        self.port.as_ref()
    }

    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Read and check the remote-store inventory under the time bound.
    /// `None` means the list did not answer: it failed or timed out, which
    /// says nothing about which stores exist. An answered inventory is
    /// validated before either routing or schema rendering can use it.
    ///
    /// # Errors
    ///
    /// Refuses an answered inventory containing the local number or duplicates.
    pub async fn stores_bounded(
        &self,
        caller: StoreCaller<'_>,
        local_number: u16,
    ) -> Result<Option<StoreInventory>, OtherStoresError> {
        let Ok(Ok(stores)) = tokio::time::timeout(self.timeout, self.port.stores(caller)).await
        else {
            return Ok(None);
        };
        StoreInventory::new(local_number, stores).map(Some)
    }

    /// Read one handle under the time bound; a timeout is
    /// [`OtherStoresError::Unavailable`]. An exact read must answer with the
    /// version asked for; a head read with a version of the asked store.
    ///
    /// # Errors
    ///
    /// Returns the port's error, or `Unavailable` past the bound.
    pub async fn read_bounded(
        &self,
        caller: StoreCaller<'_>,
        id: Uuid,
        at: ReadAt,
    ) -> Result<RemoteRead, OtherStoresError> {
        let read = tokio::time::timeout(self.timeout, self.port.read(caller, id, at))
            .await
            .unwrap_or_else(|_| Err(OtherStoresError::Unavailable("timed out".into())))?;
        if let RemoteRead::Found(memory) = &read {
            // `Proxiima.Query.acceptsRemoteVersion`.
            let answers_the_question = match at {
                ReadAt::Version => memory.handle == id,
                ReadAt::SeriesHead => {
                    crate::memory_store_number(memory.handle) == crate::memory_store_number(id)
                }
            };
            if !answers_the_question {
                return Err(OtherStoresError::MismatchedMemory {
                    requested: id,
                    returned: memory.handle,
                });
            }
        }
        Ok(read)
    }

    /// The one-hop edges of a remote memory under the time bound. An edge
    /// that does not touch `id` is refused as an answer for another memory.
    ///
    /// # Errors
    ///
    /// Returns the port's error, `Unavailable` past the bound, or
    /// `MismatchedMemory` for an edge of another memory.
    pub async fn neighbor_edges_bounded(
        &self,
        caller: StoreCaller<'_>,
        id: Uuid,
        scope: crate::EdgeScope,
    ) -> Result<RemoteGraphRead<Vec<RemoteEdge>>, OtherStoresError> {
        let read = tokio::time::timeout(self.timeout, self.port.neighbor_edges(caller, id, scope))
            .await
            .unwrap_or_else(|_| Err(OtherStoresError::Unavailable("timed out".into())))?;
        if let RemoteGraphRead::Found(edges) = &read {
            if let Some(stray) = edges.iter().find(|edge| !edge.touches(id)) {
                return Err(OtherStoresError::MismatchedMemory {
                    requested: id,
                    returned: stray.source,
                });
            }
            if let Some(disallowed) = edges.iter().find(|edge| !scope.includes(edge.kind)) {
                return Err(OtherStoresError::UnexpectedEdgeKind {
                    requested: scope,
                    returned: disallowed.kind,
                });
            }
        }
        Ok(read)
    }

    /// One remote ancestors page under the time bound. The page must hold
    /// its start as the node at distance 0 and contain only edges admitted by
    /// `page.edges`.
    ///
    /// # Errors
    ///
    /// Returns the port's error, `Unavailable` past the bound, or
    /// `MismatchedMemory` for a page of another start.
    pub async fn ancestors_bounded(
        &self,
        caller: StoreCaller<'_>,
        id: Uuid,
        page: &RemoteAncestorsPage,
    ) -> Result<RemoteGraphRead<RemoteAncestors>, OtherStoresError> {
        let read = tokio::time::timeout(self.timeout, self.port.ancestors(caller, id, page))
            .await
            .unwrap_or_else(|_| Err(OtherStoresError::Unavailable("timed out".into())))?;
        if let RemoteGraphRead::Found(ancestors) = &read {
            let start = ancestors.nodes.iter().find(|node| node.distance == 0);
            if start.is_none_or(|start| start.memory != RemoteEdgeTarget::Visible(id)) {
                let returned = match start.map(|start| start.memory) {
                    Some(RemoteEdgeTarget::Visible(returned)) => returned,
                    Some(
                        RemoteEdgeTarget::Redacted
                        | RemoteEdgeTarget::Forgotten
                        | RemoteEdgeTarget::Erased,
                    )
                    | None => Uuid::nil(),
                };
                return Err(OtherStoresError::MismatchedMemory {
                    requested: id,
                    returned,
                });
            }
            if let Some(disallowed) = ancestors
                .edges
                .iter()
                .find(|edge| !page.edges.includes(edge.kind))
            {
                return Err(OtherStoresError::UnexpectedEdgeKind {
                    requested: page.edges,
                    returned: disallowed.kind,
                });
            }
        }
        Ok(read)
    }

    /// [`Self::read_bounded`], and for a memory the caller may read, the
    /// [`ReadOrigin`] that lets a derived memory name it. `None` for a handle
    /// the store does not know, will not show this caller, or erased.
    ///
    /// # Errors
    ///
    /// As [`Self::read_bounded`].
    pub async fn read_origin(
        &self,
        caller: StoreCaller<'_>,
        id: Uuid,
    ) -> Result<Option<(ReadOrigin, RemoteMemory)>, OtherStoresError> {
        Ok(
            match self.read_bounded(caller, id, ReadAt::Version).await? {
                RemoteRead::Found(memory) => Some((ReadOrigin::read(id, &memory), *memory)),
                RemoteRead::NotFound | RemoteRead::Erased => None,
            },
        )
    }

    /// Read origins under one call-wide deadline and construct witnesses only
    /// for memories returned and UUID-checked by this service.
    pub async fn read_origins_bounded(
        &self,
        caller: StoreCaller<'_>,
        handles: &[Uuid],
    ) -> Vec<Result<RemoteOriginRead, OtherStoresError>> {
        let deadline = tokio::time::Instant::now() + DEFAULT_REMOTE_BATCH_DEADLINE;
        self.read_origins_until(caller, handles, deadline).await
    }

    /// [`Self::read_origins_bounded`] under a deadline the caller holds
    /// across several batches of one call.
    pub(crate) async fn read_origins_until(
        &self,
        caller: StoreCaller<'_>,
        handles: &[Uuid],
        deadline: tokio::time::Instant,
    ) -> Vec<Result<RemoteOriginRead, OtherStoresError>> {
        self.read_many_until(caller, handles, ReadAt::Version, deadline)
            .await
            .into_iter()
            .zip(handles)
            .map(|(result, handle)| {
                result.map(|read| match read {
                    RemoteRead::Found(memory) => {
                        RemoteOriginRead::Found(ReadOrigin::read(*handle, &memory), memory)
                    }
                    RemoteRead::NotFound => RemoteOriginRead::NotFound,
                    RemoteRead::Erased => RemoteOriginRead::Erased,
                })
            })
            .collect()
    }

    /// Read a batch of origins under one call-wide deadline. Reads for each
    /// store are limited to [`MAX_REMOTE_READS_PER_STORE`] in flight; each
    /// read retains [`Self::timeout`] as its individual bound.
    ///
    /// # Errors
    ///
    /// Returns [`OtherStoresError::DeadlineExceeded`] for reads that cannot
    /// start or finish before the call-wide deadline. Individual port errors
    /// remain attached to their corresponding result.
    pub async fn read_many_bounded(
        &self,
        caller: StoreCaller<'_>,
        handles: &[Uuid],
    ) -> Vec<Result<RemoteRead, OtherStoresError>> {
        self.read_many_at(caller, handles, ReadAt::Version).await
    }

    /// As [`Self::read_many_bounded`], selecting the requested version of
    /// each series. Only exact reads can supply origin witnesses.
    pub(crate) async fn read_many_at(
        &self,
        caller: StoreCaller<'_>,
        handles: &[Uuid],
        at: ReadAt,
    ) -> Vec<Result<RemoteRead, OtherStoresError>> {
        let deadline = tokio::time::Instant::now() + DEFAULT_REMOTE_BATCH_DEADLINE;
        self.read_many_until(caller, handles, at, deadline).await
    }

    async fn read_many_until(
        &self,
        caller: StoreCaller<'_>,
        handles: &[Uuid],
        at: ReadAt,
        deadline: tokio::time::Instant,
    ) -> Vec<Result<RemoteRead, OtherStoresError>> {
        let mut by_store: std::collections::BTreeMap<u16, Vec<(usize, Uuid)>> =
            std::collections::BTreeMap::new();
        for (index, handle) in handles.iter().copied().enumerate() {
            by_store
                .entry(crate::memory_store_number(handle))
                .or_default()
                .push((index, handle));
        }

        let groups = by_store.into_values().map(|entries| async move {
            stream::iter(entries)
                .map(|(index, handle)| async move {
                    let result = if tokio::time::Instant::now() >= deadline {
                        Err(OtherStoresError::DeadlineExceeded)
                    } else {
                        tokio::time::timeout_at(deadline, self.read_bounded(caller, handle, at))
                            .await
                            .unwrap_or(Err(OtherStoresError::DeadlineExceeded))
                    };
                    (index, result)
                })
                .buffer_unordered(MAX_REMOTE_READS_PER_STORE)
                .collect::<Vec<_>>()
                .await
        });
        let mut results = stream::iter(groups)
            .buffer_unordered(usize::MAX)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        results.sort_by_key(|(index, _)| *index);
        results.into_iter().map(|(_, result)| result).collect()
    }
}

/// Which stores one search goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreRoute {
    pub local: bool,
    pub remotes: Vec<u16>,
}

/// Pick the stores of one search.
///
/// - `requested` numbers stores explicitly; each must
///   be one the caller may read.
/// - Otherwise a `schema_id` declared by exactly one store — this one
///   counting as a store, by `local_declares` — routes there only.
/// - Otherwise this store and every readable store.
///
/// # Errors
///
/// Returns a message naming the first requested store that is not
/// readable. The tool refuses an empty `requested` before routing.
pub fn route_stores(
    requested: Option<&[u16]>,
    schema_id: Option<&str>,
    local_declares: impl Fn(&str) -> bool,
    inventory: &StoreInventory,
) -> Result<StoreRoute, String> {
    let local_number = inventory.local_number;
    let readable = &inventory.remotes;
    if let Some(requested) = requested {
        let mut route = StoreRoute {
            local: false,
            remotes: Vec::new(),
        };
        for number in requested {
            if *number == local_number {
                route.local = true;
                continue;
            }
            let info = readable
                .iter()
                .find(|info| info.number == *number)
                .ok_or_else(|| format!("unknown store '{number}'"))?;
            if !route.remotes.contains(&info.number) {
                route.remotes.push(info.number);
            }
        }
        return Ok(route);
    }
    // `Proxiima.Query.implicitRoute`.
    if let Some(schema_id) = schema_id {
        let mut declaring = readable
            .iter()
            .filter(|info| info.schema_ids.iter().any(|id| id == schema_id));
        match (
            local_declares(schema_id),
            declaring.next(),
            declaring.next(),
        ) {
            (true, None, _) => {
                return Ok(StoreRoute {
                    local: true,
                    remotes: Vec::new(),
                });
            }
            (false, Some(only), None) => {
                return Ok(StoreRoute {
                    local: false,
                    remotes: vec![only.number],
                });
            }
            _ => {}
        }
    }
    Ok(StoreRoute {
        local: true,
        remotes: readable.iter().map(|info| info.number).collect(),
    })
}

/// Reciprocal-rank fusion of ranked lists, `k` = [`STORE_RRF_K`]. Items are
/// never deduplicated across lists: two stores never share a memory. Ties
/// keep list order, then rank.
#[must_use]
pub fn rrf_merge<T>(lists: Vec<Vec<T>>) -> Vec<(T, f32)> {
    let mut scored: Vec<(usize, usize, T, f32)> = Vec::new();
    for (list_index, list) in lists.into_iter().enumerate() {
        for (rank, item) in list.into_iter().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let score = 1.0 / (STORE_RRF_K + rank as f32 + 1.0);
            scored.push((list_index, rank, item, score));
        }
    }
    scored.sort_by(|a, b| compare_store_hits(b.3.total_cmp(&a.3), a.0.cmp(&b.0), a.1.cmp(&b.1)));
    scored
        .into_iter()
        .map(|(_, _, item, score)| (item, score))
        .collect()
}

// `Proxiima.Search.storeHitOrder`.
fn compare_store_hits(
    score: std::cmp::Ordering,
    list: std::cmp::Ordering,
    rank: std::cmp::Ordering,
) -> std::cmp::Ordering {
    score.then(list).then(rank)
}

#[cfg(test)]
#[path = "other_stores_tests.rs"]
mod tests;
