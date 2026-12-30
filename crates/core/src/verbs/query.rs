//! Query verb — owner-scoped snapshot read of memories.
//!
//! See docs/protocol.md §"Query" and
//! docs/concepts.md.

use std::collections::BTreeSet;

use uuid::Uuid;

pub use crate::edge::EdgeTargetProjection;
use crate::edge::{Edge, EdgeKind};
use crate::entity::EntityRef;
use crate::memory::SaidAt;
use crate::verbs::goal_write::GoalState;
use crate::{FactPayload, UtteranceV1};
use crate::{
    GoalId, MemoryId, MemoryKind, OwnerId, SchemaId, SchemaVersion, SidecarPayload,
    WriterAttribution,
};

/// Re-export the canonical `EntityKind` from `entity` so query
/// callers don't need a second import path.
pub use crate::entity::EntityKind;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    Lexical,
    Semantic,
    Hybrid,
}

/// Score-based warning for spiice callers: a `Hybrid` search returned rows
/// without positive semantic similarity. This heuristic cannot distinguish
/// an absent semantic leg from zero cosine or a lexical-only page. Core
/// memory search reports degradation from its resolved embedding route.
/// Empty results and pure modes do not trigger this warning.
#[must_use]
pub const fn hybrid_degraded_to_lexical(
    mode: SearchMode,
    no_rows: bool,
    any_semantic_score: bool,
) -> bool {
    // `Proxiima.Search.warnsOnLexicalDegradation`.
    matches!(mode, SearchMode::Hybrid) && !no_rows && !any_semantic_score
}

/// `%`-wrapped, `LIKE`-escaped, lowercased (`str::to_lowercase`, matching
/// PG `lower`). Shared by every GIN-miss `LIKE … ESCAPE '\'` arm.
#[must_use]
pub fn like_pattern(query: &str) -> String {
    let mut out = String::with_capacity(query.len() + 2);
    out.push('%');
    for ch in query.to_lowercase().chars() {
        match ch {
            '%' | '_' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('%');
    out
}

fn default_search_mode() -> SearchMode {
    SearchMode::Hybrid
}

fn default_supersession_status() -> SupersessionStatus {
    SupersessionStatus::HeadsOnly
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum TagMatch {
    #[default]
    #[serde(alias = "Any", alias = "ANY")]
    Any,
    #[serde(alias = "All", alias = "ALL")]
    All,
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum SearchOrder {
    #[default]
    #[serde(alias = "Relevance", alias = "RELEVANCE")]
    Relevance,
    #[serde(alias = "Recency", alias = "RECENCY")]
    Recency,
}

/// Clock used for inclusive search bounds and recency ordering.
// `Observed` is the day a memory is about: when a Fact happened or was said, and
// for every other memory, which has no such time, when it was stored
// (`Proxiima.Query.clockTime`). `Created` is when it was stored.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum SearchTimeBasis {
    #[default]
    Observed,
    Created,
}

/// The recency of a turn sent without a time: the first instant PostgreSQL
/// holds, for the cursor that passes it. No stored time is before it.
pub const UNDATED_TURN_RECENCY: time::OffsetDateTime =
    match time::Date::from_calendar_date(-4713, time::Month::November, 24) {
        Ok(first) => first.midnight().assume_utc(),
        Err(_) => panic!("the first day PostgreSQL holds is a date"),
    };

/// A query listing turns newest first puts one sent without a time after
/// every dated one (`Proxiima.Search.standsAfterDatedTurns`,
/// `Proxiima.Search.an_undated_turn_ranks_below_every_dated_one`).
const fn stands_after_dated_turns(ranked: bool, time_sent: bool) -> bool {
    ranked && !time_sent
}

impl SearchTimeBasis {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "Serde passes a reference to skip_serializing_if"
    )]
    fn is_created(&self) -> bool {
        matches!(self, Self::Created)
    }

    /// The clock of a cursor that names none: the first cursors knew only this
    /// one, and a cursor of it is still written without a name.
    const fn of_unmarked_cursor() -> Self {
        Self::Created
    }

    /// The time `row` takes in the order of recency: of its clock, and for a
    /// turn a query lists by the time said, after every dated one if nobody
    /// sent one.
    #[must_use]
    pub fn recency_at(self, row: &MemorySearchResult, ranked: bool) -> time::OffsetDateTime {
        let at = self.timestamp(row);
        let said_clock = self == Self::Observed
            && row.schema_id.as_str() == <UtteranceV1 as FactPayload>::SCHEMA_ID;
        let time_sent = SaidAt::of(at, row.created_at).known().is_some();
        if said_clock && stands_after_dated_turns(ranked, time_sent) {
            UNDATED_TURN_RECENCY
        } else {
            at
        }
    }

    /// `row`'s time on this clock.
    #[must_use]
    pub fn timestamp(self, row: &MemorySearchResult) -> time::OffsetDateTime {
        self.time_of(row.occurred_at, row.created_at)
    }

    /// The time this clock reads of a memory stored at `created_at`
    /// (`Proxiima.Query.clockTime`, `Proxiima.Query.every_memory_has_a_day`,
    /// `Proxiima.Query.the_storing_clock_reads_no_occurrence`).
    #[must_use]
    pub fn time_of(
        self,
        occurred_at: Option<time::OffsetDateTime>,
        created_at: time::OffsetDateTime,
    ) -> time::OffsetDateTime {
        match self {
            Self::Created => created_at,
            Self::Observed => occurred_at.unwrap_or(created_at),
        }
    }
}

/// Hard per-page cap on memory search results. Callers page past it
/// with [`MemorySearchRequest::after`] / the MCP-level cursor.
pub const MAX_SEARCH_PAGE_LIMIT: u32 = crate::ledger!(Proxiima.Search.pageSizeMax);

/// Hard per-page cap on a queryless recency listing.
pub const MAX_LISTING_PAGE_LIMIT: u32 = crate::ledger!(Proxiima.Search.listingPageSizeMax);

/// The page a search of `query` returns for a requested `limit`: a listing
/// (no query) is capped at [`MAX_LISTING_PAGE_LIMIT`], a search at
/// [`MAX_SEARCH_PAGE_LIMIT`].
#[must_use]
pub fn search_page_limit(limit: u32, query: Option<&str>) -> u32 {
    limit.min(match query {
        None => MAX_LISTING_PAGE_LIMIT,
        Some(_) => MAX_SEARCH_PAGE_LIMIT,
    })
}

/// Hybrid fusion weight on the semantic component when the request
/// does not override it; the lexical component gets the complement.
pub const DEFAULT_HYBRID_SEMANTIC_WEIGHT: f32 = {
    let value: u8 = crate::ledger!(Proxiima.Search.hybridSemanticWeightTenths);
    value as f32
} / 10.0;

/// Upper bound on [`SearchCursor::Relevance`] depth (`seen`). Relevance
/// keysets in pure lexical and semantic modes grow their overfetch with
/// depth. Hybrid keeps a fixed candidate window and ends at its boundary.
/// Recency cursors have no depth cap. Semantic recency pages
/// within the fixed similarity window.
pub const MAX_RELEVANCE_SEARCH_DEPTH: u32 = crate::ledger!(Proxiima.Search.relevanceDepthMax);

/// Whether a finite score lies in the closed search interval.
#[must_use]
pub fn valid_search_score(score: f32) -> bool {
    const FLOOR: u8 = crate::ledger!(Proxiima.Search.unitScoreFloor);
    const CEILING: u8 = crate::ledger!(Proxiima.Search.unitScoreCeiling);
    (f32::from(FLOOR)..=f32::from(CEILING)).contains(&score)
}

/// Resume point for paged memory search. Both `order` and `time_basis`
/// must match the request. A `Relevance` cursor carries the score of
/// the last emitted row as exact bits ([`f32::to_bits`]) plus the total
/// rows already emitted (`seen`). A `Recency` cursor uses the selected
/// timestamp and exact version ID. Hybrid applies either cursor after fusion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SearchCursor {
    Relevance {
        #[serde(
            default = "SearchTimeBasis::of_unmarked_cursor",
            skip_serializing_if = "SearchTimeBasis::is_created"
        )]
        time_basis: SearchTimeBasis,
        score_bits: u32,
        memory_id: MemoryId,
        seen: u32,
    },
    Recency {
        #[serde(
            default = "SearchTimeBasis::of_unmarked_cursor",
            skip_serializing_if = "SearchTimeBasis::is_created"
        )]
        time_basis: SearchTimeBasis,
        /// Selected timestamp. Existing creation-time tokens retain their wire key.
        #[serde(rename = "created_at")]
        recency_at: time::OffsetDateTime,
        memory_id: MemoryId,
        seen: u32,
    },
}

impl SearchCursor {
    /// The ordering this cursor was issued under.
    #[must_use]
    pub fn order(&self) -> SearchOrder {
        match self {
            Self::Relevance { .. } => SearchOrder::Relevance,
            Self::Recency { .. } => SearchOrder::Recency,
        }
    }

    /// # Errors
    /// A cursor can resume only the ordering and clock that produced it.
    pub fn check_order(
        self,
        order: SearchOrder,
        basis: SearchTimeBasis,
    ) -> Result<(), &'static str> {
        if self.order() != order {
            return Err("search cursor order does not match request order");
        }
        let (Self::Recency { time_basis, .. } | Self::Relevance { time_basis, .. }) = self;
        if time_basis != basis {
            return Err("search cursor time basis does not match request time basis");
        }
        Ok(())
    }

    /// Total results emitted by the pages before this cursor.
    #[must_use]
    pub fn seen(&self) -> u32 {
        match *self {
            Self::Relevance { seen, .. } | Self::Recency { seen, .. } => seen,
        }
    }
}

/// Search scope selected at the request boundary. `Owner` preserves the
/// original owner-only search; `Owners` searches several Owners in one
/// statement, each authorized as `Owner` is, and an empty list reads
/// nothing; `Readable` admits the caller's complete authenticated read set,
/// including exact Goal publications.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MemorySearchScope {
    Owner(OwnerId),
    Owners(Vec<OwnerId>),
    Readable,
}

/// One turn's place in its conversation, in the order said: its occurrence,
/// then its admission (`Proxiima.Query.AscendingPageKey`,
/// `Proxiima.Query.conversationPageKeys`,
/// `Proxiima.Query.conversation_order_breaks_ties`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConversationPosition {
    #[serde(with = "time::serde::rfc3339")]
    pub occurred_at: time::OffsetDateTime,
    pub memory_id: MemoryId,
}

/// Where a page of one conversation begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ConversationFrom {
    Beginning,
    /// This turn, then the ones after it.
    At(ConversationPosition),
    /// The turns after this one, where the page before ended.
    After(ConversationPosition),
}

/// The turns of one conversation, listed oldest first.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConversationListing {
    pub conversation_id: String,
    pub from: ConversationFrom,
}

/// Why a memory search refuses [`EntityKind::Goal`].
pub(crate) const GOAL_IS_NOT_A_SEARCH_KIND: &str =
    "Goal is not a search kind; find Goals with core_recall kind=Goal";

/// Memory search. Semantic modes require the engine/tool layer to populate
/// [`MemorySearchRequest::semantic`] before dispatching to storage.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MemorySearchRequest {
    pub scope: MemorySearchScope,
    #[serde(skip)]
    pub read_owners: Vec<OwnerId>,
    /// Optional search text; `None` is a recency listing.
    pub query: Option<String>,
    #[serde(default = "default_search_mode")]
    pub mode: SearchMode,
    #[serde(default = "default_supersession_status")]
    pub supersession: SupersessionStatus,
    pub limit: u32,
    pub kind: Option<EntityKind>,
    pub schema_id: Option<SchemaId>,
    /// Schema ids excluded before paging.
    #[serde(default)]
    pub exclude_schema_ids: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub tag_match: TagMatch,
    #[serde(default)]
    pub time_basis: SearchTimeBasis,
    #[serde(default)]
    pub since: Option<time::OffsetDateTime>,
    #[serde(default)]
    pub until: Option<time::OffsetDateTime>,
    #[serde(default)]
    pub order: SearchOrder,
    /// Raw score floor (0..=1). Hybrid applies it to each leg before rank
    /// fusion; a hit survives if either raw leg score reaches the floor.
    /// Pure modes apply it to their score. `None` disables the floor.
    #[serde(default)]
    pub min_score: Option<f32>,
    /// Hybrid reciprocal rank fusion weight on the semantic leg (0..=1);
    /// the lexical leg gets the complement. `None` uses
    /// [`DEFAULT_HYBRID_SEMANTIC_WEIGHT`]. Only [`SearchMode::Hybrid`]
    /// fuses two components, so the verb rejects a weight paired with
    /// any other mode rather than accepting one it would discard.
    #[serde(default)]
    pub semantic_weight: Option<f32>,
    /// Resume point from a previous page. The variant must match
    /// `order`.
    #[serde(default)]
    pub after: Option<SearchCursor>,
    /// How many of the newest rows a recency listing passes over before its
    /// page, counted among the rows this request would list. Only a
    /// listing's first page (no `query`, no `after`) takes one; `0` skips none.
    #[serde(default)]
    pub skip: u32,
    /// Restricts a listing to the turns of one conversation and reads them in
    /// the order said, oldest first
    /// (`Proxiima.Query.ExactFilter.conversation`). Built by
    /// [`MemorySearchRequest::conversation`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<ConversationListing>,
    /// The embedded query, for the semantic arm, which reads only its
    /// space's vectors through its width's index. Set by the engine/tool
    /// layer; `None` runs lexical only.
    #[serde(skip)]
    pub semantic: Option<crate::SpaceVector>,
    /// The route revision each Owner of the semantic arm was routed at.
    /// Storage checks every pair against the Owner's durable minimum route
    /// revision in the read's own transaction, under the Owner's route
    /// revision lock held shared until the read ends, so a model move's
    /// purge can neither have emptied the space nor empty it during the read:
    /// such a read fails [`crate::StorageError::RouteRevisionStale`] rather
    /// than answering an empty page. A vector read checks every Owner it
    /// reads, and one this list leaves out as unrouted (`None`), which a
    /// fenced Owner refuses. Empty when no arm reads vectors.
    #[serde(skip)]
    pub route_revisions: Vec<(OwnerId, Option<u64>)>,
}

impl MemorySearchRequest {
    /// List current memories in one scope, newest first by the day each is about.
    #[must_use]
    pub fn listing(scope: MemorySearchScope, limit: u32) -> Self {
        Self {
            scope,
            read_owners: Vec::new(),
            query: None,
            mode: SearchMode::Lexical,
            supersession: default_supersession_status(),
            limit,
            kind: None,
            schema_id: None,
            exclude_schema_ids: Vec::new(),
            tags: Vec::new(),
            tag_match: TagMatch::default(),
            time_basis: SearchTimeBasis::default(),
            since: None,
            until: None,
            order: SearchOrder::Recency,
            min_score: None,
            semantic_weight: None,
            after: None,
            skip: 0,
            conversation: None,
            semantic: None,
            route_revisions: Vec::new(),
        }
    }

    /// List one conversation's turns in the order said: Facts of the turns'
    /// schema, on the observation clock.
    #[must_use]
    pub fn conversation(
        scope: MemorySearchScope,
        conversation: ConversationListing,
        limit: u32,
    ) -> Self {
        Self {
            kind: Some(EntityKind::Fact),
            schema_id: Some(<crate::UtteranceV1 as crate::FactPayload>::schema_id()),
            time_basis: SearchTimeBasis::Observed,
            conversation: Some(conversation),
            ..Self::listing(scope, limit)
        }
    }

    /// Search current memories by relevance. Supply the embedded query and
    /// route revisions before dispatching a vector search to storage.
    #[must_use]
    pub fn matching(scope: MemorySearchScope, query: String, mode: SearchMode, limit: u32) -> Self {
        Self {
            query: Some(query),
            mode,
            order: SearchOrder::Relevance,
            ..Self::listing(scope, limit)
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MemorySearchResult {
    pub memory_id: MemoryId,
    /// The series every version of this memory shares.
    pub series: uuid::Uuid,
    /// Whether this hit is the head of its series as the caller sees it: the
    /// head the series reads as, or the version a Goal publishes to the
    /// caller. Only a search that includes superseded versions answers
    /// `false`.
    pub is_current: bool,
    /// The Owner whose memory this is, which tells one Owner's hits from
    /// another's in a search of several.
    pub owner_id: OwnerId,
    #[serde(flatten)]
    pub writer: WriterAttribution,
    pub kind: EntityKind,
    pub schema_id: SchemaId,
    pub created_at: time::OffsetDateTime,
    /// When the observation occurred (`memory.occurred_at`): `Some` for
    /// every Fact, `None` for an Abstraction or Perspective. Time bounds
    /// and recency order follow the requested time basis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_at: Option<time::OffsetDateTime>,
    pub snippet: String,
    /// Pure modes retain their raw score. Hybrid uses weighted reciprocal
    /// rank fusion with one-based ranks (`Proxiima.Search.rankOffset`, k = 20);
    /// values are comparable only within this result list, not to raw lexical
    /// or cosine scores.
    pub score: f32,
    /// Raw lexical score; zero when the memory is absent from that leg.
    pub lexical_score: f32,
    /// Raw best-chunk cosine; zero when absent from the semantic leg.
    pub similarity_score: f32,
}

/// One page of search results. `has_more` reports whether callers should
/// continue paging inside the ranking horizon: either at least one further
/// post-floor match exists past the last returned row, or a bounded recency
/// scan hit its per-owner candidate cap (`recency_resume_before` is `Some`,
/// possibly with an empty `results` slice when every scanned candidate fell
/// below `min_score`) and older unscanned rows may still match. Hybrid ends
/// at the union of two fixed candidate windows in both orders. Semantic
/// recency pages within a fixed similarity window. Pure-mode
/// relevance may exhaust its overfetch cap at depth. A lexical recency
/// scan can stop when `min_score` exhausts the spiice's declared
/// candidate scan cap, in which case `candidate_bound` reports
/// [`crate::storage_ports::CandidateBound::Bounded`] and
/// `recency_resume_before` carries the resume boundary.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MemorySearchPage {
    pub results: Vec<MemorySearchResult>,
    pub has_more: bool,
    #[serde(skip)]
    pub candidate_bound: crate::storage_ports::CandidateBound,
    /// The `(recency timestamp, memory_id)` boundary the next page resumes
    /// past, with no skipped or duplicated rows, where the last returned row
    /// cannot say it. A listing that has more names its last listed row here,
    /// as its page can be short of it or empty: a row forgotten during the read
    /// is left out. A bounded recency scan that hit its per-owner candidate cap
    /// before filling the page names the newest boundary through which every
    /// searched owner was completely examined.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recency_resume_before: Option<(time::OffsetDateTime, MemoryId)>,
    /// Each Owner a vector read covered, with its purge epoch read under its
    /// route revision lock in the read's own transaction: how many purge
    /// batches have deleted the Owner's vectors or heads. A vector search
    /// cursor keeps page one's epochs, and a continuation whose read answers
    /// another epoch for an Owner resumes nothing: a purge deleted vectors
    /// in between, and the space may have been embedded anew since. Empty
    /// when the read reads no vectors.
    #[serde(skip)]
    pub purge_epochs: Vec<(OwnerId, u64)>,
}

#[cfg(test)]
mod candidate_bound_serialization_tests {
    use super::MemorySearchPage;
    use crate::MemoryId;
    use crate::storage_ports::CandidateBound;

    #[test]
    fn candidate_bound_stays_internal_to_the_rust_search_page() {
        let page = MemorySearchPage {
            results: Vec::new(),
            has_more: false,
            candidate_bound: CandidateBound::Bounded,
            recency_resume_before: None,
            purge_epochs: Vec::new(),
        };
        let json = serde_json::to_value(&page).expect("search page serializes");
        assert_eq!(
            json,
            serde_json::json!({ "results": [], "has_more": false })
        );
        let restored: MemorySearchPage = serde_json::from_value(json).expect("legacy page decodes");
        assert_eq!(restored.candidate_bound, CandidateBound::Unknown);
        assert_eq!(restored.recency_resume_before, None);
    }

    #[test]
    fn bounded_empty_recency_page_round_trips_resume_frontier() {
        let resume = (
            time::OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("ts"),
            MemoryId::new(uuid::Uuid::from_u128(42)),
        );
        let page = MemorySearchPage {
            results: Vec::new(),
            has_more: true,
            candidate_bound: CandidateBound::Bounded,
            recency_resume_before: Some(resume),
            purge_epochs: Vec::new(),
        };
        let json = serde_json::to_value(&page).expect("bounded page serializes");
        let restored: MemorySearchPage =
            serde_json::from_value(json).expect("bounded page deserializes");
        assert!(restored.results.is_empty());
        assert!(restored.has_more);
        assert_eq!(restored.recency_resume_before, Some(resume));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactCitationReadback {
    pub cited_object_id: uuid::Uuid,
    pub cited_object_schema_id: SchemaId,
}

/// Each citing Fact's citation, keyed by the Fact (a Fact cites at most one
/// object).
pub type FactCitations = std::collections::HashMap<MemoryId, FactCitationReadback>;

/// Keyset position in the citing-Facts total order
/// (`created_at DESC, memory_id DESC`): the next page starts strictly
/// after this Fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FactCitationCursor {
    pub created_at: time::OffsetDateTime,
    pub memory_id: MemoryId,
}

/// One page of Facts citing an object, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactCitationPage {
    pub facts: Vec<crate::read_models::MemorySnapshot>,
    /// Resume point for the page after this one; `Some` iff `has_more`.
    pub next_cursor: Option<FactCitationCursor>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MemoryLineageDirection {
    Ancestors,
    Descendants,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryLineageRequest {
    pub owner: OwnerId,
    pub start_memory_id: MemoryId,
    pub direction: MemoryLineageDirection,
    pub edges: crate::EdgeScope,
    pub depth: u8,
    /// Edges per page, cut by [`crate::page_end`]: past it only over edges
    /// whose target is erased or redacted.
    pub limit: u32,
    /// Keyset resume point from a previous response's `next_cursor`;
    /// `None` starts from the first page.
    pub after: Option<MemoryLineageCursor>,
}

/// Keyset position in the lineage walk's total order
/// (`distance ASC`, then the edge primary key descending): the next page
/// starts strictly after this edge. Pages recompute the walk, so the
/// usual keyset caveat applies — mutations between pages shift later
/// pages.
///
/// The position is the edge itself because an edge has no id: its
/// content is its identity, and `(source, target)` is what remains to
/// order by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryLineageCursor {
    pub distance: u8,
    pub source: EntityRef,
    pub target: EntityRef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryLineageNode {
    pub memory_id: MemoryId,
    pub kind: MemoryKind,
    pub schema_id: SchemaId,
    pub snippet: String,
    /// Hop distance from the start (0): the level at which the walk first
    /// reached this memory. `lineage_nodes` returns 0; its caller sets it.
    pub distance: u8,
}

/// The memory targets one reader cannot read live but may still name, from
/// the one probe every edge projection reads
/// ([`crate::project_memory_target`]). Disjoint: an erase deletes the row a
/// forgotten memory keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnreadTargets {
    /// Rows the reader's owner and kind permits would reach were they not
    /// forgotten, as lineage nodes (no snippet; distance 0).
    pub forgotten: Vec<MemoryLineageNode>,
    /// Erased ids that a memory the reader can read still pins.
    pub erased: Vec<MemoryId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLineageEdge {
    pub edge: Edge,
    pub distance: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryLineageResponse {
    pub nodes: Vec<MemoryLineageNode>,
    pub edges: Vec<MemoryLineageEdge>,
    pub truncated: bool,
    /// Resume point for the page after this one; `Some` when `truncated`
    /// and the page carries at least one edge to resume after. The wire
    /// layer derives its `has_more` from this field, not `truncated`.
    pub next_cursor: Option<MemoryLineageCursor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SupersessionStatus {
    /// Heads only — exclude rows that are superseded.
    HeadsOnly,
    /// Include superseded rows.
    IncludeSuperseded,
}

/// Which goals a goal-stream query keeps by their motivation links.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum GoalMotivationFilter {
    /// Every goal, motivated or not.
    #[default]
    Any,
    /// Goals with no motivating Perspective.
    Unmotivated,
    /// Goals motivated by any of these Perspectives; none when the list is empty.
    MotivatedBy(Vec<MemoryId>),
}

fn default_include_payloads() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum QueryCursor {
    Memory {
        created_at: time::OffsetDateTime,
        memory_id: MemoryId,
    },
    Goal {
        /// Stable series position; lifecycle writes cannot move it.
        handle: Uuid,
        goal_id: GoalId,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueryPage {
    #[serde(default)]
    pub after: Option<QueryCursor>,
}

/// Filters and page position for owner-authorized entity enumeration.
///
/// Enumerate tagged current Facts without a search query or model client:
///
/// ```
/// use proxiima_core::verbs::query::{EntityKind, QueryRequest, TagMatch};
///
/// let mut query = QueryRequest::readable();
/// query.entity_kind = Some(EntityKind::Fact);
/// query.tags = vec!["rust".into(), "storage".into()];
/// query.tag_match = TagMatch::All;
/// query.limit = 20;
/// ```
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueryRequest {
    pub entity_kind: Option<EntityKind>,
    pub schema_id: Option<SchemaId>,
    pub supersession: SupersessionStatus,
    /// Exact payload tags, compared with the same array semantics as
    /// [`MemorySearchRequest::tags`]. Empty applies no tag predicate.
    /// Requires a single Fact, Abstraction, or Perspective stream. Only
    /// schemas with a declared tag column can match, independently of
    /// their search projection or embedding declarations.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Whether any or all requested tags must occur on the same memory.
    #[serde(default)]
    pub tag_match: TagMatch,
    /// Goal states are a union. Empty selects all states. Other streams ignore it.
    #[serde(default)]
    pub goal_states: BTreeSet<GoalState>,
    /// Goal series filter. Heads-only returns each selected series' latest
    /// version; include-superseded returns its history. Selectors confer no access.
    /// Refused unless `entity_kind` is `Goal`.
    #[serde(default)]
    pub goal_handles: Vec<Uuid>,
    /// Fact-stream filter: references to any readable version of any selected
    /// Goal series. Unreadable and nonexistent series both match nothing.
    /// Conjunctive with `schema_id` and the other memory filters. Refused
    /// unless `entity_kind` is `Fact`.
    #[serde(default)]
    pub referenced_goal_handles: Vec<Uuid>,
    /// Goal-stream assignment filter. Only meaningful with
    /// `entity_kind == Some(EntityKind::Goal)`.
    #[serde(default)]
    pub motivated_by: GoalMotivationFilter,
    /// Goal-stream evidence filter: keep a Goal version whose evidence in
    /// force ([`GoalRow::evidence`]) holds this id. Only meaningful with
    /// `entity_kind == Some(EntityKind::Goal)`.
    #[serde(default)]
    pub evidence_contains: Option<MemoryId>,
    /// Goal stream only. Keep Goals with any of these readable exact memory
    /// versions in their evidence in force or their motivations. An empty
    /// list leaves Goals unfiltered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub goal_memory_pins: Vec<MemoryId>,
    pub limit: u32,
    #[serde(default)]
    pub page: QueryPage,
    /// Include typed payload projections in returned rows. Broad graph snapshots can
    /// set this false and hydrate selected IDs later.
    #[serde(default = "default_include_payloads")]
    pub include_payloads: bool,
    /// Identity-keyed hydration for Subscribe-driven row fetches.
    #[serde(default)]
    pub memory_ids: Vec<MemoryId>,
    #[serde(default)]
    pub goal_ids: Vec<GoalId>,
    /// Memory series filter: selects the versions of the listed series by
    /// handle. A heads-only page returns each selected series' readable head
    /// as it is when that page runs; an include-superseded page returns the
    /// readable versions. It combines with the other filters, and selectors
    /// confer no access. Refused with `entity_kind` Goal; without an
    /// `entity_kind`, no Goal row is returned.
    #[serde(default)]
    pub memory_handles: Vec<Uuid>,
}

impl QueryRequest {
    /// Builder for the common case: heads-only, no kind/schema
    /// filter.
    #[must_use]
    pub fn readable() -> Self {
        Self {
            entity_kind: None,
            schema_id: None,
            supersession: SupersessionStatus::HeadsOnly,
            tags: Vec::new(),
            tag_match: TagMatch::Any,
            goal_states: BTreeSet::new(),
            goal_handles: Vec::new(),
            referenced_goal_handles: Vec::new(),
            motivated_by: GoalMotivationFilter::Any,
            evidence_contains: None,
            goal_memory_pins: Vec::new(),
            limit: 100,
            page: QueryPage::default(),
            include_payloads: true,
            memory_ids: Vec::new(),
            goal_ids: Vec::new(),
            memory_handles: Vec::new(),
        }
    }
}

/// A row stream an exact-id read can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdStream {
    Memory,
    Goal,
}

impl QueryRequest {
    /// Whether this read answers `stream` (`Proxiima.Query.idReadAnswers`).
    /// A read naming no id answers every stream its filters admit; an
    /// exact-id read answers only the streams it names ids for, so a Goal
    /// id read reads no memory row and a memory id read no Goal row.
    #[must_use]
    pub fn answers_stream(&self, stream: IdStream) -> bool {
        let memories = !self.memory_ids.is_empty() || !self.memory_handles.is_empty();
        let goals = !self.goal_ids.is_empty();
        match (memories, goals, stream) {
            (false, false, IdStream::Memory | IdStream::Goal)
            | (true, _, IdStream::Memory)
            | (_, true, IdStream::Goal) => true,
            (false, true, IdStream::Memory) | (true, false, IdStream::Goal) => false,
        }
    }
}

/// Snapshot of a memory row. Goal rows have their own shape
/// (M2+); not modelled here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRow {
    /// Series handle.
    pub handle: uuid::Uuid,
    /// Version `t` (also [`MemoryId`]).
    pub id: MemoryId,
    pub kind: EntityKind,
    pub schema_id: SchemaId,
    pub schema_version: SchemaVersion,
    pub owner: OwnerId,
    pub writer: WriterAttribution,
    /// Made-from pins (`memory.origins`). Empty on Facts.
    pub origins: Vec<MemoryId>,
    /// Points-at pins (`memory.refs`).
    pub refs: Vec<MemoryId>,
    /// Reader-visible Goal points-at pins (`memory.goal_refs`). Goal targets
    /// outside this query's visible Goal set are folded into [`Self::refs`]
    /// so their stored kind is not disclosed.
    pub goal_refs: Vec<GoalId>,
    /// Exact Goal versions that guided this Perspective version. Targets
    /// the reader cannot see are omitted by the storage projection.
    pub guided_by: Vec<GoalId>,
    /// Memories the host certified the writing session read
    /// (`memory.reads`, #677). Context, not grounding.
    pub reads: Vec<MemoryId>,
    /// When the observation occurred (`memory.occurred_at`): `Some` for
    /// every Fact, `None` for an Abstraction or Perspective. Supersession
    /// and recency still order by `id`.
    pub occurred_at: Option<time::OffsetDateTime>,
    /// Typed sidecar projection populated by storage at read time. Protocol
    /// adapters serialize it at the transport boundary.
    pub payload: Option<SidecarPayload>,
}

/// Snapshot of a Goal row. Supersession is not a field: a later `t` on
/// the same `handle` is the revision, so there is nothing on the row to
/// point back with.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GoalRow {
    pub handle: uuid::Uuid,
    /// Version `t` (also [`GoalId`]).
    pub id: GoalId,
    pub schema_id: SchemaId,
    pub owner: OwnerId,
    #[serde(flatten)]
    pub writer: WriterAttribution,
    pub title: String,
    /// This version’s prompt. `None` for rows whose prompt was never stored.
    #[serde(default)]
    pub text: Option<String>,
    pub state: GoalState,
    pub dependency_goal_ids: Vec<GoalId>,
    /// Historical Perspective assignment on the version that declared it; new writes use `motivated_by`.
    #[serde(default)]
    pub historical_assignment: Option<MemoryId>,
    /// Exact Perspective versions that motivated this Goal version.
    #[serde(default)]
    pub motivated_by: Vec<MemoryId>,
    /// The evidence in force at this version: the replay of its series up
    /// to it (`Proxiima.Goals.evidenceDeclaration`), each handle with the
    /// version whose row declared, and pins, it.
    #[serde(default)]
    pub evidence: Vec<crate::DeclaredEvidence>,
    /// The series this version was split from by decompose. None when it was not.
    /// A dependency is not this series.
    // `Proxiima.Goals.parentRevision`.
    #[serde(default)]
    pub parent_handle: Option<uuid::Uuid>,
    /// The Goal series this version waits on before it starts, in declared
    /// order (`Proxiima.Goals.prerequisiteRevision`): those the caller can
    /// read, with no count of the rest. Neither `parent_handle` nor a
    /// dependency.
    #[serde(default)]
    pub prerequisites: Vec<crate::GoalHandle>,
    /// Whether this version's prerequisites let the Goal start now, read
    /// from their current heads apart from `state`; a prerequisite the caller
    /// cannot read counts as blocked (`Proxiima.Goals.prerequisiteReadiness`).
    pub readiness: crate::GoalReadiness,
    /// The Achieved Goal series this one follows up, named at its set and
    /// kept by every version (`Proxiima.Goals.followRevision`): `None` when
    /// it follows none or the caller cannot read that series
    /// (`Proxiima.Goals.relationShown`). Not a prerequisite, child,
    /// dependency or evidence.
    #[serde(default)]
    pub follows: Option<crate::GoalHandle>,
    /// What the write of this version did, as the version recorded it
    /// (`Proxiima.Goals.changeRecord`), its pause reason and closing note
    /// included; [`crate::GoalRevisionChange::Unrecorded`] for a version
    /// stored before versions recorded it.
    pub change: crate::GoalRevisionChange,
    /// Whether the caller may mark this exact version achieved now
    /// (`Proxiima.Goals.completionOffered`). A different or later version
    /// takes its own answer; the write checks everything again.
    #[serde(default)]
    pub completion: crate::verbs::goal_completion::GoalCompletion,
    /// When the series was set: the time of its first version (the least `t`
    /// of its `handle`), the same on every version of the series.
    #[serde(with = "time::serde::rfc3339")]
    pub set_at: time::OffsetDateTime,
    /// When this version was written: the time of `id`. Equal to
    /// [`Self::set_at`] on the first version, never earlier on a later one.
    #[serde(with = "time::serde::rfc3339")]
    pub changed_at: time::OffsetDateTime,
}

/// Scalar bind for a sidecar-column series-handle lookup.
///
/// Spiice code names sidecar columns and values. Storage joins the
/// registered sidecar to `memory_head`. No core table name crosses
/// this type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarAtom {
    Uuid(uuid::Uuid),
    Text(String),
    I32(i32),
    I64(i64),
    Bool(bool),
}

/// Owners whose current Fact heads a sidecar listing may return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarHeadsScope {
    Owner(OwnerId),
    Readable,
}

/// Maximum heads returned by one sidecar listing page.
pub const MAX_SIDECAR_HEAD_PAGE_LIMIT: u32 = crate::ledger!(Proxiima.Payloads.sidecarHeadPageMax);

/// Current heads of a declared stateful Fact schema, newest admission first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarHeadsRequest {
    pub schema_id: SchemaId,
    pub scope: SidecarHeadsScope,
    /// Equality values for the first N complete natural-key columns, in
    /// declaration order. Empty selects every natural key in the schema.
    pub key_prefix: Vec<SidecarAtom>,
    /// Exclusive admission cursor returned by the previous page.
    pub after: Option<MemoryId>,
    /// Must be positive; capped at [`MAX_SIDECAR_HEAD_PAGE_LIMIT`].
    pub limit: u32,
}

/// One readable current head, including a spiice-declared tombstone head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarHead {
    pub memory_id: MemoryId,
    pub admitted_at: time::OffsetDateTime,
    /// Complete natural key in declaration order, with its declared names.
    pub natural_key: Vec<(String, SidecarAtom)>,
}

/// A page of current heads ordered by descending admission ID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SidecarHeadsPage {
    pub heads: Vec<SidecarHead>,
    pub next_cursor: Option<MemoryId>,
}

fn bind_key_prefix_atom(kind: crate::KeyScalarKind, atom: &SidecarAtom) -> Option<SidecarAtom> {
    use crate::KeyScalarKind;
    match kind {
        KeyScalarKind::Uuid => match atom {
            SidecarAtom::Uuid(value) => Some(SidecarAtom::Uuid(*value)),
            _ => None,
        },
        KeyScalarKind::Text => match atom {
            SidecarAtom::Text(value) => Some(SidecarAtom::Text(value.clone())),
            _ => None,
        },
        KeyScalarKind::PaddedText => match atom {
            SidecarAtom::Text(value) => {
                Some(SidecarAtom::Text(value.trim_end_matches(' ').to_owned()))
            }
            _ => None,
        },
        KeyScalarKind::I16 => match atom {
            SidecarAtom::I32(value) => i16::try_from(*value)
                .ok()
                .map(|value| SidecarAtom::I32(i32::from(value))),
            SidecarAtom::I64(value) => i16::try_from(*value)
                .ok()
                .map(|value| SidecarAtom::I32(i32::from(value))),
            _ => None,
        },
        KeyScalarKind::I32 => match atom {
            SidecarAtom::I32(value) => Some(SidecarAtom::I32(*value)),
            SidecarAtom::I64(value) => i32::try_from(*value).ok().map(SidecarAtom::I32),
            _ => None,
        },
        KeyScalarKind::I64 => match atom {
            SidecarAtom::I32(value) => Some(SidecarAtom::I64(i64::from(*value))),
            SidecarAtom::I64(value) => Some(SidecarAtom::I64(*value)),
            _ => None,
        },
        KeyScalarKind::Bool => match atom {
            SidecarAtom::Bool(value) => Some(SidecarAtom::Bool(*value)),
            _ => None,
        },
    }
}

/// A sidecar head query resolved against the frozen spiice contracts.
///
/// Storage can inspect this descriptor but only core can construct it;
/// callers supply schema IDs and values, never table or column identifiers.
#[derive(Debug)]
pub struct ResolvedSidecarHeads<'a> {
    schema_id: &'a SchemaId,
    table: &'static str,
    memory_key_column: &'static str,
    natural_key_columns: Vec<&'static str>,
    prefix: Vec<SidecarAtom>,
    after: Option<MemoryId>,
    limit: u32,
}

impl<'a> ResolvedSidecarHeads<'a> {
    pub(crate) fn resolve(
        contracts: &[&'static crate::SpiiceContract],
        request: &'a SidecarHeadsRequest,
    ) -> Result<Self, crate::error::ProtocolError> {
        use crate::error::ProtocolError;

        // `Proxiima.Payloads.resolveHeadRequest`.
        if request.limit == 0 {
            return Err(ProtocolError::invalid_argument("limit", "must be > 0"));
        }
        let resolved = contracts.iter().find_map(|contract| {
            contract.schemas.iter().find_map(move |schema| {
                (schema.kind == crate::verbs::schema::PayloadKind::Fact
                    && schema.schema_id() == request.schema_id)
                    .then_some((*contract, schema))
            })
        });
        let Some((contract, schema)) = resolved else {
            return Err(ProtocolError::invalid_argument(
                "schema_id",
                "requires a declared Fact schema",
            ));
        };
        if schema.natural_key_columns.is_empty() {
            return Err(ProtocolError::invalid_argument(
                "schema_id",
                "requires a stateful Fact schema with a declared natural key",
            ));
        }
        let table = schema.sidecar_table.ok_or_else(|| {
            ProtocolError::invalid_argument("schema_id", "schema has no declared sidecar")
        })?;
        let memory_key_column = contract.sidecar_memory_key_column(table).ok_or_else(|| {
            ProtocolError::invalid_argument("schema_id", "sidecar is not memory-keyed")
        })?;
        let natural_key_columns = schema.natural_key_columns.column_names();
        if request.key_prefix.len() > natural_key_columns.len() {
            return Err(ProtocolError::invalid_argument(
                "key_prefix",
                "prefix has more values than the declared natural key",
            ));
        }
        let prefix = request
            .key_prefix
            .iter()
            .zip(schema.natural_key_columns.scalar_kinds())
            .map(|(value, kind)| {
                bind_key_prefix_atom(kind, value).ok_or_else(|| {
                    ProtocolError::invalid_argument(
                        "key_prefix",
                        format!("value does not match declared {kind:?} key field"),
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            schema_id: &request.schema_id,
            table,
            memory_key_column,
            natural_key_columns,
            prefix,
            after: request.after,
            limit: request.limit.min(MAX_SIDECAR_HEAD_PAGE_LIMIT),
        })
    }

    #[must_use]
    pub const fn schema_id(&self) -> &SchemaId {
        self.schema_id
    }
    #[must_use]
    pub const fn sidecar_table(&self) -> &'static str {
        self.table
    }
    #[must_use]
    pub const fn memory_key_column(&self) -> &'static str {
        self.memory_key_column
    }
    #[must_use]
    pub fn key_columns(&self) -> &[&'static str] {
        &self.natural_key_columns
    }
    #[must_use]
    pub fn key_prefix(&self) -> &[SidecarAtom] {
        &self.prefix
    }
    #[must_use]
    pub const fn after(&self) -> Option<MemoryId> {
        self.after
    }
    #[must_use]
    pub const fn limit(&self) -> u32 {
        self.limit
    }
}

/// Edge listing filter. Every field is a narrowing predicate over the
/// index; a request with none of them is refused by the read surface
/// rather than dumping the graph.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EdgeFilter {
    pub kind: Option<EdgeKind>,
    pub source: Option<EntityRef>,
    pub target: Option<EntityRef>,
}

/// Keyset cursor over the newest-first edge order. An edge has no id, so
/// the tiebreaker after `created_at` is the rest of the primary key —
/// `(source, target, kind)` — which is exactly what makes the order
/// total.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EdgeReadCursor {
    pub created_at: time::OffsetDateTime,
    pub source: EntityRef,
    pub target: EntityRef,
    pub kind: EdgeKind,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EdgeReadRequest {
    #[serde(default)]
    pub filter: EdgeFilter,
    /// Edges per page, cut by [`crate::page_end`]: past it only over edges
    /// whose target is erased or redacted and not the one `filter` names.
    pub limit: u32,
    /// Resume after this keyset position (newest-first order).
    #[serde(default)]
    pub cursor: Option<EdgeReadCursor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeReadResponse {
    pub edges: Vec<Edge>,
    /// Present when more edges match beyond this page; pass back via
    /// [`EdgeReadRequest::cursor`] to resume.
    pub next_cursor: Option<EdgeReadCursor>,
}

/// The series a Goal is linked to by structure rather than by a pin on its
/// own row: its children (`parent_handle`, set by `decompose`), the work
/// bound to it by `core_goal bind_work`, its dependents, whose current
/// head names it as a prerequisite, and its follow-ups. Each is a series the caller's ordinary
/// read returns, with the head that read returned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoalLinks {
    pub children: Vec<GoalLink>,
    pub work: Vec<GoalLink>,
    pub dependents: Vec<GoalLink>,
    /// The series that follow this one up (`Proxiima.Goals.followRevision`),
    /// the reverse of [`GoalRow::follows`].
    pub follow_ups: Vec<GoalLink>,
}

/// One linked series: its handle and the head version the caller's read
/// returned for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoalLink {
    pub kind: EntityKind,
    pub handle: uuid::Uuid,
    pub head: uuid::Uuid,
}

/// What storage holds for [`GoalLinks`], before the ordinary read admits it:
/// the child series and the bound series, by handle. A series handle does not
/// change when a version is written, so the engine's reads of them cannot
/// miss a series that was updated meanwhile. The engine keeps only those the
/// caller's memory and Goal reads return, so a forgotten or unreadable series
/// never reaches an answer, and of the Goal series only those whose returned
/// head still links the Goal, so a link holds at the version the answer names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoalLinkRows {
    pub children: Vec<uuid::Uuid>,
    pub work: Vec<uuid::Uuid>,
    pub dependents: Vec<uuid::Uuid>,
    pub follow_ups: Vec<uuid::Uuid>,
}

/// What the Goal version `goal` replaced: the title and text of the newest
/// version before it whose words are other ones. A pause or another change of
/// state between them says nothing new and is passed over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlierGoalWords {
    pub goal: GoalId,
    pub title: String,
    pub text: Option<String>,
}

/// What a read of declared pins is around.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinStar {
    /// Exactly this Memory or Goal version.
    Version(EntityRef),
    /// A Goal read by its series: the pins this version declares, the Goals
    /// whose `dependency_t` names exactly this version, and the memories whose
    /// `guided_by` or `goal_refs` names any version of its series, each with
    /// the version it names as the target.
    GoalSeries(GoalId),
}

/// A declared pin incident on an entity. The source is readable; the target
/// still needs admission before its identity leaves the read implementation.
/// `field` is the declaring column, not a separately authored relation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SurroundingPin {
    pub source: EntityRef,
    pub target: EntityRef,
    pub field: String,
    /// For a Goal's evidence, which the source keeps in force by the replay
    /// of its series (`Proxiima.Goals.evidenceDeclaration`): the version
    /// whose row declares, and pins, the target. `None` for every pin the
    /// source's own row holds.
    pub declared_by: Option<GoalId>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EdgeExistsRequest {
    #[serde(default)]
    pub filter: EdgeFilter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EdgeExistsResponse {
    pub exists: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryResponse {
    pub memories: Vec<MemoryRow>,
    pub goals: Vec<GoalRow>,
    pub edges: Vec<Edge>,
    pub next_cursor: Option<QueryCursor>,
}

#[cfg(test)]
mod tests {
    use super::like_pattern;

    #[test]
    fn search_result_serialization_flattens_required_writer() {
        for via in [None, Some(uuid::Uuid::from_u128(2))] {
            let writer = crate::WriterAttribution {
                by: uuid::Uuid::from_u128(1),
                via,
            };
            let result = super::MemorySearchResult {
                series: uuid::Uuid::nil(),
                is_current: true,
                memory_id: crate::MemoryId::new(crate::new_memory_uuid(0)),
                owner_id: crate::OwnerId::new(uuid::Uuid::from_u128(3)),
                writer,
                kind: crate::EntityKind::Fact,
                schema_id: crate::SchemaId::new("core/agent-note-v1".into()),
                created_at: time::OffsetDateTime::UNIX_EPOCH,
                occurred_at: None,
                snippet: "stored note".into(),
                score: 1.0,
                lexical_score: 1.0,
                similarity_score: 0.0,
            };
            let wire = serde_json::to_value(&result).expect("serialized result");
            assert_eq!(wire["by"], serde_json::json!(writer.by));
            assert_eq!(wire.get("via"), Some(&serde_json::json!(writer.via)));
            assert!(wire.get("writer").is_none());
            assert_eq!(
                serde_json::from_value::<super::MemorySearchResult>(wire.clone())
                    .expect("stored writer round trips"),
                result
            );
            for field in ["by", "via"] {
                let mut missing = wire.clone();
                missing
                    .as_object_mut()
                    .expect("result object")
                    .remove(field);
                assert!(
                    serde_json::from_value::<super::MemorySearchResult>(missing).is_err(),
                    "missing {field} must refuse"
                );
            }
        }
    }

    #[test]
    fn goal_row_serialization_flattens_required_writer() {
        for via in [None, Some(uuid::Uuid::from_u128(2))] {
            let writer = crate::WriterAttribution {
                by: uuid::Uuid::from_u128(1),
                via,
            };
            let row = super::GoalRow {
                handle: crate::new_memory_uuid(0),
                id: crate::GoalId::new(crate::new_memory_uuid(0)),
                schema_id: crate::SchemaId::new("core/goal-v1".into()),
                owner: crate::OwnerId::new(uuid::Uuid::from_u128(3)),
                writer,
                title: "stored goal".into(),
                text: Some("stored prompt".into()),
                state: super::GoalState::Active,
                dependency_goal_ids: Vec::new(),
                historical_assignment: None,
                motivated_by: Vec::new(),
                evidence: Vec::new(),
                parent_handle: None,
                prerequisites: Vec::new(),
                readiness: crate::GoalReadiness::Ready,
                follows: None,
                change: crate::GoalRevisionChange::Unrecorded,
                completion: crate::GoalCompletion::undecided(),
                set_at: time::OffsetDateTime::UNIX_EPOCH,
                changed_at: time::OffsetDateTime::UNIX_EPOCH,
            };
            let wire = serde_json::to_value(&row).expect("serialized goal");
            assert_eq!(wire["by"], serde_json::json!(writer.by));
            assert_eq!(wire.get("via"), Some(&serde_json::json!(writer.via)));
            assert!(wire.get("writer").is_none());
            assert_eq!(
                serde_json::from_value::<super::GoalRow>(wire.clone())
                    .expect("stored writer round trips"),
                row
            );
            for field in ["by", "via"] {
                let mut missing = wire.clone();
                missing.as_object_mut().expect("goal object").remove(field);
                assert!(
                    serde_json::from_value::<super::GoalRow>(missing).is_err(),
                    "missing {field} must refuse"
                );
            }
        }
    }

    #[test]
    fn like_pattern_escapes_wildcards() {
        assert_eq!(like_pattern("a_b%c\\d"), "%a\\_b\\%c\\\\d%");
    }
    #[test]
    fn key_prefix_is_parsed_by_declared_type_and_equality() {
        use super::{SidecarAtom, bind_key_prefix_atom};
        use crate::KeyScalarKind;
        assert_eq!(
            bind_key_prefix_atom(
                KeyScalarKind::Text,
                &SidecarAtom::Text(uuid::Uuid::nil().to_string())
            ),
            Some(SidecarAtom::Text(uuid::Uuid::nil().to_string()))
        );
        assert!(
            bind_key_prefix_atom(
                KeyScalarKind::Uuid,
                &SidecarAtom::Text(uuid::Uuid::nil().to_string())
            )
            .is_none()
        );
        assert_eq!(
            bind_key_prefix_atom(KeyScalarKind::Text, &SidecarAtom::Text("x  ".into())),
            Some(SidecarAtom::Text("x  ".into()))
        );
        assert_eq!(
            bind_key_prefix_atom(KeyScalarKind::PaddedText, &SidecarAtom::Text("x  ".into())),
            Some(SidecarAtom::Text("x".into()))
        );
        assert_eq!(
            bind_key_prefix_atom(KeyScalarKind::I64, &SidecarAtom::I32(1)),
            Some(SidecarAtom::I64(1))
        );
        assert!(bind_key_prefix_atom(KeyScalarKind::I16, &SidecarAtom::I32(32768)).is_none());
        assert!(
            bind_key_prefix_atom(KeyScalarKind::Bool, &SidecarAtom::Text("true".into())).is_none()
        );
    }

    /// Replays `Proxiima.Query.idReadAnswers` against the method storage
    /// calls before it reads either stream.
    #[test]
    fn id_read_streams_match_ledger_vectors() {
        use super::{IdStream, QueryRequest};

        #[derive(Debug, Clone, Copy, serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum Stream {
            Memory,
            Goal,
        }

        #[derive(serde::Deserialize)]
        struct Vector {
            #[serde(rename = "in")]
            input: (bool, bool, Stream),
            out: bool,
        }

        let all: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
                .expect("generated ledger vectors");
        let rows: Vec<Vector> = serde_json::from_value(all["Proxiima.Query.idReadAnswers"].clone())
            .expect("id read vectors");
        assert!(!rows.is_empty(), "the generated rule has vectors");
        for row in rows {
            let (memories, goals, stream) = row.input;
            for by_handle in [false, true] {
                let mut req = QueryRequest::readable();
                if memories && by_handle {
                    req.memory_handles = vec![uuid::Uuid::nil()];
                } else if memories {
                    req.memory_ids = vec![crate::MemoryId::new(uuid::Uuid::nil())];
                }
                if goals {
                    req.goal_ids = vec![crate::GoalId::new(uuid::Uuid::nil())];
                }
                let stream = match stream {
                    Stream::Memory => IdStream::Memory,
                    Stream::Goal => IdStream::Goal,
                };
                assert_eq!(req.answers_stream(stream), row.out, "{:?}", row.input);
            }
        }
    }
}

#[cfg(test)]
mod search_clock_tests {
    use super::{SearchTimeBasis, stands_after_dated_turns};

    fn rows(definition: &str) -> Vec<serde_json::Value> {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
                .expect("ledger vectors are valid JSON");
        let rows = vectors[definition].as_array().expect("ledger rows");
        assert_eq!(rows.len(), 4);
        rows.clone()
    }

    #[test]
    fn stands_after_dated_turns_matches_ledger_vectors() {
        for row in rows("Proxiima.Search.standsAfterDatedTurns") {
            let [ranked, sent] = [0, 1].map(|at| row["in"][at].as_bool().expect("a flag"));
            assert_eq!(row["out"], stands_after_dated_turns(ranked, sent), "{row}");
        }
    }

    #[test]
    fn a_clock_reads_the_ledger_time() {
        let [occurrence, storing] =
            [1, 2].map(|day| time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(day));
        for row in rows("Proxiima.Query.clockTime") {
            let clock: SearchTimeBasis =
                serde_json::from_value(row["in"][0].clone()).expect("a clock");
            let occurs = row["in"][1].as_bool().expect("a flag");
            let read = clock.time_of(occurs.then_some(occurrence), storing);
            let named = if read == occurrence {
                "occurrence"
            } else {
                "storing"
            };
            assert_eq!(row["out"], named, "{row}");
        }
    }
}
