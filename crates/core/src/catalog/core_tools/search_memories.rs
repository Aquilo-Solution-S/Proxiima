//! `core/search_memories` — owner-scoped lexical/semantic/hybrid memory search.

use crate::catalog::ToolEffect;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;

use crate::EmbeddingSpace;
use crate::embedding::BoundEmbeddingClient;
use crate::engine::SearchReadRequest;
use crate::engine::row_reader::RowReader;
use crate::protocol::tool as protocol_tool;
use crate::storage_ports::other_stores::{RemoteEdge, RemoteEdgeTarget};
use crate::verbs::query::{
    EntityKind, GOAL_IS_NOT_A_SEARCH_KIND, MemorySearchRequest, SearchCursor, SearchMode,
    SearchOrder, SearchTimeBasis, SupersessionStatus, TagMatch, search_page_limit,
};
use crate::{MemoryId, MemoryKind, NextTurn, SchemaId, Tool};
use crate::{ToolCtx, ToolError};

use super::citation_of_fact::{FactCitationOutput, fact_citation_output};
use super::memory::search::{NeighborEdge, neighbor_edges_from_rows};
use super::memory::util::{MAX_TAGS, not_a_timestamp};
use super::memory_spaces::ResolvedMemorySpace;
use super::turn::{Listed, StoredTurn, Turn, TurnCopy, TurnPlace, choose, merge_copies};
use super::written_by::{Asker, WrittenBy};

const EMBEDDING_PROVIDER_UNAVAILABLE: &str =
    "semantic search unavailable: embedding provider error";
const DEFAULT_BODY_MAX_CHARS: usize = crate::MAX_TEXT_CAP_CHARS;
/// Each distinct space can cost one full storage search (Owners that share a
/// statement share one), so the space list is this tool's only per-request
/// work multiplier; cap it like every other list argument. `all_spaces` is no
/// list: the engine resolves it and bounds its own work by [`LANE_CONCURRENCY`].
const MAX_SEARCH_SPACES: usize = crate::ledger!(Proxiima.Search.spacesMax);
/// The most per-space lookups and queries one search runs at once.
const LANE_CONCURRENCY: usize = crate::ledger!(Proxiima.Search.laneConcurrency);
/// Maximum schema exclusions accepted by one search request.
pub const MAX_EXCLUDED_SCHEMA_IDS: usize = 64;

#[derive(Debug, Default)]
pub struct SearchMemoriesTool;

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SearchMemoriesMode {
    #[serde(alias = "Lexical", alias = "LEXICAL")]
    Lexical,
    #[serde(alias = "Semantic", alias = "SEMANTIC")]
    Semantic,
    #[serde(alias = "Hybrid", alias = "HYBRID")]
    Hybrid,
}

impl From<SearchMemoriesMode> for SearchMode {
    fn from(value: SearchMemoriesMode) -> Self {
        match value {
            SearchMemoriesMode::Lexical => Self::Lexical,
            SearchMemoriesMode::Semantic => Self::Semantic,
            SearchMemoriesMode::Hybrid => Self::Hybrid,
        }
    }
}

fn default_mode() -> SearchMemoriesMode {
    // `Proxiima.Search.defaultMode`.
    SearchMemoriesMode::Hybrid
}

fn bodies() -> bool {
    true
}

fn default_limit() -> u32 {
    crate::ledger!(Proxiima.Search.defaultPageSize)
}

fn default_supersession() -> SearchMemoriesSupersession {
    SearchMemoriesSupersession::HeadsOnly
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchMemoriesSupersession {
    #[serde(alias = "HeadsOnly", alias = "headsOnly", alias = "HEADS_ONLY")]
    HeadsOnly,
    #[serde(alias = "All", alias = "ALL")]
    All,
}

impl From<SearchMemoriesSupersession> for SupersessionStatus {
    fn from(value: SearchMemoriesSupersession) -> Self {
        match value {
            SearchMemoriesSupersession::HeadsOnly => Self::HeadsOnly,
            SearchMemoriesSupersession::All => Self::IncludeSuperseded,
        }
    }
}

fn search_kind<'de, D>(deserializer: D) -> Result<Option<MemoryKind>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // `Proxiima.Search.searchKind`, `Proxiima.Search.searchKind_eq_memoryKind`,
    // `Proxiima.Search.goal_is_not_a_search_kind`.
    let Some(value) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    if value.as_str() == Some(EntityKind::Goal.as_str()) {
        return Err(serde::de::Error::custom(GOAL_IS_NOT_A_SEARCH_KIND));
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SearchMemoriesArgs {
    #[schemars(
        length(min = 1, max = crate::catalog::MAX_QUERY_CHARS),
        description = "Omit to list newest first."
    )]
    pub query: Option<String>,
    #[serde(default)]
    #[schemars(description = "Defaults to hybrid. Omit for lists.")]
    pub mode: Option<SearchMemoriesMode>,
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1))]
    pub limit: u32,
    #[serde(default = "default_supersession")]
    pub supersession: SearchMemoriesSupersession,
    #[serde(default, deserialize_with = "search_kind")]
    pub kind: Option<MemoryKind>,
    #[serde(default)]
    #[schemars(description = "E.g. core/agent-note-v1.")]
    pub schema_id: Option<String>,
    #[serde(default)]
    #[schemars(length(max = MAX_EXCLUDED_SCHEMA_IDS))]
    pub exclude_schema_ids: Vec<String>,
    #[serde(default)]
    #[schemars(
        length(max = MAX_TAGS),
        description = "Trimmed and lowercased."
    )]
    pub tags: Vec<String>,
    #[serde(default)]
    pub tag_match: TagMatch,
    #[serde(default)]
    #[schemars(
        description = "Clock of since, until and recency. observed: the day it happened or was said, else the day stored; a query's window leaves out an untimed turn. created: the day stored."
    )]
    pub time_basis: SearchTimeBasis,
    #[serde(default)]
    #[schemars(description = "Inclusive RFC 3339.")]
    pub since: Option<String>,
    #[serde(default)]
    #[schemars(description = "Inclusive RFC 3339.")]
    pub until: Option<String>,
    #[serde(default, deserialize_with = "explicit_order")]
    #[schemars(
        with = "SearchOrder",
        description = "Defaults to relevance with a query and recency otherwise."
    )]
    pub order: Option<SearchOrder>,
    #[serde(default)]
    #[schemars(description = "Raw query score, 0 to 1.")]
    pub min_score: Option<f32>,
    #[serde(default)]
    #[schemars(description = "Hybrid queries only, 0 to 1.")]
    pub semantic_weight: Option<f32>,
    #[serde(default)]
    #[schemars(description = "One hop. All includes reads.")]
    pub neighbor_edges: crate::NeighborEdges,
    /// Whether the hits carry their bodies. A store of an older release
    /// sends it. The schema leaves it out: agents who read of it there send
    /// it to `core_recall` too, which refuses it.
    #[serde(default = "bodies")]
    #[schemars(skip)]
    pub include_body: bool,
    #[serde(default)]
    #[schemars(range(min = 1), description = "Of each hit. Default and maximum 8000.")]
    pub body_max_chars: Option<usize>,
    #[serde(default)]
    #[schemars(
        length(max = MAX_SEARCH_SPACES),
        description = "If none, the host chooses."
    )]
    pub spaces: Vec<String>,
    #[serde(default)]
    #[schemars(description = "All readable. Omit spaces.")]
    pub all_spaces: bool,
    #[serde(default)]
    #[schemars(description = "Use next_cursor with unchanged inputs.")]
    pub cursor: Option<String>,
    #[serde(default)]
    #[schemars(description = "Skip newest rows in local lists.")]
    pub skip: u32,
    /// Stores to search. Left out of the static schema: a deployment with
    /// an other-stores port renders it per caller
    /// ([`super::render_stores`]); without one only this store's number is accepted.
    #[serde(default)]
    #[schemars(skip)]
    pub stores: Option<Vec<u16>>,
}

fn explicit_order<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<SearchOrder>, D::Error> {
    SearchOrder::deserialize(deserializer).map(Some)
}

impl SearchMemoriesArgs {
    /// Resolve omission before routing, ordering or binding a cursor
    /// (`Proxiima.Search.effectiveOrder`).
    fn order(&self) -> SearchOrder {
        self.order.unwrap_or(if self.query.is_some() {
            SearchOrder::Relevance
        } else {
            SearchOrder::Recency
        })
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchMemoriesOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<SearchMode>,
    pub degraded_to_lexical: bool,
    /// `score`: every result's `score` is on one scale. `rank`: the
    /// searched spaces were scored on different scales — Owners embedded
    /// by different models, or some searched lexically — so a `score`
    /// compares only within its `space`, and relevance order interleaves
    /// the spaces by rank.
    pub ranking: SearchRanking,
    pub memories: Vec<SearchMemoryOutput>,
    /// What was left out and how to read it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted: Vec<String>,
    /// The conversation turns that match a `query`, apart from `memories`, so
    /// that no turn takes a memory's place. On the first page of a search that
    /// names no `schema_id` and whose filters admit turns. Absent otherwise: a
    /// listing, and a search that names the turns' `schema_id`, answer turns in
    /// `memories`, and a later page answers none
    /// (`Proxiima.Query.turnPlace`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversations: Option<SearchConversations>,
    /// One-hop edges of the hits in either list.
    pub neighbor_edges: Vec<NeighborEdge>,
    /// Opaque continuation token for the next page. Present whenever
    /// `has_more` is `true`, including empty pages from bounded recency scans
    /// whose scanned window fell below `min_score` — callers should keep
    /// paging with `next_cursor` until `has_more` is `false`.
    pub next_cursor: Option<String>,
    /// `true` when a local continuation is available. If the relevance depth
    /// limit prevents one, `omitted` explains how to restart.
    /// A bounded recency scan with `min_score` can return
    /// an empty `memories` list with `has_more = true` and a `next_cursor` to
    /// advance past the scanned window.
    pub has_more: bool,
    /// Present when other stores were searched: each that did not answer,
    /// as `{store, why}`. Their hits are missing; the rest is returned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unanswered: Option<Vec<UnansweredStore>>,
    /// `true` when other stores are wired but their list did not answer
    /// (failed or timed out): the search ran on this store only, and other
    /// stores' hits are missing. Retry for a complete page. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory_unanswered: Option<bool>,
    /// The space keys of `all_spaces` a semantic search left out, because
    /// each has no embedding route to search it by
    /// (`Proxiima.Search.unroutedSemanticSpace`). Their memories in this
    /// store are missing from every page; the other spaces were searched.
    /// Absent when none was left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsearched_spaces: Vec<String>,
}

/// The turns of a search that stand apart from its memories.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchConversations {
    /// At most `limit`, and never more than
    /// `Proxiima.Search.conversationHitsMax`, in the request's `order`. Each
    /// message once, its other turns in `copies`.
    pub turns: Vec<SearchMemoryOutput>,
    /// Whether more turns matched than are shown. Pass the turns' `schema_id`
    /// to page them.
    pub has_more: bool,
}

/// One other store that did not answer, and the port or deadline error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnansweredStore {
    /// Store number.
    pub store: u16,
    /// The remote port's error, or the deadline error on timeout. Search
    /// reports in `omitted` when a long reason had to be shortened.
    pub why: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SearchRanking {
    Score,
    Rank,
}

/// A score with three significant digits: it says how near two hits are, not which
/// stands first. An `f32` turned into a JSON number
/// spells the nearest `f64`: 17 digits that a reader pays for and cannot use.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde hands a field to its serializer by reference"
)]
fn three_digits<S: serde::Serializer>(score: &f32, serializer: S) -> Result<S::Ok, S::Error> {
    let short: f64 = format!("{score:.2e}")
        .parse()
        .map_err(serde::ser::Error::custom)?;
    serializer.serialize_f64(short)
}

/// One hit of a search. It says each thing once: a field another one speaks for is
/// absent, and so is one that has nothing to say.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchMemoryOutput {
    /// The UUID of this version.
    pub memory: uuid::Uuid,
    /// Authorized exact-version read, using a one-item batch when necessary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// The series every version of this memory shares. Present where the search
    /// asked for older versions too (`supersession: all`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<uuid::Uuid>,
    /// Whether this version is the head of its series as the caller sees it.
    /// A version a Goal publishes to the caller is its head for that caller,
    /// though the owner reads a newer one. Present where `series` is; a search
    /// for the newest versions answers heads only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_current: Option<bool>,
    /// The space it is in, which is its owner: `current` is the session's own,
    /// and the key of another one is the owner's UUID.
    pub space: String,
    /// Present where somebody else wrote it, so that its "I" and "my" are not
    /// the caller's. Absent on the caller's own words and in their own space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_by: Option<WrittenBy>,
    /// Who wrote it, where that is not the owner of its space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<uuid::Uuid>,
    pub kind: crate::EntityKind,
    pub schema_id: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schemars(with = "String")]
    pub created_at: time::OffsetDateTime,
    /// When the observation occurred (a backdated import's `observed_at`).
    /// Absent where that is when it was stored, `created_at`, or when the turn
    /// was said, `turn.said_at`, and on a memory without such a time.
    /// Used for recency unless `time_basis=created`.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    pub occurred_at: Option<time::OffsetDateTime>,
    /// The start of its text, without the `title`. Absent where `body` says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    /// The memory's display title. Absent when the payload has none, and on a
    /// turn, which begins with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Who said a conversation turn, where, with which tool and when. If the
    /// turn cannot fit, `omitted` directs the caller to the exact version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<Turn>,
    /// On a turn a query found: the first line of the turn after it in its
    /// conversation, so that a question shows its answer. Absent when no
    /// readable turn follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_turn: Option<NextTurn>,
    /// Where `next_turn` is the agent's: the first line of the next turn the
    /// person said, so that a suggestion shows what they made of it. Absent
    /// when they said no more, and on a hit from another store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_reply: Option<String>,
    /// On an agent's turn: the first line of what the person said last before
    /// it, so that a confirmation shows what it confirms. Absent when they said
    /// nothing before it, and on a hit from another store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replies_to: Option<String>,
    /// On a decision of this store: the resource that reads the sentences it
    /// rests on and the version it replaced. Absent on every other memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// Mode score. Local lexical and semantic searches retain their raw scores;
    /// hybrid and federated relevance searches use reciprocal ranks
    /// (`Proxiima.Search.rankOffset`, k=20), comparable within this result list.
    #[serde(serialize_with = "three_digits")]
    pub score: f32,
    /// Raw lexical score before hybrid rank fusion.
    #[serde(serialize_with = "three_digits")]
    pub lexical_score: f32,
    /// Raw best-chunk cosine in `0..=1` before hybrid rank fusion.
    #[serde(serialize_with = "three_digits")]
    pub similarity_score: f32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// `true` when the character or answer byte limit shortened this body. Absent
    /// when `body` is whole, or was not asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_truncated: Option<bool>,
    /// Present when other stores were searched: the issuing store's number.
    /// `memory` retains the hit's original UUID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<u16>,
    /// The object this Fact cites, as `core_fact` `citation_of_fact` reads
    /// it; absent for a Fact that cites none and for every Abstraction and
    /// Perspective.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub citation: Option<FactCitationOutput>,
    /// On a turn that stands for one message stored more than once, as a
    /// forked conversation leaves it: the other turns, by admission. Absent
    /// when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copies: Vec<TurnCopy>,
}

/// A memory a search found, whole. Its fields are explained on
/// [`SearchMemoryOutput`], the answer that says each thing of it once.
#[derive(Debug)]
pub(super) struct FoundMemory {
    pub(super) memory: uuid::Uuid,
    pub(super) series: uuid::Uuid,
    pub(super) is_current: bool,
    pub(super) space: String,
    pub(super) owner: uuid::Uuid,
    pub(super) written_by: Option<WrittenBy>,
    pub(super) by: uuid::Uuid,
    pub(super) via: Option<uuid::Uuid>,
    pub(super) kind: crate::EntityKind,
    pub(super) schema_id: String,
    pub(super) created_at: time::OffsetDateTime,
    pub(super) occurred_at: Option<time::OffsetDateTime>,
    pub(super) snippet: String,
    pub(super) title: Option<String>,
    pub(super) turn: Option<Turn>,
    pub(super) next_turn: Option<NextTurn>,
    pub(super) person_reply: Option<String>,
    pub(super) replies_to: Option<String>,
    pub(super) why: Option<String>,
    pub(super) score: f32,
    pub(super) lexical_score: f32,
    pub(super) similarity_score: f32,
    pub(super) tags: Vec<String>,
    pub(super) body: Option<String>,
    pub(super) body_truncated: bool,
    pub(super) store: Option<u16>,
    pub(super) citation: Option<FactCitationOutput>,
    pub(super) copies: Vec<TurnCopy>,
}

/// The conversation turns a question found, whole.
#[derive(Debug)]
pub(super) struct FoundTurns {
    pub(super) turns: Vec<FoundMemory>,
    pub(super) has_more: bool,
}

impl FoundMemory {
    /// What a search answers of it: each thing once. The versions of a series
    /// are told apart where the search asked for all of them.
    fn said_once(self, asked: SearchMemoriesSupersession) -> SearchMemoryOutput {
        let versions = matches!(asked, SearchMemoriesSupersession::All);
        let millisecond =
            |at: time::OffsetDateTime| at.unix_timestamp_nanos().div_euclid(1_000_000);
        let told = self.turn.as_ref().and_then(|turn| turn.said_at);
        let told = [Some(self.created_at), told].map(|at| at.map(millisecond));
        let title = self.title.filter(|_| self.turn.is_none());
        // A snippet is cut from the searched text: the body, in some schemas
        // with the title before it and the tags after its last word.
        let whole = self.body.is_some() && !self.body_truncated;
        let tags = if whole { &self.tags[..] } else { &[] };
        let say_it = |title: Option<&str>| {
            let texts = title.into_iter().chain(self.body.as_deref());
            let texts = texts.chain(tags.iter().map(String::as_str));
            begin_with(texts.flat_map(str::split_whitespace), &self.snippet)
        };
        let snippet = (!say_it(title.as_deref()) && !say_it(None))
            .then(|| after_title(&self.snippet, title.as_deref()).to_owned());
        SearchMemoryOutput {
            memory: self.memory,
            uri: None,
            series: versions.then_some(self.series),
            is_current: versions.then_some(self.is_current),
            space: self.space,
            written_by: self.written_by,
            by: (self.by != self.owner).then_some(self.by),
            via: self.via,
            kind: self.kind,
            schema_id: self.schema_id,
            created_at: self.created_at,
            occurred_at: self
                .occurred_at
                .filter(|at| !told.contains(&Some(millisecond(*at)))),
            snippet,
            title,
            turn: self.turn,
            next_turn: self.next_turn,
            person_reply: self.person_reply,
            replies_to: self.replies_to,
            why: self.why,
            score: self.score,
            lexical_score: self.lexical_score,
            similarity_score: self.similarity_score,
            tags: self.tags,
            body: self.body,
            body_truncated: self.body_truncated.then_some(true),
            store: self.store,
            citation: self.citation,
            copies: self.copies,
        }
    }
}

/// The text of a `snippet` that begins with the `title`, as a whole word.
fn after_title<'a>(snippet: &'a str, title: Option<&str>) -> &'a str {
    let rest = title.and_then(|title| snippet.strip_prefix(title));
    match rest.map(|rest| (rest, rest.trim_start())) {
        Some((rest, text)) if rest.is_empty() || text.len() < rest.len() => text,
        _ => snippet,
    }
}

/// Whether the words `said` begin with those of `start`, the last of which may be cut.
fn begin_with<'a>(mut said: impl Iterator<Item = &'a str>, start: &str) -> bool {
    let mut words = start.split_whitespace().peekable();
    while let Some(word) = words.next() {
        let last = words.peek().is_none();
        let same = |said: &str| said == word || (last && said.starts_with(word));
        if !said.next().is_some_and(same) {
            return false;
        }
    }
    true
}

impl Tool for SearchMemoriesTool {
    const NAME: &'static str = protocol_tool::CORE_SEARCH_MEMORIES;
    const OPEN_WORLD: bool = true;
    const TITLE: &'static str = "Search memories";
    const DESCRIPTION: &'static str = concat!(
        "Search memories by text, or omit query to list newest first. Filter by kind/schema/tag/time/space. Latest versions unless supersession=all. At most ",
        crate::ledger!(Proxiima.Search.pageSizeMax),
        ", or ",
        crate::ledger!(Proxiima.Search.listingPageSizeMax),
        " in a listing. Pages can be shorter to fit ",
        crate::ledger!(Proxiima.Search.answerBytesMax),
        " JSON bytes. Pass next_cursor as cursor. Read each uri for full text. Counts at proxiima://memories/counts?space=<key>. Compare scores within this list (ranking=rank within each space). A query previews conversations separately. Page them with schema_id core/utterance-v1. Cite the tool and day (said_at) where known. Read on at proxiima://conversation?from=<memory>."
    );
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::ReadOnly);
    // `stores` is rendered per caller (see `core_tools::render_stores`),
    // `include_body` for none.
    const CALLER_RENDERED_FIELDS: &'static [&'static str] = &["include_body", "stores"];
    type Args = SearchMemoriesArgs;
    type Output = SearchMemoriesOutput;

    fn call(
        ctx: ToolCtx,
        mut args: SearchMemoriesArgs,
    ) -> BoxFuture<'static, Result<SearchMemoriesOutput, ToolError>> {
        Box::pin(async move {
            let query = args
                .query
                .as_deref()
                .map(crate::validate_search_query)
                .transpose()?;
            validate_listing_args(&args, query.is_some())?;
            validate_skip(&args, query.is_some())?;
            validate_score_args(&args)?;
            validate_body_max_chars(args.body_max_chars)?;
            crate::reject_zero_limit(Some(args.limit))?;
            validate_list_caps(&args)?;
            // Fold the filter the way the write side folds a stored tag, and
            // before anything reads `args.tags`: both the storage request and
            // the cursor fingerprint consume it, and a cursor must rebind to
            // the same query whichever spelling the caller sent.
            fold_tag_filter(&mut args.tags);
            // Read before any store is asked, so that a bad bound reaches none.
            let place = conversations::turns_answered_in(&args, query.is_some());
            let since = parse_rfc3339(args.since.as_deref(), "since")?;
            let until = parse_rfc3339(args.until.as_deref(), "until")?;

            let stores = search_stores(&ctx, &args).await?;
            if !stores.route.local && args.cursor.is_some() {
                return Err(ToolError::InvalidInput(
                    "cursor: a search of other stores only has no next page".into(),
                ));
            }
            // `Proxiima.Query.asksRemoteStores`.
            let remote_service = stores
                .service
                .as_deref()
                .filter(|_| !stores.route.remotes.is_empty() && args.cursor.is_none());
            let (mut spaces, authorized) = resolve_search_spaces(&ctx, &args).await?;
            let turn_search = match place {
                TurnPlace::Conversations => Some(conversations::TurnSearch::of(
                    &args,
                    conversations::SEARCH_TURNS,
                )),
                TurnPlace::Memories | TurnPlace::Absent => None,
            };
            // A named schema already leaves the turns out.
            if place.excluded_from_memories() && args.schema_id.is_none() {
                conversations::exclude_turns(&mut args.exclude_schema_ids);
            }
            let mut page = if stores.route.local {
                // The local search consumes its spaces; a remote ask keeps a copy.
                let local_spaces = if remote_service.is_some() {
                    spaces.clone()
                } else {
                    std::mem::take(&mut spaces)
                };
                search_local(
                    &ctx,
                    &args,
                    turn_search.as_ref(),
                    place == TurnPlace::Memories,
                    query,
                    since,
                    until,
                    local_spaces,
                    authorized,
                )
                .await?
            } else {
                Page {
                    asker: Asker::of(&ctx),
                    local: None,
                    omitted_remote: answer::RemoteOmissions::default(),
                    edges: StoreEdges::default(),
                    memories: Vec::new(),
                    turns: turn_search.as_ref().map(|_| OnlyPage::default()),
                    output: remote_only_output(&args, query.is_some()),
                }
            };
            if stores.inventory_unanswered {
                page.output.inventory_unanswered = Some(true);
                page.output.unanswered = Some(Vec::new());
            }
            if let Some(service) = remote_service {
                let remote = remote_search(&args, query, spaces, since, until);
                let remote_turns = turn_search.map(|turns| {
                    let request = crate::storage_ports::other_stores::RemoteSearch {
                        limit: turns.args.limit,
                        schema_id: turns.args.schema_id,
                        exclude_schema_ids: turns.args.exclude_schema_ids,
                        ..remote.clone()
                    };
                    (request, turns.shown)
                });
                page.ask_stores(&ctx, service, &stores.route.remotes, &remote, remote_turns)
                    .await;
            }
            page.answer(&ctx, &args).await
        })
    }
}

/// The question another store is asked for the same request.
fn remote_search(
    args: &SearchMemoriesArgs,
    query: Option<&str>,
    spaces: Vec<super::memory_spaces::ResolvedMemorySpace>,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
) -> crate::storage_ports::other_stores::RemoteSearch {
    crate::storage_ports::other_stores::RemoteSearch {
        query: query.map(str::to_owned),
        spaces,
        limit: search_page_limit(args.limit, query),
        kind: args.kind.map(EntityKind::from),
        schema_id: args.schema_id.clone(),
        // The caller's own list may be full already. Then the turns' schema,
        // the last one, stays unsaid, and `merge_store_hits` leaves them out
        // and names the store.
        exclude_schema_ids: args
            .exclude_schema_ids
            .iter()
            .take(MAX_EXCLUDED_SCHEMA_IDS)
            .cloned()
            .collect(),
        tags: args.tags.clone(),
        tag_match: args.tag_match,
        mode: query.as_ref().map_or(SearchMode::Lexical, |_| {
            args.mode.unwrap_or_else(default_mode).into()
        }),
        time_basis: args.time_basis,
        since,
        until,
        order: args.order(),
        supersession: SupersessionStatus::from(args.supersession),
        min_score: args.min_score,
        semantic_weight: args.semantic_weight,
        include_body: args.include_body,
        body_max_chars: effective_body_max_chars(args.body_max_chars),
        neighbor_edges: args.neighbor_edges,
    }
}

/// One entry of a search's answer.
type Hit = Listed<FoundMemory>;

/// Hits with no page after them, as the turns that stand apart are.
#[derive(Default)]
struct OnlyPage {
    hits: Vec<Hit>,
    has_more: bool,
}

impl OnlyPage {
    /// Every memory the hits show or name as a copy.
    fn memories(&self) -> std::collections::HashSet<uuid::Uuid> {
        self.hits.iter().flat_map(hit_memories).collect()
    }

    fn cut(&mut self, shown: u32) {
        let shown = usize::try_from(shown).unwrap_or(usize::MAX);
        self.has_more |= self.hits.len() > shown;
        self.hits.truncate(shown);
    }

    /// The rows of two questions in turn, this one's first: their scores are on
    /// two scales (`Proxiima.Search.recallWordings`). A series both found stands
    /// once, at its better place and by its newer version: one may have come
    /// between the two reads.
    fn in_turn_with(self, other: Self) -> Self {
        let has_more = self.has_more || other.has_more;
        let (mut own, mut other) = (self.hits.into_iter(), other.hits.into_iter());
        let turns = std::iter::from_fn(|| match (own.next(), other.next()) {
            (None, None) => None,
            (own, other) => Some(own.into_iter().chain(other)),
        });
        let mut places = std::collections::HashMap::new();
        let mut hits: Vec<Hit> = Vec::new();
        for hit in turns.flatten() {
            let place = *places.entry(hit.shown().series).or_insert(hits.len());
            match hits.get_mut(place) {
                None => hits.push(hit),
                Some(found) if found.shown().memory < hit.shown().memory => *found = hit,
                Some(_) => {}
            }
        }
        Self { hits, has_more }
    }

    /// Where `shared` lists messages: each at the place of its best copy.
    fn each_message_once(mut self, shared: &StatementShared<'_>) -> Self {
        if shared.merges_copies {
            self.hits = merge_copies(self.hits);
        }
        self
    }

    /// As [`Self::cut`], but words said again leave their place to other ones. Returns
    /// what it passes over.
    fn choose(&mut self, shown: u32) -> Vec<Hit> {
        let shown = usize::try_from(shown).unwrap_or(usize::MAX);
        self.has_more |= self.hits.len() > shown;
        let (chosen, passed_over) = choose(std::mem::take(&mut self.hits), shown);
        self.hits = chosen;
        passed_over
    }
}

/// An answer in the making: `output` without its lists, whose entries still
/// know the turns they stand for.
struct Page {
    asker: Asker,
    local: Option<answer::LocalPage>,
    omitted_remote: answer::RemoteOmissions,
    edges: StoreEdges,
    memories: Vec<Hit>,
    turns: Option<OnlyPage>,
    output: SearchMemoriesOutput,
}

impl Page {
    /// Names a store whose answer is missing or not whole, once.
    fn name_unanswered(&mut self, store: u16, why: String) {
        let named = self.output.unanswered.get_or_insert_default();
        if named.iter().all(|named| named.store != store) {
            named.push(UnansweredStore { store, why });
        }
    }

    /// Adds every other store's hits. `turns` is the question for the turns
    /// that stand apart, and the most of them the answer shows.
    async fn ask_stores(
        &mut self,
        ctx: &ToolCtx,
        service: &crate::storage_ports::other_stores::OtherStoresService,
        remotes: &[u16],
        request: &crate::storage_ports::other_stores::RemoteSearch,
        turns: Option<(crate::storage_ports::other_stores::RemoteSearch, u32)>,
    ) {
        let local_number = ctx.engine().store_number();
        let ((answered, unanswered), turn_answers) = futures::future::join(
            super::other_stores::search_remotes(ctx, service, remotes, request),
            futures::future::OptionFuture::from(turns.as_ref().map(|(turns, _)| {
                super::other_stores::search_remotes(ctx, service, remotes, turns)
            })),
        )
        .await;
        self.output.unanswered = Some(Vec::new());
        for (store, why) in unanswered {
            self.name_unanswered(store, why);
        }
        merge_store_hits(self, answered, request, local_number);
        if let (Some((request, shown)), Some((answered, failed))) = (turns, turn_answers) {
            for (store, why) in failed {
                self.name_unanswered(store, why);
            }
            merge_store_turns(self, answered, &request, shown, local_number);
        }
    }

    /// The page a search that `asked` for these versions answers.
    fn said_once(self, asked: SearchMemoriesSupersession) -> SaidPage {
        let said = |hits: Vec<Hit>| -> Vec<Listed<SearchMemoryOutput>> {
            hits.into_iter()
                .map(|hit| hit.map(|found| found.said_once(asked)))
                .collect()
        };
        let conversations = self.turns.map(|turns| SearchConversations {
            turns: with_copies(said(turns.hits)).collect(),
            has_more: turns.has_more,
        });
        SaidPage {
            local: self.local,
            omitted_remote: self.omitted_remote,
            edges: self.edges,
            memories: said(self.memories),
            output: SearchMemoriesOutput {
                conversations,
                ..self.output
            },
        }
    }
}

/// A [`Page`] as its caller reads it, each hit said once, while it is cut to the size
/// of an answer.
struct SaidPage {
    local: Option<answer::LocalPage>,
    omitted_remote: answer::RemoteOmissions,
    edges: StoreEdges,
    memories: Vec<Listed<SearchMemoryOutput>>,
    output: SearchMemoriesOutput,
}

impl SaidPage {
    fn project_edges(&mut self, ctx: &ToolCtx) {
        if self.edges.local.is_empty() && self.edges.remote.is_empty() {
            return;
        }
        let local = ctx.engine().store_number();
        let mut surviving = std::collections::HashSet::new();
        for hit in &self.memories {
            let store = hit.shown().store.unwrap_or(local);
            surviving.extend(hit_memories(hit).map(|id| (store, id)));
        }
        for turn in self
            .output
            .conversations
            .iter()
            .flat_map(|list| &list.turns)
        {
            let store = turn.store.unwrap_or(local);
            surviving.insert((store, turn.memory));
            surviving.extend(turn.copies.iter().map(|copy| (store, copy.memory)));
        }
        self.output.neighbor_edges = self.edges.project(ctx, &surviving);
    }

    fn finish(mut self) -> SearchMemoriesOutput {
        self.output.memories = with_copies(self.memories).collect();
        self.output
    }
}

/// The memory a hit shows and the copies it names, joined here or by the
/// store that answered it.
fn hit_memories<T: Named>(hit: &Listed<T>) -> impl Iterator<Item = uuid::Uuid> + '_ {
    let joined_there = hit.shown().copies().iter().map(|copy| copy.memory);
    std::iter::once(hit.shown().memory())
        .chain(hit.copied_memories())
        .chain(joined_there)
}

/// Each hit with the copies of it that were joined here.
fn with_copies<T: Named>(hits: Vec<Listed<T>>) -> impl Iterator<Item = T> {
    hits.into_iter().map(|hit| {
        let (mut shown, copies) = hit.into_parts();
        shown.copies_mut().extend(copies);
        shown
    })
}

/// What names a hit, as it was found and as it is answered.
trait Named {
    fn memory(&self) -> uuid::Uuid;
    fn store(&self) -> Option<u16>;
    fn copies(&self) -> &[TurnCopy];
    fn copies_mut(&mut self) -> &mut Vec<TurnCopy>;
}

macro_rules! named {
    ($hit:ty) => {
        impl Named for $hit {
            fn memory(&self) -> uuid::Uuid {
                self.memory
            }
            fn store(&self) -> Option<u16> {
                self.store
            }
            fn copies(&self) -> &[TurnCopy] {
                &self.copies
            }
            fn copies_mut(&mut self) -> &mut Vec<TurnCopy> {
                &mut self.copies
            }
        }
    };
}
named!(FoundMemory);
named!(SearchMemoryOutput);

async fn search_stores(
    ctx: &ToolCtx,
    args: &SearchMemoriesArgs,
) -> Result<super::other_stores::SearchStores, ToolError> {
    let stores = args.stores.as_deref();
    if args.skip > 0 {
        // The other stores' search has no such place to start.
        super::other_stores::only_here(ctx, "skip", stores)
    } else {
        super::other_stores::route_search(ctx, stores, args.schema_id.as_deref()).await
    }
}

/// A copy occupies a storage position, but no additional place in its
/// store's ranked list. The message it copies can precede other messages.
struct LocalCopy {
    /// Number of distinct local messages up to this row in storage order.
    after: usize,
    /// Rank of the message this row copies, starting at zero.
    message: usize,
    row: Hit,
}

impl LocalCopy {
    /// Rank messages by their first appearance (`Causa.placeTurn`). As in
    /// `merge_copies`, a row must copy every member of the chosen message.
    fn separate(rows: Vec<Hit>) -> (Vec<Hit>, Vec<Self>) {
        let mut messages: Vec<Hit> = Vec::new();
        let mut copies: Vec<Self> = Vec::new();
        for row in rows {
            let rank = messages.iter().enumerate().position(|(rank, first)| {
                first.holds(&row)
                    && copies
                        .iter()
                        .all(|copy| copy.message != rank || copy.row.holds(&row))
            });
            if let Some(message) = rank {
                copies.push(Self {
                    after: messages.len(),
                    message,
                    row,
                });
            } else {
                messages.push(row);
            }
        }
        (messages, copies)
    }

    /// Restore the raw local prefix before measuring bytes or issuing a
    /// cursor. A copy after a displaced message stays on the next page.
    fn restore(copies: Vec<Self>, hits: &mut Vec<Hit>, local: u16) {
        if copies.is_empty() {
            return;
        }
        let mut copies = copies.into_iter().peekable();
        let mut scores = Vec::new();
        for hit in std::mem::take(hits) {
            if hit.shown().store == Some(local) {
                scores.push(hit.shown().score);
            }
            hits.push(hit);
            while let Some(mut copy) = copies.next_if(|copy| copy.after == scores.len()) {
                // The earliest admission may become the displayed hit.
                copy.row.shown_mut().store = Some(local);
                copy.row.shown_mut().score = scores[copy.message];
                hits.push(copy.row);
            }
        }
    }
}

/// Other stores answer only on page one. The local cursor is bound after
/// this merge, so each local hit displaced here still has its place later.
fn merge_store_hits(
    page: &mut Page,
    mut answered: Vec<(u16, crate::storage_ports::other_stores::RemoteSearchResult)>,
    request: &crate::storage_ports::other_stores::RemoteSearch,
    local_number: u16,
) {
    if page.turns.is_some() {
        for (store, result) in &mut answered {
            let sent = result.hits.len();
            result
                .hits
                .retain(|hit| !conversations::is_turns(&hit.schema_id));
            if result.hits.len() < sent {
                let why = "conversation turns took places of its memories: \
                           `exclude_schema_ids` did not leave them out";
                page.name_unanswered(*store, why.into());
            }
        }
    }
    let local = std::mem::take(&mut page.memories);
    let (local, copies) = if page.local.as_ref().is_some_and(|local| local.merges_copies) {
        LocalCopy::separate(local)
    } else {
        (local, Vec::new())
    };
    page.memories = fuse_store_hits(page, local, answered, request, local_number);
    page.omitted_remote.cut(
        &mut page.memories,
        usize::try_from(request.limit).unwrap_or(usize::MAX),
        local_number,
    );
    LocalCopy::restore(copies, &mut page.memories, local_number);
    page.output.ranking = if page.output.mode.is_none() {
        SearchRanking::Score
    } else {
        SearchRanking::Rank
    };
}

/// [`merge_store_hits`] for the turns that stand apart, cut to `shown`. A
/// store that filled its list, copies counted, may hold more.
fn merge_store_turns(
    page: &mut Page,
    answered: Vec<(u16, crate::storage_ports::other_stores::RemoteSearchResult)>,
    request: &crate::storage_ports::other_stores::RemoteSearch,
    shown: u32,
    local_number: u16,
) {
    let mut turns = page.turns.take().unwrap_or_default();
    let full = usize::try_from(request.limit).unwrap_or(usize::MAX);
    turns.has_more |= answered.iter().any(|(_, result)| {
        let read: usize = result.hits.iter().map(|hit| 1 + hit.copies.len()).sum();
        read >= full
    });
    turns.hits = fuse_store_hits(page, turns.hits, answered, request, local_number);
    for hit in turns
        .hits
        .iter()
        .skip(usize::try_from(shown).unwrap_or(usize::MAX))
    {
        page.omitted_remote.dropped(hit.shown(), local_number);
    }
    turns.cut(shown);
    page.turns = Some(turns);
}

/// One list of every store's hits in the request's order, uncut. A turn that
/// its store sent without `turn` is left out and the store named, so a hit
/// without `turn` is no turn.
fn fuse_store_hits(
    page: &mut Page,
    local: Vec<Hit>,
    answered: Vec<(u16, crate::storage_ports::other_stores::RemoteSearchResult)>,
    request: &crate::storage_ports::other_stores::RemoteSearch,
    local_number: u16,
) -> Vec<Hit> {
    let mut lists = vec![
        local
            .into_iter()
            .map(|mut hit| {
                hit.shown_mut().store = Some(local_number);
                hit
            })
            .collect::<Vec<_>>(),
    ];
    for (store, mut result) in answered {
        let sent = result.hits.len();
        result
            .hits
            .retain(|hit| hit.turn.is_some() || !conversations::is_turns(&hit.schema_id));
        if result.hits.len() < sent {
            page.name_unanswered(store, "it sent conversation turns without `turn`".into());
        }
        page.output.degraded_to_lexical |= result.degraded_to_lexical;
        if request.neighbor_edges.is_enabled() {
            page.edges
                .remote
                .extend(result.neighbor_edges.into_iter().map(|edge| (store, edge)));
        }
        lists.push(
            result
                .hits
                .into_iter()
                .map(|hit| {
                    Listed::new(remote_hit_output(
                        page.asker,
                        store,
                        hit,
                        request.include_body,
                        request.body_max_chars,
                    ))
                })
                .collect(),
        );
    }
    let mut merged = crate::storage_ports::other_stores::rrf_merge(lists);
    match request.order {
        SearchOrder::Relevance => {}
        SearchOrder::Recency => {
            merged.sort_by_key(|(hit, _)| {
                let hit = hit.shown();
                let at = request.time_of(hit.turn.as_ref(), hit.occurred_at, hit.created_at);
                std::cmp::Reverse((at, hit.memory))
            });
        }
    }
    let ranked = page.output.mode.is_some();
    merged
        .into_iter()
        .map(|(mut hit, score)| {
            hit.shown_mut().score = if ranked { score } else { 0.0 };
            hit
        })
        .collect()
}

fn remote_hit_output(
    asker: Asker,
    store: u16,
    hit: crate::storage_ports::other_stores::RemoteHit,
    include_body: bool,
    body_max_chars: usize,
) -> FoundMemory {
    let (body, body_truncated) = match hit.body.filter(|_| include_body) {
        Some(body) => {
            let (text, cut_here) = truncate_body(&body.text, body_max_chars);
            (Some(text), body.truncated || cut_here)
        }
        None => (None, false),
    };
    FoundMemory {
        memory: hit.handle,
        series: hit.series,
        is_current: hit.is_current,
        // As a read of another store's memory reports it: the owner's UUID.
        space: hit.owner.to_string(),
        owner: hit.owner.into_inner(),
        written_by: asker.written_by(hit.kind, hit.owner, hit.writer.by),
        by: hit.writer.by,
        via: hit.writer.via,
        kind: hit.kind,
        schema_id: hit.schema_id,
        created_at: hit.created_at,
        occurred_at: hit.occurred_at,
        snippet: hit.snippet,
        title: hit.title,
        turn: hit.turn,
        // Cut here too: another store's line is read where it enters.
        next_turn: hit
            .next_turn
            .map(|next| NextTurn::of(next.speaker, &next.line)),
        // Another store names the next line alone.
        person_reply: None,
        replies_to: None,
        why: None,
        score: 0.0,
        lexical_score: 0.0,
        similarity_score: 0.0,
        tags: hit.tags,
        body,
        body_truncated,
        store: Some(store),
        citation: hit.citation.as_ref().map(fact_citation_output),
        copies: hit.copies,
    }
}

/// The page of a search that asks only other stores: nothing local to list,
/// so the remote hits are merged into an empty one.
fn remote_only_output(args: &SearchMemoriesArgs, has_query: bool) -> SearchMemoriesOutput {
    SearchMemoriesOutput {
        mode: has_query.then(|| args.mode.unwrap_or_else(default_mode).into()),
        degraded_to_lexical: false,
        ranking: if has_query {
            SearchRanking::Rank
        } else {
            SearchRanking::Score
        },
        memories: Vec::new(),
        omitted: Vec::new(),
        conversations: None,
        neighbor_edges: Vec::new(),
        next_cursor: None,
        has_more: false,
        unanswered: None,
        inventory_unanswered: None,
        unsearched_spaces: Vec::new(),
    }
}

/// This store's page of one search: every Owner lane, merged. `turn_search`
/// runs over the same lanes, beside it.
#[allow(clippy::too_many_lines)] // one page in order: plan, run, degrade, page, name the left-out spaces
#[allow(clippy::too_many_arguments)]
async fn search_local(
    ctx: &ToolCtx,
    args: &SearchMemoriesArgs,
    turn_search: Option<&conversations::TurnSearch>,
    turns_in_memories: bool,
    query: Option<&str>,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    spaces: Vec<ResolvedMemorySpace>,
    authorized: std::collections::HashMap<crate::OwnerId, crate::engine::AuthorizedSearchOwner>,
) -> Result<Page, ToolError> {
    use tracing::Instrument as _;
    let span = tracing::debug_span!(target: "proxiima::stage_timing", "memory_search",
        search = %uuid::Uuid::now_v7(), work = "query");
    let mode = query.map_or(SearchMode::Lexical, |_| {
        args.mode.unwrap_or_else(default_mode).into()
    });
    let routed_query = query.is_some() && !matches!(mode, SearchMode::Lexical);
    let degraded_fp = (routed_query && matches!(mode, SearchMode::Hybrid))
        .then(|| degraded_hybrid_fingerprint(query, args, since, until, &spaces));
    let base_fp = owner_set_fingerprint(query, args, since, until, mode, &spaces);
    let covered: Vec<(crate::OwnerId, String)> = spaces
        .iter()
        .map(|space| (space.owner, space.key.clone()))
        .collect();
    let (after, mut fingerprint, mut statements, resumed, revisions) =
        resolve_or_resume_local_plan(
            ctx,
            args,
            mode,
            query,
            since,
            until,
            spaces,
            routed_query,
            degraded_fp.as_deref(),
            &base_fp,
            &span,
        )
        .await?;
    let unsearched_spaces = unsearched_spaces(covered, &statements);
    let mut degraded_to_lexical = statements
        .iter()
        .any(|statement| matches!(statement.arm, LaneArm::Degraded));
    let mut ranking = ranking_for(&statements);
    let mut merge = MergeKind::of(ranking, args.order());
    let mut positions = cursor_positions(after.as_ref(), merge, &statements)?;
    let prepared = PreparedSearch {
        query: query.map(str::to_owned),
        since,
        until,
        body_max_chars: effective_body_max_chars(args.body_max_chars),
        limit: search_page_limit(args.limit, query),
    };
    let turn_prepared = turn_search.map(|turns| PreparedSearch {
        limit: turns.args.limit,
        ..prepared.clone()
    });
    // The statements read independent lanes, each in its own store
    // transaction: they run together, `LANE_CONCURRENCY` at a time, and the
    // search takes the slowest statements, not the sum. The results keep statement order, so the
    // first failing statement is the error.
    let shared = StatementShared {
        ctx,
        args,
        prepared: &prepared,
        authorized: &authorized,
        revisions: &revisions,
        // A listing is exhaustive: it shows every turn.
        merges_copies: turns_in_memories && query.is_some(),
        goals: None,
    };
    let turn_shared = turn_search
        .zip(turn_prepared.as_ref())
        .map(|(turns, prepared)| StatementShared {
            args: &turns.args,
            prepared,
            merges_copies: true,
            ..shared
        });
    let turn_statements = turn_shared.as_ref().map(|_| statements.clone());
    let mut results = per_space(
        statements
            .iter()
            .zip(&positions)
            .map(|(statement, position)| search_statement(&shared, statement, position.after))
            .chain(turn_shared.iter().flat_map(|shared| {
                statements
                    .iter()
                    .map(move |statement| search_statement(shared, statement, None))
            }))
            .collect::<Vec<_>>(),
    )
    .instrument(span)
    .await;
    let turn_results = results.split_off(statements.len());
    // Only page one degrades, so every list starts afresh.
    if degrade_unavailable_statements(&shared, &mut statements, &mut results).await? {
        degraded_to_lexical = true;
        ranking = ranking_for(&statements);
        merge = MergeKind::of(ranking, args.order());
        positions = vec![ListPosition::default(); statements.len()];
        fingerprint = statements_fingerprint(query, args, since, until, mode, &statements);
    }
    let ranked = ranked_lists(&statements, positions, results)?;
    refuse_purged_cursor(resumed.as_ref(), &ranked.purge_epochs)?;
    degraded_to_lexical |= ranked.degraded_to_lexical;
    let window = match merge {
        MergeKind::Keyset => pagination::keyset(
            ranked
                .lists
                .into_iter()
                .flat_map(|list| list.rows)
                .collect(),
            args.order(),
            args.time_basis,
            prepared.limit as usize,
            ranked.any_space_has_more,
            ranked.recency_resume_before,
            after.as_ref().and_then(PageCursor::keyset),
        ),
        MergeKind::Rank => pagination::ranked(
            ranked.lists,
            args.time_basis,
            prepared.limit as usize,
            ranked.any_space_has_more,
        ),
    };
    if window.more && window.hits.is_empty() && ranked.recency_resume_before.is_none() {
        // Every hit left the visible set between selection and hydration.
        // No visible key can continue this page and storage still has rows.
        return Err(ToolError::Unavailable(
            "Search results changed during the read. Retry with the same arguments.".into(),
        ));
    }
    let turns = match (turn_shared, turn_statements, turn_search) {
        (Some(shared), Some(statements), Some(turns)) => {
            let (mut page, degraded) =
                conversations::only_page(&shared, statements, turn_results).await?;
            degraded_to_lexical |= degraded;
            page.cut(turns.shown);
            Some(page)
        }
        _ => None,
    };

    let vector = routed_query
        && statements
            .iter()
            .any(|statement| statement.arm.semantic().is_some());
    let mut page = Page {
        asker: Asker::of(ctx),
        local: Some(answer::LocalPage {
            positions: window.positions,
            more: window.more,
            merges_copies: shared.merges_copies,
            fingerprint: if routed_query && !vector {
                degraded_fp.unwrap_or(fingerprint)
            } else {
                fingerprint
            },
            plan: vector.then(|| match resumed {
                Some(resumed) => answer::Plan::Existing(resumed.plan),
                None => answer::Plan::New {
                    id: uuid::Uuid::new_v4(),
                    base_fp,
                    statements,
                    purge_epochs: ranked.purge_epochs,
                },
            }),
        }),
        omitted_remote: answer::RemoteOmissions::default(),
        edges: StoreEdges::default(),
        memories: window.hits,
        turns,
        output: SearchMemoriesOutput {
            mode: query.map(|_| mode),
            degraded_to_lexical,
            ranking,
            memories: Vec::new(),
            omitted: Vec::new(),
            conversations: None,
            neighbor_edges: Vec::new(),
            next_cursor: None,
            has_more: false,
            unanswered: None,
            inventory_unanswered: None,
            unsearched_spaces,
        },
    };
    if let Some(scope) = args.neighbor_edges.scope() {
        // Each list has its own places for links, so the turns take none of
        // the memories'.
        let turns = page.turns.iter().flat_map(|turns| &turns.hits);
        let (mut edges, of_turns) = futures::future::try_join(
            hydrate_neighbor_edges(ctx, &authorized, page.memories.iter(), scope),
            hydrate_neighbor_edges(ctx, &authorized, turns, scope),
        )
        .await?;
        edges.extend(of_turns);
        page.edges.local = edges;
    }
    Ok(page)
}

/// The keys of the covered spaces no statement reads: routing left them out
/// on page one, or page one's frozen plan did on a continuation
/// (`Proxiima.Search.unroutedSemanticSpace`).
fn unsearched_spaces(
    covered: Vec<(crate::OwnerId, String)>,
    statements: &[Statement],
) -> Vec<String> {
    let searched: std::collections::HashSet<crate::OwnerId> =
        statements.iter().flat_map(Statement::owners).collect();
    covered
        .into_iter()
        .filter(|(owner, _)| !searched.contains(owner))
        .map(|(_, key)| key)
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn resolve_or_resume_local_plan(
    ctx: &ToolCtx,
    args: &SearchMemoriesArgs,
    mode: SearchMode,
    query: Option<&str>,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    spaces: Vec<ResolvedMemorySpace>,
    routed_query: bool,
    degraded_fp: Option<&str>,
    base_fp: &str,
    span: &tracing::Span,
) -> Result<
    (
        Option<PageCursor>,
        String,
        Vec<Statement>,
        Option<ResumedPlan>,
        RouteRevisions,
    ),
    ToolError,
> {
    use tracing::Instrument as _;
    // Decode a stateless degraded-hybrid cursor BEFORE route lookup so
    // pagination continues lexically even if the route gateway or embedding
    // provider recovers between pages.
    if let Some(dfp) = degraded_fp
        && let Some(raw) = args.cursor.as_deref()
        && let Ok(cursor) = decode_cursor(raw, dfp)
        && !matches!(cursor, PageCursor::Routed(_))
    {
        let lanes = spaces
            .into_iter()
            .map(|space| OwnerLane {
                space,
                arm: LaneArm::Degraded,
            })
            .collect();
        return Ok((
            Some(cursor),
            dfp.to_owned(),
            statements(lanes),
            None,
            RouteRevisions::new(),
        ));
    }
    if routed_query
        && let Some(text) = query
        && let Some(raw) = args.cursor.as_deref()
        && let Some(PageCursor::Routed(routed)) = SEARCH_CURSOR.peek::<PageCursor>(raw)
    {
        let (after, fingerprint, statements, purge_epochs, revisions) = crate::stage_timing::timed(
            "search_routing",
            resume_routed_plan(
                ctx,
                args,
                mode,
                text,
                since,
                until,
                spaces,
                raw,
                routed.plan,
                base_fp,
            ),
        )
        .instrument(span.clone())
        .await?;
        return Ok((
            Some(after),
            fingerprint,
            statements,
            Some(ResumedPlan {
                plan: routed.plan,
                purge_epochs,
            }),
            revisions,
        ));
    }
    let (every_space, resuming) = (args.all_spaces, args.cursor.is_some());
    let routed = crate::stage_timing::timed(
        "search_routing",
        resolve_owner_routes(ctx, mode, query, spaces, every_space, resuming),
    )
    .instrument(span.clone())
    .await?;
    let revisions = route_revisions(&routed.plans);
    let after = args
        .cursor
        .as_deref()
        .map(|raw| {
            decode_cursor(
                raw,
                &route_fingerprint(query, args, since, until, mode, &routed.plans),
            )
        })
        .transpose()?;
    let statements = match (after.as_ref(), routed_query) {
        // A routed search resumes only through its frozen plan, above.
        (Some(PageCursor::Routed(_)), false) | (Some(_), true) => {
            return Err(ToolError::InvalidInput(
                "malformed cursor: pass next_cursor from a previous core_search_memories response"
                    .into(),
            ));
        }
        (None, _) | (Some(_), false) => {
            let lanes = crate::stage_timing::timed(
                "search_planning",
                embed_owner_routes(ctx, mode, query, routed),
            )
            .instrument(span.clone())
            .await?;
            statements(lanes)
        }
    };
    let fingerprint = statements_fingerprint(query, args, since, until, mode, &statements);
    Ok((after, fingerprint, statements, None, revisions))
}

/// Every statement's rows as one list, in statement order.
struct RankedLists {
    lists: Vec<RankedList>,
    degraded_to_lexical: bool,
    any_space_has_more: bool,
    recency_resume_before: Option<(time::OffsetDateTime, MemoryId)>,
    /// Every statement's purge epochs, sorted by Owner.
    purge_epochs: Vec<(crate::OwnerId, u64)>,
}

/// The first failed statement's error, or every statement's list.
fn ranked_lists(
    statements: &[Statement],
    positions: Vec<ListPosition>,
    results: Vec<Result<SpaceSearchResult, StatementFailure>>,
) -> Result<RankedLists, ToolError> {
    let mut ranked = RankedLists {
        lists: Vec::with_capacity(statements.len()),
        degraded_to_lexical: false,
        any_space_has_more: false,
        recency_resume_before: None,
        purge_epochs: Vec::new(),
    };
    for ((statement, position), result) in statements.iter().zip(positions).zip(results) {
        let result = result.map_err(ToolError::from)?;
        ranked.purge_epochs.extend(result.purge_epochs);
        ranked.degraded_to_lexical |= result.degraded_to_lexical;
        ranked.any_space_has_more |= result.has_more;
        ranked.recency_resume_before =
            newest_recency_boundary(ranked.recency_resume_before, result.recency_resume_before);
        ranked.lists.push(RankedList {
            owner: statement.first_owner(),
            position,
            rows: result.memories,
        });
    }
    ranked.purge_epochs.sort_unstable();
    ranked.purge_epochs.dedup();
    Ok(ranked)
}

/// A vector statement storage refused as unavailable, such as one whose
/// route revision another replica's model move fenced after routing:
/// page-one Hybrid reads its Owners lexically, and answers whether any did;
/// every other search asks for a retry. Neither answers the refused read's
/// empty page.
///
/// The degraded Owners, with any page one degraded before routing, read as
/// one lexical statement, the statement a degraded continuation reads
/// (`Proxiima.Search.statementKeys`): a search whose every statement
/// degraded is one statement on one score scale, and its cursor resumes it.
async fn degrade_unavailable_statements(
    shared: &StatementShared<'_>,
    statements: &mut Vec<Statement>,
    results: &mut Vec<Result<SpaceSearchResult, StatementFailure>>,
) -> Result<bool, ToolError> {
    if !results
        .iter()
        .any(|result| matches!(result, Err(StatementFailure::Unavailable(_))))
    {
        return Ok(false);
    }
    let mut kept = Vec::with_capacity(statements.len());
    let mut degraded_at = None;
    let mut degraded_spaces = Vec::new();
    for (statement, result) in std::mem::take(statements)
        .into_iter()
        .zip(std::mem::take(results))
    {
        match &result {
            Err(StatementFailure::Unavailable(err)) => {
                tracing::warn!(error = %err, "vector search statement unavailable");
                if shared.args.cursor.is_some() || !matches!(statement.arm, LaneArm::Hybrid { .. })
                {
                    return Err(ToolError::Unavailable(VECTOR_READ_UNAVAILABLE.to_string()));
                }
            }
            // On one scale with the statement that takes the place of the failed ones.
            _ if statement.arm.semantic().is_none() => {}
            _ => {
                kept.push((statement, result));
                continue;
            }
        }
        degraded_at.get_or_insert(kept.len());
        degraded_spaces.extend(statement.spaces);
    }
    degraded_spaces.sort_by_key(|space| space.owner);
    let degraded = Statement {
        spaces: degraded_spaces,
        arm: LaneArm::Degraded,
    };
    let result = search_statement(shared, &degraded, None).await;
    kept.insert(degraded_at.unwrap_or(kept.len()), (degraded, result));
    (*statements, *results) = kept.into_iter().unzip();
    Ok(true)
}

/// A vector search resumed from page one's frozen plan.
struct ResumedPlan {
    plan: uuid::Uuid,
    /// Page one's purge epochs, which the continuation's reads must answer
    /// again.
    purge_epochs: Vec<(crate::OwnerId, u64)>,
}

/// Refuse a continuation whose vector reads answered other purge epochs
/// than page one's: a purge deleted an Owner's vectors in between, and its
/// space may have been embedded anew since. Retrying the cursor never helps,
/// since an epoch never goes back.
fn refuse_purged_cursor(
    resumed: Option<&ResumedPlan>,
    purge_epochs: &[(crate::OwnerId, u64)],
) -> Result<(), ToolError> {
    match resumed {
        Some(resumed) if resumed.purge_epochs != purge_epochs => Err(ToolError::InvalidInput(
            "cursor expired: an embedding space this search read was purged since page one; \
             repeat the search without the cursor"
                .into(),
        )),
        _ => Ok(()),
    }
}

/// The route revision each vector-scored Owner of a search was routed at,
/// which storage checks again in the read's own transaction
/// ([`MemorySearchRequest::route_revisions`]).
type RouteRevisions = std::collections::HashMap<crate::OwnerId, Option<u64>>;

/// The revision of each planned route, by its Owner.
fn route_revisions(plans: &[OwnerRoutePlan]) -> RouteRevisions {
    plans
        .iter()
        .filter_map(|plan| {
            plan.route
                .as_ref()
                .map(|route| (plan.space.owner, route.revision))
        })
        .collect()
}

/// A vector read storage refused as unavailable after routing.
const VECTOR_READ_UNAVAILABLE: &str =
    "embedding route moved while searching; retry the search, with the same cursor when resuming";

/// A continuation whose plan the store no longer keeps, or never kept.
fn cursor_expired() -> ToolError {
    ToolError::InvalidInput(
        "cursor expired or unknown: repeat the search without the cursor".into(),
    )
}

/// The live plan under `plan`, frozen for this query and Owner set, without
/// extending its life: the continuation has not proven its routes yet.
async fn peek_frozen_plan(
    ctx: &ToolCtx,
    plan: uuid::Uuid,
    base_fp: &str,
) -> Result<plan::FrozenPlan, ToolError> {
    let Some(stored) = ctx
        .engine()
        .search_continuations()
        .peek_search_continuation(plan)
        .await?
    else {
        return Err(cursor_expired());
    };
    if stored.base_fingerprint != base_fp {
        return Err(
            crate::catalog::cursor::cursor_query_mismatch(SEARCH_CURSOR.rebind_hint).into(),
        );
    }
    plan::FrozenPlan::decode(&stored.body).map_err(|err| {
        // The error's Display can echo a stored value, and the body holds the search's query.
        tracing::warn!(
            category = ?err.classify(),
            line = err.line(),
            column = err.column(),
            "search continuation plan body unreadable"
        );
        cursor_expired()
    })
}

/// Resume a vector-scored search from the plan page one froze. Only Owners
/// whose page-one lane read vectors are routed again; a lane that degraded to
/// lexical stays lexical for the whole search, whatever its route does
/// meanwhile, so a gateway outage or recovery for that Owner neither fails nor
/// rejects the cursor.
#[allow(clippy::too_many_arguments)]
async fn resume_routed_plan(
    ctx: &ToolCtx,
    args: &SearchMemoriesArgs,
    mode: SearchMode,
    query: &str,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    spaces: Vec<ResolvedMemorySpace>,
    raw: &str,
    plan: uuid::Uuid,
    base_fp: &str,
) -> Result<
    (
        PageCursor,
        String,
        Vec<Statement>,
        Vec<(crate::OwnerId, u64)>,
        RouteRevisions,
    ),
    ToolError,
> {
    let engine = ctx.engine();
    let frozen = peek_frozen_plan(ctx, plan, base_fp).await?;
    let vector_owners: Vec<crate::OwnerId> = frozen
        .statements
        .iter()
        .filter(|statement| !matches!(statement.arm, plan::FrozenArm::Degraded))
        .flat_map(|statement| statement.owners.iter().copied())
        .collect();
    // Authoritative routes and the store's minimum revisions: another
    // replica may have moved and purged a lane's space since page one, and
    // this replica's cache would search the purged space as empty.
    let (routes, floors) = futures::future::join(
        per_space(
            vector_owners
                .iter()
                .map(|owner| engine.embedding_route_fresh(owner))
                .collect::<Vec<_>>(),
        ),
        engine.embedding_route_min_revisions(&vector_owners),
    )
    .await;
    let floors = floors.map_err(|err| {
        tracing::warn!(error = %err, "embedding route minimum revisions unreadable while resuming search");
        ToolError::Unavailable(
            "embedding route minimum revisions temporarily unavailable while resuming search; \
             retry with the same cursor"
                .to_string(),
        )
    })?;
    let mut live = std::collections::HashMap::with_capacity(vector_owners.len());
    let mut revisions = RouteRevisions::with_capacity(vector_owners.len());
    for (owner, route) in vector_owners.into_iter().zip(routes) {
        let route = route.map_err(|err| {
            tracing::warn!(%owner, error = %err, "embedding route refused while resuming search");
            ToolError::Unavailable(
                "embedding route temporarily unavailable while resuming search; \
                 retry with the same cursor"
                    .to_string(),
            )
        })?;
        if let Some(&required) = floors.get(&owner)
            && route.revision().is_none_or(|actual| actual < required)
        {
            tracing::warn!(
                %owner,
                required,
                actual = ?route.revision(),
                "embedding route gateway lags the store's cutover revision while resuming search"
            );
            return Err(ToolError::Unavailable(
                "embedding route gateway is behind the store's cutover revision; \
                 retry with the same cursor once synced"
                    .to_string(),
            ));
        }
        revisions.insert(owner, route.revision());
        // An Owner no longer routed, or whose wording no longer renders,
        // binds as unrouted and so no longer matches the cursor.
        if let Some(client) = route.current_client()
            && let Ok(wording) =
                client.try_render_query(query, crate::embedding::QueryTask::DEFAULT)
        {
            live.insert(owner, (client.space().to_string(), wording));
        }
    }
    // Under `all_spaces` page one may have left out an unrouted space
    // (`Proxiima.Search.unroutedSemanticSpace`): the continuation binds to
    // the Owners the plan searched, whatever their routes do meanwhile. A
    // named space the plan lacks keeps its entry and so fails the binding.
    let planned: std::collections::HashSet<crate::OwnerId> = frozen
        .statements
        .iter()
        .flat_map(|statement| statement.owners.iter().copied())
        .collect();
    let entries: Vec<RouteFingerprintEntry<'_>> = spaces
        .iter()
        .filter(|space| !args.all_spaces || planned.contains(&space.owner))
        .map(|space| {
            let bound = live.get(&space.owner);
            RouteFingerprintEntry {
                owner: space.owner.to_string(),
                space: bound.map(|(space, _)| space.clone()),
                wording: bound.map(|(_, wording)| wording.as_str()),
            }
        })
        .collect();
    let fingerprint = fingerprint_for_entries(Some(query), args, since, until, mode, &entries);
    let after = decode_cursor(raw, &fingerprint)?;
    if !engine
        .search_continuations()
        .continue_search_continuation(plan, &fingerprint)
        .await?
    {
        return Err(cursor_expired());
    }
    let purge_epochs = frozen.purge_epochs.clone();
    let statements = reconstruct_statements_from_stored(&spaces, frozen)?;
    Ok((after, fingerprint, statements, purge_epochs, revisions))
}

/// Hydrate one-hop neighbor edges once from one list's hits and the copies
/// they name, strictly per hit Owner so embedding-route statement grouping
/// never changes which neighbor edges are returned.
async fn hydrate_neighbor_edges(
    ctx: &ToolCtx,
    authorized: &std::collections::HashMap<crate::OwnerId, crate::engine::AuthorizedSearchOwner>,
    hits: impl Iterator<Item = &Hit>,
    scope: crate::EdgeScope,
) -> Result<Vec<crate::Edge>, ToolError> {
    let mut by_owner: std::collections::BTreeMap<crate::OwnerId, Vec<MemoryId>> =
        std::collections::BTreeMap::new();
    for hit in hits {
        by_owner
            .entry(crate::OwnerId::new(hit.shown().owner))
            .or_default()
            .extend(hit_memories(hit).map(MemoryId::new));
    }
    let per_owner =
        futures::future::try_join_all(by_owner.into_iter().map(|(owner, memory_ids)| {
            let proof = *authorized
                .get(&owner)
                .expect("every surviving hit came from an authorized search owner");
            async move {
                ctx.engine()
                    .neighbor_edges_for_authorized_owner(ctx.authz(), proof, &memory_ids, scope)
                    .await
            }
        }))
        .await?;
    Ok(per_owner.into_iter().flatten().collect())
}

#[derive(Clone)]
struct PreparedSearch {
    query: Option<String>,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    body_max_chars: usize,
    limit: u32,
}

/// One searched Owner and how its list is scored.
#[derive(Clone)]
struct OwnerLane {
    space: ResolvedMemorySpace,
    arm: LaneArm,
}

/// The mode an Owner's search runs in, with the rendered query wording and
/// query embedding in that Owner's space whenever the mode reads vectors.
/// Equal arms run one statement (`Proxiima.Search.statementKeys`).
#[derive(Clone, PartialEq)]
enum LaneArm {
    Lexical,
    /// Hybrid was requested and this Owner runs lexically: no route, or its
    /// provider failed.
    Degraded,
    Semantic {
        query: crate::SpaceVector,
        wording: String,
    },
    Hybrid {
        query: crate::SpaceVector,
        wording: String,
    },
}

impl LaneArm {
    const fn mode(&self) -> SearchMode {
        match self {
            Self::Lexical | Self::Degraded => SearchMode::Lexical,
            Self::Semantic { .. } => SearchMode::Semantic,
            Self::Hybrid { .. } => SearchMode::Hybrid,
        }
    }

    const fn semantic(&self) -> Option<&crate::SpaceVector> {
        match self {
            Self::Lexical | Self::Degraded => None,
            Self::Semantic { query, .. } | Self::Hybrid { query, .. } => Some(query),
        }
    }

    /// The scale this arm's scores are on.
    fn scoring_key(&self) -> Option<&EmbeddingSpace> {
        self.semantic().map(crate::SpaceVector::space)
    }

    /// The query text this arm's embedding was made from.
    fn wording(&self) -> Option<&str> {
        match self {
            Self::Lexical | Self::Degraded => None,
            Self::Semantic { wording, .. } | Self::Hybrid { wording, .. } => Some(wording),
        }
    }
}

/// The Owners one storage search reads: every lane with this arm, so one
/// effective mode, one embedding space, one rendered query wording and one
/// returned query vector. Its rows are on one scale and in one order, whatever
/// Owner each row belongs to.
/// `Proxiima.Search.statementKeys`.
#[derive(Clone)]
struct Statement {
    /// At least one, sorted by Owner: the first names the statement in a
    /// ranked cursor.
    spaces: Vec<ResolvedMemorySpace>,
    arm: LaneArm,
}

impl Statement {
    fn first_owner(&self) -> crate::OwnerId {
        self.spaces[0].owner
    }

    fn owners(&self) -> Vec<crate::OwnerId> {
        self.spaces.iter().map(|space| space.owner).collect()
    }

    fn scoring_key(&self) -> Option<&EmbeddingSpace> {
        self.arm.scoring_key()
    }
}

/// Fold the lanes into statements, in the order their first lane came.
fn statements(lanes: Vec<OwnerLane>) -> Vec<Statement> {
    let mut statements: Vec<Statement> = Vec::new();
    for lane in lanes {
        match statements
            .iter_mut()
            .find(|statement| statement.arm == lane.arm)
        {
            Some(statement) => statement.spaces.push(lane.space),
            None => statements.push(Statement {
                spaces: vec![lane.space],
                arm: lane.arm,
            }),
        }
    }
    for statement in &mut statements {
        statement.spaces.sort_by_key(|space| space.owner);
    }
    statements
}

struct PlannedRoute {
    client: BoundEmbeddingClient,
    wording: String,
    /// The revision of the route that named `client`.
    revision: Option<u64>,
}

struct OwnerRoutePlan {
    space: ResolvedMemorySpace,
    route: Option<PlannedRoute>,
}

/// One searched Owner's route, at or above the Owner's durable minimum
/// revision, or the reason it could not be had.
async fn owner_route(
    engine: &crate::Engine,
    owner: &crate::OwnerId,
    floors: Option<&std::collections::HashMap<crate::OwnerId, u64>>,
) -> Result<crate::embedding::EmbeddingRoute, String> {
    let Some(floors) = floors else {
        return Err("embedding route minimum revision unreadable".to_string());
    };
    let route = engine
        .embedding_route(owner)
        .await
        .map_err(|err| err.to_string())?;
    engine
        .embedding_route_meeting(owner, route, floors.get(owner).copied())
        .await
        .map_err(|err| err.to_string())
}

/// Plans for the spaces a search reads, and the keys of the spaces it left out
/// for want of a usable route (`Proxiima.Search.unroutedSemanticSpace`).
struct RoutedSpaces {
    plans: Vec<OwnerRoutePlan>,
    left_out: Vec<String>,
}

/// Resolve each searched Owner's current embedding route and rendered query
/// wording without calling any embedding provider yet, so continuations can
/// validate route identity and reuse page one's query vectors directly.
///
/// A pure Semantic request has no lexical fallback for an Owner without a
/// usable route (none, or one that cannot word the query). Over every
/// readable space (`every_space`) that Owner is left out of the plans while
/// another is searched; otherwise the request is refused with
/// [`ToolError::SpacesUnsearched`] naming every such space
/// (`Proxiima.Search.unroutedSemanticSpace`). On page one (`!is_continuation`),
/// Hybrid marks unrouted or route-failed Owners `None` so they degrade to
/// lexical (`Proxiima.Embeddings.routeFailure`). On a continuation that does
/// not resume a frozen vector plan (`is_continuation`), a route lookup error
/// (such as a transient gateway 503) returns retryable `ToolError::Unavailable`
/// rather than collapsing to an absent route and rejecting the cursor.
///
/// A route below its Owner's durable minimum revision, which a model move's
/// fence or purge recorded, is looked up once more past the cache; one that
/// still lags counts as a route failure, so no search reads a space another
/// replica may have purged. A minimum that cannot be read fails Semantic
/// and continuations as `Unavailable` and degrades page-one Hybrid to
/// lexical.
async fn resolve_owner_routes(
    ctx: &ToolCtx,
    requested: SearchMode,
    query: Option<&str>,
    spaces: Vec<ResolvedMemorySpace>,
    every_space: bool,
    is_continuation: bool,
) -> Result<RoutedSpaces, ToolError> {
    let Some(query) = query.filter(|_| !matches!(requested, SearchMode::Lexical)) else {
        return Ok(RoutedSpaces {
            plans: spaces
                .into_iter()
                .map(|space| OwnerRoutePlan { space, route: None })
                .collect(),
            left_out: Vec::new(),
        });
    };
    let engine = ctx.engine();
    let owners: Vec<crate::OwnerId> = spaces.iter().map(|space| space.owner).collect();
    let floors = match engine.embedding_route_min_revisions(&owners).await {
        Ok(floors) => Some(floors),
        Err(err) => {
            tracing::warn!(error = %err, "embedding route minimum revisions unreadable during search");
            if is_continuation || matches!(requested, SearchMode::Semantic) {
                return Err(ToolError::Unavailable(
                    "embedding route state temporarily unavailable; retry the search".to_string(),
                ));
            }
            None
        }
    };
    // Resolve every searched Owner's route concurrently (bounded by
    // LANE_CONCURRENCY) so a stalled HTTP route gateway delays lexical
    // fallback by a few request timeouts instead of N serial timeouts.
    let routes = per_space(
        spaces
            .iter()
            .map(|space| owner_route(engine, &space.owner, floors.as_ref()))
            .collect::<Vec<_>>(),
    )
    .await;
    let mut plans = Vec::with_capacity(spaces.len());
    let mut unsearched = Vec::new();
    for (space, route_result) in spaces.into_iter().zip(routes) {
        let route = match route_result {
            Ok(route) => route,
            Err(err) => {
                tracing::warn!(
                    owner = %space.owner,
                    error = %err,
                    "embedding route refused during search"
                );
                if is_continuation {
                    return Err(ToolError::Unavailable(
                        "embedding route temporarily unavailable while resuming search; \
                         retry with the same cursor"
                            .to_string(),
                    ));
                }
                crate::embedding::EmbeddingRoute::none()
            }
        };
        let planned = route.current_client().and_then(|client| {
            match client.try_render_query(query, crate::embedding::QueryTask::DEFAULT) {
                Ok(wording) => Some(PlannedRoute {
                    client: client.clone(),
                    wording,
                    revision: route.revision(),
                }),
                Err(refusal) => {
                    tracing::warn!(
                        space = %space.key,
                        error = %refusal,
                        "rendered search query exceeded expansion ceiling",
                    );
                    None
                }
            }
        });
        match planned {
            None if matches!(requested, SearchMode::Semantic) => unsearched.push(space),
            route => plans.push(OwnerRoutePlan { space, route }),
        }
    }
    // `Proxiima.Search.unroutedSemanticSpace`.
    let left_out: Vec<String> = unsearched.into_iter().map(|space| space.key).collect();
    if left_out.is_empty() || (every_space && !plans.is_empty()) {
        Ok(RoutedSpaces { plans, left_out })
    } else {
        Err(ToolError::SpacesUnsearched {
            unsearched_spaces: left_out,
            provider_failure: None,
        })
    }
}

/// Embed page one's query once per distinct `(client, space, wording)`.
/// Each Owner's query goes only to its own route's endpoint.
///
/// A pure Semantic request fails when any provider errors, as
/// [`ToolError::SpacesUnsearched`] with the provider's failure when routing
/// left spaces out (`left_out`), so the person still learns which spaces
/// were not covered; Hybrid degrades just that Owner.
async fn embed_owner_routes(
    ctx: &ToolCtx,
    requested: SearchMode,
    query: Option<&str>,
    RoutedSpaces { plans, left_out }: RoutedSpaces,
) -> Result<Vec<OwnerLane>, ToolError> {
    let Some(query) = query.filter(|_| !matches!(requested, SearchMode::Lexical)) else {
        return Ok(plans
            .into_iter()
            .map(|plan| OwnerLane {
                space: plan.space,
                arm: LaneArm::Lexical,
            })
            .collect());
    };
    // One query embedding per distinct client and wording, all in flight
    // together: the providers' latencies overlap instead of adding up. One
    // client bound with two instructions embeds two texts. `slots[n]` is the
    // embedding the n-th space reads.
    let mut clients: Vec<(BoundEmbeddingClient, String)> = Vec::new();
    let mut slots = Vec::with_capacity(plans.len());
    for plan in &plans {
        slots.push(plan.route.as_ref().map(|planned| {
            clients
                .iter()
                .position(|(seen, seen_wording)| {
                    seen.same_client(&planned.client)
                        && seen.space() == planned.client.space()
                        && *seen_wording == planned.wording
                })
                .unwrap_or_else(|| {
                    clients.push((planned.client.clone(), planned.wording.clone()));
                    clients.len() - 1
                })
        }));
    }
    // One deadline for all: a search of many spaces waits no longer.
    let until =
        tokio::time::Instant::now() + ctx.engine().embedding_runtime_policy().query_timeout();
    let embedded = per_space(
        clients
            .iter()
            .map(|(client, _)| embed_query_for_search(client, query, until))
            .collect::<Vec<_>>(),
    )
    .await;
    // Keep each Owner's own returned query vector; `statements` groups Owners
    // only when effective mode, space, wording and vector all agree
    // (`Proxiima.Search.statementKeys`), so one Owner's vector never alters
    // another Owner's scores or `min_score` admission.
    let mut lanes = Vec::with_capacity(plans.len());
    for (plan, slot) in plans.into_iter().zip(slots) {
        // A Semantic plan without a route was refused in routing; a Hybrid
        // one degrades here.
        let semantic = match slot {
            None => Err(ToolError::SpacesUnsearched {
                unsearched_spaces: vec![plan.space.key.clone()],
                provider_failure: None,
            }),
            Some(at) => match &embedded[at] {
                Err(err) if left_out.is_empty() => Err(ToolError::Unavailable(err.clone())),
                Err(err) => Err(ToolError::SpacesUnsearched {
                    unsearched_spaces: left_out.clone(),
                    provider_failure: Some(err.clone()),
                }),
                Ok(vector) => Ok((vector.clone(), clients[at].1.clone())),
            },
        };
        // `Proxiima.Search.laneRoute`.
        let arm = match (semantic, requested) {
            (Ok((query, wording)), SearchMode::Hybrid) => LaneArm::Hybrid { query, wording },
            (Ok((query, wording)), _) => LaneArm::Semantic { query, wording },
            (Err(err), SearchMode::Hybrid) => {
                tracing::warn!(
                    space = %plan.space.key,
                    error = %err,
                    "hybrid search degrading the space to lexical",
                );
                LaneArm::Degraded
            }
            (Err(err), _) => return Err(err),
        };
        lanes.push(OwnerLane {
            space: plan.space,
            arm,
        });
    }
    Ok(lanes)
}

#[cfg(test)]
async fn plan_owner_lanes(
    ctx: &ToolCtx,
    requested: SearchMode,
    query: Option<&str>,
    spaces: Vec<ResolvedMemorySpace>,
) -> Result<Vec<OwnerLane>, ToolError> {
    let routed = resolve_owner_routes(ctx, requested, query, spaces, false, false).await?;
    embed_owner_routes(ctx, requested, query, routed).await
}

/// Freeze page one's statements into a continuation plan's body.
fn freeze_plan(
    statements: &[Statement],
    purge_epochs: &[(crate::OwnerId, u64)],
) -> plan::FrozenPlan {
    use plan::{FrozenArm, FrozenStatement};
    plan::FrozenPlan {
        statements: statements
            .iter()
            .map(|statement| {
                let arm = match &statement.arm {
                    LaneArm::Lexical | LaneArm::Degraded => FrozenArm::Degraded,
                    LaneArm::Semantic { query, .. } => FrozenArm::Semantic {
                        query: query.clone(),
                    },
                    LaneArm::Hybrid { query, .. } => FrozenArm::Hybrid {
                        query: query.clone(),
                    },
                };
                FrozenStatement {
                    owners: statement.owners(),
                    arm,
                }
            })
            .collect(),
        purge_epochs: purge_epochs.to_vec(),
    }
}

/// Reconstruct page one's exact statements from its continuation plan,
/// rebinding each Owner to its current resolved space metadata.
fn reconstruct_statements_from_stored(
    spaces: &[ResolvedMemorySpace],
    stored: plan::FrozenPlan,
) -> Result<Vec<Statement>, ToolError> {
    use plan::FrozenArm;
    let space_by_owner: std::collections::HashMap<crate::OwnerId, &ResolvedMemorySpace> =
        spaces.iter().map(|space| (space.owner, space)).collect();
    let mut reconstructed = Vec::with_capacity(stored.statements.len());
    for statement in stored.statements {
        let mut spaces = Vec::with_capacity(statement.owners.len());
        for owner in statement.owners {
            let space = space_by_owner.get(&owner).ok_or_else(|| {
                ToolError::InvalidInput(
                    "cursor does not match this query: repeat the query, mode, filters, order, and spaces that produced it, or restart without the cursor"
                        .into(),
                )
            })?;
            spaces.push((*space).clone());
        }
        // Query wording is already bound by the route fingerprint; reconstructed
        // continuation statements execute directly against the frozen vectors.
        let arm = match statement.arm {
            FrozenArm::Degraded => LaneArm::Degraded,
            FrozenArm::Semantic { query } => LaneArm::Semantic {
                query,
                wording: String::new(),
            },
            FrozenArm::Hybrid { query } => LaneArm::Hybrid {
                query,
                wording: String::new(),
            },
        };
        reconstructed.push(Statement { spaces, arm });
    }
    Ok(reconstructed)
}

fn ranking_for(statements: &[Statement]) -> SearchRanking {
    // `Proxiima.Search.relevanceOrder`, `Proxiima.Search.statementKeys`:
    // Owners sharing a mode, space, query wording and query vector collapse
    // into one statement on one score scale; multiple statements carry
    // distinct scales and interleave by rank.
    if statements.len() <= 1 {
        SearchRanking::Score
    } else {
        SearchRanking::Rank
    }
}

/// How the per-statement lists become one page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergeKind {
    /// One sort key across every list, one shared keyset cursor.
    Keyset,
    /// Interleave by per-list rank; one keyset per list.
    Rank,
}

impl MergeKind {
    /// Recency is comparable across any lanes; relevance only on one scale.
    fn of(ranking: SearchRanking, order: SearchOrder) -> Self {
        match (ranking, order) {
            (SearchRanking::Rank, SearchOrder::Relevance) => Self::Rank,
            _ => Self::Keyset,
        }
    }
}

/// Where one statement's list resumes: its own keyset and how many of its
/// rows earlier pages emitted, which is the rank its next row continues from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ListPosition {
    after: Option<SearchCursor>,
    consumed: u32,
}

fn cursor_positions(
    after: Option<&PageCursor>,
    merge: MergeKind,
    statements: &[Statement],
) -> Result<Vec<ListPosition>, ToolError> {
    match (after.map(PageCursor::resume), merge) {
        (None | Some(ResumePoint::LocalStart), _) => {
            Ok(vec![ListPosition::default(); statements.len()])
        }
        // A keyset is a per-row predicate, so every list takes the same one
        // and the re-merge is exactly the next page of the merged order.
        (Some(ResumePoint::Keyset(cursor)), MergeKind::Keyset) => Ok(vec![
            ListPosition {
                after: Some(*cursor),
                consumed: 0,
            };
            statements.len()
        ]),
        (Some(ResumePoint::Ranked(ranked)), MergeKind::Rank) => Ok(statements
            .iter()
            .map(|statement| {
                let owner = statement.first_owner().to_string();
                ranked
                    .lists
                    .iter()
                    .find(|list| list.owner == owner)
                    .map_or_else(ListPosition::default, |list| ListPosition {
                        after: Some(list.after),
                        consumed: list.consumed,
                    })
            })
            .collect()),
        _ => Err(ToolError::InvalidInput(
            "malformed cursor: pass next_cursor from a previous core_search_memories response"
                .into(),
        )),
    }
}

/// One statement's rows in storage order, with where that list stood.
struct RankedList {
    /// The statement's first Owner, which names its list in the cursor.
    owner: crate::OwnerId,
    position: ListPosition,
    rows: Vec<RankedMemoryOutput>,
}

/// Merge across spaces and mint the cursor using the same clock and UUID
/// storage ranked by. Keep both timestamps intact in the wire output.
struct RankedMemoryOutput {
    recency_at: time::OffsetDateTime,
    output: FoundMemory,
    /// The turn's whole text, where the search lists each message once.
    turn_text: Option<String>,
    /// See [`crate::MemoryGraphPayloadRow::turns_around`].
    turns_around: Vec<MemoryId>,
}

impl RankedMemoryOutput {
    fn into_hit(self) -> Hit {
        match (&self.output.turn, self.turn_text) {
            (Some(turn), Some(text)) => {
                let stored = StoredTurn {
                    memory: self.output.memory,
                    owner: crate::OwnerId::new(self.output.owner),
                    turn: turn.clone(),
                    text,
                    around: self.turns_around,
                };
                Listed::turn(self.output, stored)
            }
            _ => Listed::new(self.output),
        }
    }
}

struct SpaceSearchResult {
    degraded_to_lexical: bool,
    has_more: bool,
    recency_resume_before: Option<(time::OffsetDateTime, MemoryId)>,
    /// See [`crate::verbs::query::MemorySearchPage::purge_epochs`].
    purge_epochs: Vec<(crate::OwnerId, u64)>,
    memories: Vec<RankedMemoryOutput>,
}

fn newest_recency_boundary(
    left: Option<(time::OffsetDateTime, MemoryId)>,
    right: Option<(time::OffsetDateTime, MemoryId)>,
) -> Option<(time::OffsetDateTime, MemoryId)> {
    match (left, right) {
        (Some(a), Some(b)) => {
            if (a.0, a.1.into_inner()) >= (b.0, b.1.into_inner()) {
                Some(a)
            } else {
                Some(b)
            }
        }
        (a, b) => a.or(b),
    }
}

fn validate_score_args(args: &SearchMemoriesArgs) -> Result<(), ToolError> {
    if let Some(floor) = args.min_score
        && !crate::verbs::query::valid_search_score(floor)
    {
        return Err(ToolError::InvalidInput(
            "min_score must be within 0.0..=1.0".into(),
        ));
    }
    if let Some(weight) = args.semantic_weight {
        if !crate::verbs::query::valid_search_score(weight) {
            return Err(ToolError::InvalidInput(
                "semantic_weight must be within 0.0..=1.0".into(),
            ));
        }
        if !matches!(
            args.mode.unwrap_or_else(default_mode),
            SearchMemoriesMode::Hybrid
        ) {
            return Err(ToolError::InvalidInput(
                "semantic_weight applies only to mode=hybrid".into(),
            ));
        }
    }
    Ok(())
}

fn validate_listing_args(args: &SearchMemoriesArgs, has_query: bool) -> Result<(), ToolError> {
    if has_query {
        return Ok(());
    }
    if !matches!(args.order(), SearchOrder::Recency) {
        return Err(ToolError::InvalidInput(
            "a listing requires order=recency".into(),
        ));
    }
    if args.mode.is_some() {
        return Err(ToolError::InvalidInput("mode requires a query".into()));
    }
    if args.min_score.is_some() {
        return Err(ToolError::InvalidInput("min_score requires a query".into()));
    }
    if args.semantic_weight.is_some() {
        return Err(ToolError::InvalidInput(
            "semantic_weight requires a query".into(),
        ));
    }
    Ok(())
}

/// `skip` windows a recency listing; any other search refuses it rather
/// than ignoring it.
fn validate_skip(args: &SearchMemoriesArgs, has_query: bool) -> Result<(), ToolError> {
    if args.skip > 0 && (has_query || !matches!(args.order(), SearchOrder::Recency)) {
        return Err(ToolError::InvalidInput(
            "skip applies only to a listing: omit query and use order=recency".into(),
        ));
    }
    Ok(())
}

/// Every searched space with the Owner the read gate resolves its key to:
/// a host's owner resolver may answer another Owner than the key names.
/// Routing, statements, the storage search and each row's `owner` all
/// follow that resolved Owner; the row keeps the caller's key as `space`.
async fn resolve_search_spaces(
    ctx: &ToolCtx,
    args: &SearchMemoriesArgs,
) -> Result<
    (
        Vec<super::memory_spaces::ResolvedMemorySpace>,
        std::collections::HashMap<crate::OwnerId, crate::engine::AuthorizedSearchOwner>,
    ),
    ToolError,
> {
    // `all_spaces` is the reader's read owners, the set the reads by id use
    // (a host's veto narrows it, it does not refuse the search): the engine
    // names them, already authorized, and no caller key is resolved.
    if args.all_spaces {
        let proofs = ctx
            .engine()
            .authorize_every_search_owner(ctx.authz())
            .await?;
        let owners: Vec<_> = proofs.iter().map(|proof| proof.owner()).collect();
        let spaces = super::memory_spaces::readable_spaces(ctx, &owners);
        return Ok((
            spaces,
            proofs
                .into_iter()
                .map(|proof| (proof.owner(), proof))
                .collect(),
        ));
    }
    let selected = if args.spaces.is_empty() {
        vec![super::memory_spaces::resolve_space_owner(
            ctx,
            None,
            super::memory_spaces::SpaceDefault::Current,
        )?]
    } else {
        args.spaces
            .iter()
            .map(|key| {
                super::memory_spaces::resolve_space_owner(
                    ctx,
                    Some(key.as_str()),
                    super::memory_spaces::SpaceDefault::Current,
                )
            })
            .collect::<Result<_, _>>()?
    };
    // Dedup requested Owners before authorization (so two spellings of one
    // space like `current` and the caller's bare UUID invoke the read gate
    // and resolver once), and again by the resolved Owner after authorization
    // (so two spaces resolving to one Owner never return duplicate hits).
    let engine = ctx.engine();
    let mut seen_requested = std::collections::HashSet::with_capacity(selected.len());
    let mut authorized = std::collections::HashMap::with_capacity(selected.len());
    let mut out = Vec::with_capacity(selected.len());
    for mut space in selected {
        if !seen_requested.insert(space.owner) {
            continue;
        }
        let proof = engine
            .authorize_search_owner(ctx.authz(), &space.owner)
            .await?;
        space.owner = proof.owner();
        if let std::collections::hash_map::Entry::Vacant(slot) = authorized.entry(space.owner) {
            slot.insert(proof);
            out.push(space);
        }
    }
    Ok((out, authorized))
}

/// Runs one future per searched space, at most [`LANE_CONCURRENCY`] at once,
/// and answers in the order given: a search over every space of a reader in
/// many groups holds no more store connections and gateway requests than one
/// over a few (`Proxiima.Search.laneConcurrency`).
async fn per_space<F: std::future::Future>(work: Vec<F>) -> Vec<F::Output> {
    use futures::StreamExt as _;
    let total = work.len();
    let mut work = work.into_iter().enumerate();
    let mut running = futures::stream::FuturesUnordered::new();
    let tagged = |(at, future): (usize, F)| async move { (at, future.await) };
    running.extend(work.by_ref().take(LANE_CONCURRENCY).map(tagged));
    let mut answered = Vec::with_capacity(total);
    // A slot frees when any future answers, so a slow one holds one slot and
    // no more than `LANE_CONCURRENCY` are ever running.
    while let Some(answer) = running.next().await {
        answered.push(answer);
        running.extend(work.next().map(tagged));
    }
    answered.sort_unstable_by_key(|(at, _)| *at);
    answered.into_iter().map(|(_, answer)| answer).collect()
}

fn build_statement_request(
    args: &SearchMemoriesArgs,
    prepared: &PreparedSearch,
    statement: &Statement,
    stmt_owners: Vec<crate::OwnerId>,
    revisions: &RouteRevisions,
    after: Option<SearchCursor>,
) -> MemorySearchRequest {
    let mode = statement.arm.mode();
    let route_revisions = if statement.arm.semantic().is_some() {
        stmt_owners
            .iter()
            .map(|owner| {
                let revision = revisions
                    .get(owner)
                    .expect("every vector statement Owner was routed");
                (*owner, *revision)
            })
            .collect()
    } else {
        Vec::new()
    };
    MemorySearchRequest {
        conversation: None,
        scope: crate::verbs::query::MemorySearchScope::Owners(stmt_owners),
        read_owners: Vec::new(),
        query: prepared.query.clone(),
        mode,
        supersession: args.supersession.into(),
        limit: prepared.limit,
        kind: args.kind.map(EntityKind::from),
        schema_id: args.schema_id.clone().map(SchemaId::new),
        exclude_schema_ids: args.exclude_schema_ids.clone(),
        tags: args.tags.clone(),
        tag_match: args.tag_match,
        time_basis: args.time_basis,
        since: prepared.since,
        until: prepared.until,
        order: args.order(),
        min_score: args.min_score,
        // Degraded hybrid requests remain valid, but the verb rejects weights on lexical searches.
        semantic_weight: weight_for_effective_mode(args.semantic_weight, mode),
        // A listing is one lexical statement (`Proxiima.Search.statementKeys`),
        // so its skip windows the whole merge. A continuation's keyset already
        // starts past the window, which the cursor's fingerprint binds.
        skip: if after.is_none() { args.skip } else { 0 },
        after,
        semantic: statement.arm.semantic().cloned(),
        route_revisions,
    }
}

/// Why one statement's search failed.
enum StatementFailure {
    /// Storage refused a vector statement as unavailable
    /// ([`crate::engine::SearchReadError::Unavailable`]).
    Unavailable(ToolError),
    Failed(ToolError),
}

impl From<StatementFailure> for ToolError {
    fn from(failure: StatementFailure) -> Self {
        match failure {
            StatementFailure::Unavailable(err) | StatementFailure::Failed(err) => err,
        }
    }
}

impl From<ToolError> for StatementFailure {
    fn from(err: ToolError) -> Self {
        Self::Failed(err)
    }
}

/// What every statement of one search shares.
#[derive(Clone, Copy)]
struct StatementShared<'a> {
    ctx: &'a ToolCtx,
    args: &'a SearchMemoriesArgs,
    prepared: &'a PreparedSearch,
    authorized: &'a std::collections::HashMap<crate::OwnerId, crate::engine::AuthorizedSearchOwner>,
    revisions: &'a RouteRevisions,
    /// Whether the search lists each message once, which needs its words.
    merges_copies: bool,
    /// The reader whose Goals are searched, instead of the memories of
    /// `authorized`.
    goals: Option<&'a RowReader<'a>>,
}

async fn search_statement(
    shared: &StatementShared<'_>,
    statement: &Statement,
    after: Option<SearchCursor>,
) -> Result<SpaceSearchResult, StatementFailure> {
    let StatementShared {
        ctx,
        args,
        prepared,
        authorized,
        revisions,
        merges_copies,
        goals,
    } = *shared;
    let owners = statement.owners();
    let search =
        build_statement_request(args, prepared, statement, owners.clone(), revisions, after);
    let response = if let Some(reader) = goals {
        reader.search_goals(&search, &owners).await
    } else {
        let stmt_authorized: Vec<crate::engine::AuthorizedSearchOwner> = owners
            .iter()
            .map(|owner| {
                *authorized
                    .get(owner)
                    .expect("every statement owner came from resolve_search_spaces")
            })
            .collect();
        let req = SearchReadRequest {
            search,
            include_body: args.include_body || merges_copies,
            neighbor_edges: crate::NeighborEdges::None,
        };
        ctx.engine()
            .search_authorized_owners(ctx.authz(), &stmt_authorized, &req)
            .await
    }
    .map_err(|err| match err {
        crate::engine::SearchReadError::Unavailable(err) if statement.arm.semantic().is_some() => {
            StatementFailure::Unavailable(ToolError::from(err))
        }
        err => StatementFailure::Failed(ToolError::from(crate::ProtocolError::from(err))),
    })?;
    let rows = response.memories;
    let mut citations = response.citations;
    let asker = Asker::of(ctx);
    let payloads = response
        .payloads
        .into_iter()
        .map(|payload| (payload.memory_id.into_inner(), payload))
        .collect::<std::collections::BTreeMap<_, _>>();
    let memories = rows
        .into_iter()
        .map(|row| {
            // Storage admits only the Owners the statement names.
            let space = statement
                .spaces
                .iter()
                .find(|space| space.owner == row.owner_id)
                .ok_or_else(|| {
                    ToolError::Storage(crate::StorageError::Internal(format!(
                        "search returned a memory of an Owner it did not search: {}",
                        row.owner_id
                    )))
                })?;
            let memory_id = row.memory_id;
            let citation = citations.remove(&memory_id);
            let recency_at = args.time_basis.recency_at(&row, args.query.is_some());
            let payload = payloads.get(&memory_id.into_inner());
            let mut hit = ranked_hit(
                asker,
                recency_at,
                space,
                row,
                payload,
                args.include_body.then_some(prepared.body_max_chars),
                citation.as_ref(),
            );
            hit.turn_text = payload
                .filter(|_| merges_copies)
                .and_then(|payload| payload.body.clone());
            hit.output.why =
                super::memory_why::why_uri(ctx, &hit.output.schema_id, hit.output.memory);
            Ok(hit)
        })
        .collect::<Result<_, ToolError>>()?;
    Ok(SpaceSearchResult {
        degraded_to_lexical: matches!(statement.arm, LaneArm::Degraded),
        has_more: response.has_more,
        recency_resume_before: response.recency_resume_before,
        purge_epochs: response.purge_epochs,
        memories,
    })
}

/// Match the storage comparator so the last row resumes every space at once.
/// Relevance compares score, then admission ID, both descending.
fn sort_ranked_outputs(memories: &mut [RankedMemoryOutput], order: SearchOrder) {
    match order {
        SearchOrder::Relevance => memories.sort_by(|a, b| {
            b.output
                .score
                .total_cmp(&a.output.score)
                .then_with(|| b.output.memory.cmp(&a.output.memory))
        }),
        // `Proxiima.Query.searchRecencyKeys` and `Proxiima.Query.search_recency_breaks_ties`.
        SearchOrder::Recency => memories.sort_by(|a, b| {
            b.recency_at
                .cmp(&a.recency_at)
                .then_with(|| b.output.memory.cmp(&a.output.memory))
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum ResumePoint {
    /// Other stores filled page one. The local search starts on the next page.
    LocalStart,
    #[serde(untagged)]
    Keyset(SearchCursor),
    #[serde(untagged)]
    Ranked(RankedCursor),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct RoutedCursor {
    resume: ResumePoint,
    /// Random 128-bit handle of page one's frozen query vectors and statement
    /// layout in the store every replica shares
    /// ([`crate::SearchContinuationPort`]). Keeps
    /// tokens small regardless of embedding width and prevents callers from
    /// injecting or altering ranking inputs.
    plan: uuid::Uuid,
}

/// The resume point under the cursor envelope: vector-capable searches carry a
/// [`RoutedCursor`] naming a server-side frozen query plan; vectorless searches
/// keep the plain keyset wire shape every earlier release minted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum PageCursor {
    Routed(RoutedCursor),
    Plain(ResumePoint),
}

impl PageCursor {
    const fn keyset(&self) -> Option<SearchCursor> {
        match self.resume() {
            ResumePoint::Keyset(cursor) => Some(*cursor),
            ResumePoint::Ranked(_) | ResumePoint::LocalStart => None,
        }
    }

    const fn resume(&self) -> &ResumePoint {
        match self {
            Self::Plain(resume) | Self::Routed(RoutedCursor { resume, .. }) => resume,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct RankedCursor {
    lists: Vec<RankedListCursor>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct RankedListCursor {
    /// The first Owner of the statement whose list this is.
    owner: String,
    after: SearchCursor,
    consumed: u32,
}

/// Opaque cursor codec: the shared `{v, fp, c}` envelope with the typed
/// resume point under `c`. Clients must treat the token as opaque; the
/// fingerprint rejects replay against a different query shape, and `v`
/// gates format evolution.
const SEARCH_CURSOR: crate::catalog::cursor::FingerprintedCursor =
    crate::catalog::cursor::FingerprintedCursor {
        version: crate::ledger!(Proxiima.Query.cursorVersion),
        source: "core_search_memories response",
        rebind_hint: "repeat the query, mode, filters, order, and spaces that produced it, or restart without the cursor",
    };

/// Route-independent binding of a search: query, mode, filters, order,
/// stores, and the authorized Owners. A frozen vector plan is filed under it,
/// so a continuation finds its plan before it looks up any route.
fn owner_set_fingerprint(
    query: Option<&str>,
    args: &SearchMemoriesArgs,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    mode: SearchMode,
    spaces: &[ResolvedMemorySpace],
) -> String {
    let entries: Vec<RouteFingerprintEntry<'_>> = spaces
        .iter()
        .map(|space| RouteFingerprintEntry {
            owner: space.owner.to_string(),
            space: None,
            wording: None,
        })
        .collect();
    fingerprint_for_entries(query, args, since, until, mode, &entries)
}

/// Route-independent fingerprint for a hybrid search that degraded completely
/// to lexical: binds query, mode, filters, order, stores, and authorized
/// Owners so continuation works even if route lookup or embedding recovers.
fn degraded_hybrid_fingerprint(
    query: Option<&str>,
    args: &SearchMemoriesArgs,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    spaces: &[ResolvedMemorySpace],
) -> String {
    let base = owner_set_fingerprint(query, args, since, until, SearchMode::Hybrid, spaces);
    let canon = serde_json::to_string(&(base, "degraded")).expect("fingerprint canon serializes");
    crate::catalog::cursor::fingerprint(&canon)
}

fn encode_cursor(cursor: &PageCursor, fingerprint: &str) -> String {
    SEARCH_CURSOR.encode(fingerprint, cursor)
}

fn decode_cursor(raw: &str, fingerprint: &str) -> Result<PageCursor, ToolError> {
    SEARCH_CURSOR.decode(fingerprint, raw).map_err(Into::into)
}

/// Route-level binding for one searched Owner used to compute the cursor
/// fingerprint before calling any embedding provider.
struct RouteFingerprintEntry<'a> {
    owner: String,
    space: Option<String>,
    wording: Option<&'a str>,
}

/// The fingerprint a cursor that resumes no frozen vector plan is checked
/// against: the query, filters, order, stores, hybrid candidate window, and
/// every Owner's resolved embedding route `(space, query_wording)`. A page
/// binds its own cursor to the statements it ran ([`statements_fingerprint`]).
fn route_fingerprint(
    query: Option<&str>,
    args: &SearchMemoriesArgs,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    mode: SearchMode,
    plans: &[OwnerRoutePlan],
) -> String {
    let entries: Vec<RouteFingerprintEntry<'_>> = plans
        .iter()
        .map(|plan| RouteFingerprintEntry {
            owner: plan.space.owner.to_string(),
            space: plan
                .route
                .as_ref()
                .map(|route| route.client.space().to_string()),
            wording: plan.route.as_ref().map(|route| route.wording.as_str()),
        })
        .collect();
    fingerprint_for_entries(query, args, since, until, mode, &entries)
}

/// The fingerprint of the statements a page actually ran: an Owner whose
/// lane read vectors binds its `(space, query_wording)`, a lexical or
/// degraded lane binds as unrouted. A continuation rebuilds it from the
/// frozen plan's lanes and the vector lanes' live routes
/// (`resume_routed_plan`).
fn statements_fingerprint(
    query: Option<&str>,
    args: &SearchMemoriesArgs,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    mode: SearchMode,
    statements: &[Statement],
) -> String {
    let entries: Vec<RouteFingerprintEntry<'_>> = statements
        .iter()
        .flat_map(|statement| {
            let space = statement.scoring_key().map(ToString::to_string);
            let wording = statement.arm.wording();
            statement
                .spaces
                .iter()
                .map(move |resolved| RouteFingerprintEntry {
                    owner: resolved.owner.to_string(),
                    space: space.clone(),
                    wording,
                })
        })
        .collect();
    fingerprint_for_entries(query, args, since, until, mode, &entries)
}

#[cfg(test)]
fn search_fingerprint(
    query: Option<&str>,
    args: &SearchMemoriesArgs,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    statements: &[Statement],
) -> String {
    let mode = query.map_or(SearchMode::Lexical, |_| {
        args.mode.unwrap_or_else(default_mode).into()
    });
    statements_fingerprint(query, args, since, until, mode, statements)
}

/// A hybrid search binds its fusion window once any Owner scores by vector.
fn fingerprint_for_entries(
    query: Option<&str>,
    args: &SearchMemoriesArgs,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    mode: SearchMode,
    entries: &[RouteFingerprintEntry<'_>],
) -> String {
    let has_hybrid_route =
        matches!(mode, SearchMode::Hybrid) && entries.iter().any(|entry| entry.space.is_some());
    fingerprint_from_routes(query, args, since, until, mode, entries, has_hybrid_route)
}

fn fingerprint_from_routes(
    query: Option<&str>,
    args: &SearchMemoriesArgs,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    mode: SearchMode,
    entries: &[RouteFingerprintEntry<'_>],
    has_hybrid_route: bool,
) -> String {
    bind_skip(
        bind_stores(
            bind_routes(
                bind_hybrid_window_flag(
                    query_fingerprint_from_entries(query, args, since, until, entries),
                    has_hybrid_route,
                    crate::ledger!(Proxiima.Search.hybridWindow),
                    crate::ledger!(Proxiima.Search.rankOffset),
                ),
                mode,
                entries,
            ),
            args.stores.as_deref(),
        ),
        args.skip,
    )
}

/// `Proxiima.Query.cursorBinding`.
/// The fingerprint binds each owner's scoring lane.
/// Sorting tags and owner lanes makes equivalent filter sets fingerprint identically.
#[cfg(test)]
fn query_fingerprint(
    query: Option<&str>,
    args: &SearchMemoriesArgs,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    statements: &[Statement],
) -> String {
    let entries: Vec<RouteFingerprintEntry<'_>> = statements
        .iter()
        .flat_map(|statement| {
            let space = statement.scoring_key().map(ToString::to_string);
            let wording = statement.arm.wording();
            statement
                .spaces
                .iter()
                .map(move |resolved| RouteFingerprintEntry {
                    owner: resolved.owner.to_string(),
                    space: space.clone(),
                    wording,
                })
        })
        .collect();
    query_fingerprint_from_entries(query, args, since, until, &entries)
}

fn query_fingerprint_from_entries(
    query: Option<&str>,
    args: &SearchMemoriesArgs,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    entries: &[RouteFingerprintEntry<'_>],
) -> String {
    let mut tags = args.tags.clone();
    tags.sort_unstable();
    let mut exclusions = args.exclude_schema_ids.clone();
    exclusions.sort_unstable();
    exclusions.dedup();
    let mut space_keys: Vec<(String, Option<String>)> = entries
        .iter()
        .map(|entry| (entry.owner.clone(), entry.space.clone()))
        .collect();
    space_keys.sort_unstable();
    let canon = serde_json::to_string(&(
        query,
        args.mode.map_or(SearchMode::Hybrid, SearchMode::from),
        SupersessionStatus::from(args.supersession),
        args.kind.map(|kind| EntityKind::from(kind).as_str()),
        args.schema_id.as_deref(),
        &tags,
        &exclusions,
        args.tag_match,
        since.map(time::OffsetDateTime::unix_timestamp_nanos),
        until.map(time::OffsetDateTime::unix_timestamp_nanos),
        args.order(),
        args.min_score.map(f32::to_bits),
        args.semantic_weight.map(f32::to_bits),
        &space_keys,
    ))
    .expect("fingerprint canon serializes");
    // Keep creation-time fingerprints byte-for-byte compatible.
    match args.time_basis {
        SearchTimeBasis::Created => crate::catalog::cursor::fingerprint(&canon),
        SearchTimeBasis::Observed => {
            crate::catalog::cursor::fingerprint(&format!("observed:{canon}"))
        }
    }
}

#[cfg(test)]
fn bind_hybrid_window(
    fingerprint: String,
    statements: &[Statement],
    window: u32,
    rank_offset: u8,
) -> String {
    let has_hybrid = statements
        .iter()
        .any(|statement| matches!(statement.arm, LaneArm::Hybrid { .. }));
    bind_hybrid_window_flag(fingerprint, has_hybrid, window, rank_offset)
}

/// A lane that fuses ranks reads at most `window` hits per leg and divides by
/// `rank_offset + rank`, so its ranking and score boundary depend on both: a
/// cursor minted at another horizon or rank offset would resume a different
/// ranking and could skip or repeat rows. Without a fusing lane, the
/// fingerprint is the one every earlier release minted.
fn bind_hybrid_window_flag(
    fingerprint: String,
    has_hybrid: bool,
    window: u32,
    rank_offset: u8,
) -> String {
    if !has_hybrid {
        return fingerprint;
    }
    let canon = serde_json::to_string(&(fingerprint, window, rank_offset))
        .expect("fingerprint canon serializes");
    crate::catalog::cursor::fingerprint(&canon)
}

/// Bind each Owner's resolved route `(space, query_wording)` and multi-owner
/// grouping so route moves, instruction changes, or legacy single-owner cursors
/// replayed against grouped multi-owner lexical queries are rejected. Only a
/// lone single-owner vectorless query keeps the exact base fingerprint earlier
/// releases minted.
fn bind_routes(
    fingerprint: String,
    mode: SearchMode,
    entries: &[RouteFingerprintEntry<'_>],
) -> String {
    if entries.len() <= 1 && entries.iter().all(|entry| entry.space.is_none()) {
        return fingerprint;
    }
    let mut keys: Vec<(&str, Option<&str>, Option<&str>)> = entries
        .iter()
        .map(|entry| (entry.owner.as_str(), entry.space.as_deref(), entry.wording))
        .collect();
    keys.sort_unstable();
    let canon =
        serde_json::to_string(&(fingerprint, mode, keys)).expect("fingerprint canon serializes");
    crate::catalog::cursor::fingerprint(&canon)
}

/// An explicit `stores` choice is part of the query: a cursor minted for
/// one set of stores does not continue another. Omitted, the fingerprint is
/// the one every earlier release minted.
fn bind_stores(fingerprint: String, stores: Option<&[u16]>) -> String {
    match stores {
        None => fingerprint,
        Some(stores) => {
            let mut stores = stores.to_vec();
            stores.sort_unstable();
            stores.dedup();
            let canon = serde_json::to_string(&(fingerprint, stores))
                .expect("fingerprint canon serializes");
            crate::catalog::cursor::fingerprint(&canon)
        }
    }
}

/// A listing's `skip` is part of the query: a cursor of one window does not
/// continue another. Without a skip, the fingerprint is the one every
/// earlier release minted.
fn bind_skip(fingerprint: String, skip: u32) -> String {
    if skip == 0 {
        return fingerprint;
    }
    let canon =
        serde_json::to_string(&(fingerprint, "skip", skip)).expect("fingerprint canon serializes");
    crate::catalog::cursor::fingerprint(&canon)
}

/// Cut `body` to at most `max_chars` characters, returning the (possibly
/// shortened) text and whether anything was dropped. The truncated string
/// is a char-boundary prefix, so comparing byte lengths is an O(1) exact
/// "did we cut" test.
pub(super) fn truncate_body(body: &str, max_chars: usize) -> (String, bool) {
    let truncated: String = body.chars().take(max_chars).collect();
    let did_truncate = truncated.len() < body.len();
    (truncated, did_truncate)
}

/// Reject `body_max_chars: 0` explicitly. Letting it through would hydrate
/// every body to `""` with `body_truncated=true` — a well-formed page that
/// carries no text, which reads as data loss rather than the caller's own
/// cap.
fn validate_body_max_chars(requested: Option<usize>) -> Result<(), ToolError> {
    if requested == Some(0) {
        return Err(ToolError::InvalidInput(
            "body_max_chars must be >= 1 when provided".into(),
        ));
    }
    Ok(())
}

// `Proxiima.Search.tagFilterStages`.
fn fold_tag_filter(tags: &mut Vec<String>) {
    for tag in tags.iter_mut() {
        *tag = super::memory::util::fold_tag(tag);
    }
    tags.retain(|tag| !tag.is_empty());
    tags.sort_unstable();
    tags.dedup();
}

fn validate_list_caps(args: &SearchMemoriesArgs) -> Result<(), ToolError> {
    super::other_stores::require_a_store(args.stores.as_deref())?;
    if args.all_spaces && !args.spaces.is_empty() {
        return Err(ToolError::InvalidInput(
            "all_spaces searches every readable space: leave spaces empty".into(),
        ));
    }
    if args.exclude_schema_ids.len() > MAX_EXCLUDED_SCHEMA_IDS {
        return Err(ToolError::InvalidInput(format!(
            "exclude_schema_ids accepts at most {MAX_EXCLUDED_SCHEMA_IDS} entries"
        )));
    }
    if args.spaces.len() > MAX_SEARCH_SPACES {
        return Err(ToolError::InvalidInput(format!(
            "at most {MAX_SEARCH_SPACES} spaces per search"
        )));
    }
    // `Proxiima.Search.tagFilterStages`.
    // A filter larger than any storable tag set cannot narrow the search further.
    if args.tags.len() > MAX_TAGS {
        return Err(ToolError::InvalidInput(format!(
            "at most {MAX_TAGS} tags in the tags filter"
        )));
    }
    Ok(())
}

fn effective_body_max_chars(requested: Option<usize>) -> usize {
    requested.map_or(DEFAULT_BODY_MAX_CHARS, |max| {
        max.min(DEFAULT_BODY_MAX_CHARS)
    })
}

fn ranked_hit(
    asker: Asker,
    recency_at: time::OffsetDateTime,
    space: &ResolvedMemorySpace,
    row: crate::verbs::query::MemorySearchResult,
    payload: Option<&crate::MemoryGraphPayloadRow>,
    body_max_chars: Option<usize>,
    citation: Option<&crate::verbs::query::FactCitationReadback>,
) -> RankedMemoryOutput {
    let tags = payload
        .and_then(|payload| payload.tags.clone())
        .unwrap_or_default();
    let title = payload.and_then(|payload| payload.title.clone());
    let turn = payload
        .and_then(|payload| payload.turn.as_ref())
        .map(|words| Turn::of(words, row.occurred_at, row.created_at));
    let next_turn = payload.and_then(|payload| payload.next_turn.clone());
    let person_reply = payload.and_then(|payload| payload.person_reply.clone());
    let replies_to = payload.and_then(|payload| payload.replies_to.clone());
    let body = payload
        .and_then(|payload| payload.body.as_deref())
        .zip(body_max_chars)
        .map(|(body, max_chars)| truncate_body(body, max_chars));
    RankedMemoryOutput {
        recency_at,
        output: FoundMemory {
            turn,
            next_turn,
            person_reply,
            replies_to,
            ..search_memory_output(asker, space, row, tags, title, body, citation)
        },
        turn_text: None,
        turns_around: payload
            .map(|payload| payload.turns_around.clone())
            .unwrap_or_default(),
    }
}

fn search_memory_output(
    asker: Asker,
    space: &ResolvedMemorySpace,
    row: crate::verbs::query::MemorySearchResult,
    tags: Vec<String>,
    title: Option<String>,
    body: Option<(String, bool)>,
    citation: Option<&crate::verbs::query::FactCitationReadback>,
) -> FoundMemory {
    let (body, body_truncated) = body.map_or((None, false), |(text, cut)| (Some(text), cut));
    FoundMemory {
        memory: row.memory_id.into_inner(),
        series: row.series,
        is_current: row.is_current,
        space: space.key.clone(),
        owner: space.owner.into_inner(),
        written_by: asker.written_by(row.kind, space.owner, row.writer.by),
        by: row.writer.by,
        via: row.writer.via,
        kind: row.kind,
        schema_id: row.schema_id.as_str().to_string(),
        created_at: row.created_at,
        occurred_at: row.occurred_at,
        snippet: row.snippet,
        title,
        turn: None,
        next_turn: None,
        person_reply: None,
        replies_to: None,
        why: None,
        score: row.score,
        lexical_score: row.lexical_score,
        similarity_score: row.similarity_score,
        tags,
        body,
        body_truncated,
        store: None,
        citation: citation.map(fact_citation_output),
        copies: Vec::new(),
    }
}

// `Proxiima.Search.keepSemanticWeight`.
fn weight_for_effective_mode(requested: Option<f32>, effective: SearchMode) -> Option<f32> {
    requested.filter(|_| matches!(effective, SearchMode::Hybrid))
}

/// Embed the query in `embed`'s space, mapping provider failure, and no
/// answer by `until`, to a caller-actionable message. The caller decides whether that message
/// hard-fails (pure Semantic) or degrades the Owner to lexical (Hybrid).
async fn embed_query_for_search(
    embed: &BoundEmbeddingClient,
    query: &str,
    until: tokio::time::Instant,
) -> Result<crate::SpaceVector, String> {
    use tracing::Instrument as _;
    crate::stage_timing::timed("query_embedding", async {
        tokio::select! {
            biased; // the deadline first: a call whose turn comes later is given up
            () = tokio::time::sleep_until(until) => {
                Err(crate::embedding::LlmError::retryable("a search waits no longer"))
            }
            vector = embed.embed_query(query, crate::embedding::QueryTask::DEFAULT) => vector,
        }
    })
    .instrument(
        tracing::debug_span!(target: "proxiima::stage_timing", "query_embedding", work = "query"),
    )
    .await
    .map_err(|err| {
        tracing::warn!(error = %err, "embedding provider failed");
        EMBEDDING_PROVIDER_UNAVAILABLE.to_string()
    })
}

/// Keep each sample with its issuing store. When both stores report a
/// cross-store edge, either store may lose its endpoint on a later cut.
#[derive(Default)]
struct StoreEdges {
    local: Vec<crate::Edge>,
    remote: Vec<(u16, RemoteEdge)>,
}

impl StoreEdges {
    /// `Proxiima.Search.neighborEdgeEligible` uses survival in the issuing
    /// store. Project and deduplicate only the edges that still qualify.
    fn project(
        &self,
        ctx: &ToolCtx,
        surviving: &std::collections::HashSet<(u16, uuid::Uuid)>,
    ) -> Vec<NeighborEdge> {
        let touches = |store, source, target: Option<uuid::Uuid>| {
            surviving.contains(&(store, source))
                || target.is_some_and(|id| surviving.contains(&(store, id)))
        };
        let local = ctx.engine().store_number();
        let rows = self
            .local
            .iter()
            .filter(|edge| {
                touches(
                    local,
                    edge.source.entity_id(),
                    edge.target.endpoint().map(crate::EdgeEndpoint::entity_id),
                )
            })
            .copied()
            .collect();
        let mut edges = neighbor_edges_from_rows(ctx, rows);
        edges.extend(self.remote.iter().filter_map(|(store, edge)| {
            let target = match edge.target {
                RemoteEdgeTarget::Visible(id) => Some(id),
                RemoteEdgeTarget::Redacted
                | RemoteEdgeTarget::Forgotten
                | RemoteEdgeTarget::Erased => None,
            };
            if !touches(*store, edge.source, target) {
                return None;
            }
            Some(NeighborEdge {
                source: edge.source.to_string(),
                target: super::wire_ref::format_remote_target(edge.target),
                kind: edge.kind,
            })
        }));
        let mut seen = std::collections::HashSet::new();
        edges.retain(|edge| seen.insert((edge.source.clone(), edge.target.clone(), edge.kind)));
        edges
    }
}

fn parse_rfc3339(
    raw: Option<&str>,
    field: &str,
) -> Result<Option<time::OffsetDateTime>, ToolError> {
    raw.map(|value| {
        let at = time::OffsetDateTime::parse(value, &Rfc3339)
            .map_err(|err| not_a_timestamp(field, err))?;
        // The RFC 3339 parser silently discards digits beyond nanoseconds. It
        // takes a dot between date and time too, so the last dot tells them.
        // Losing a nonzero digit could move an inclusive bound onto a Fact.
        if value.rsplit_once('.').is_some_and(|(_, fraction)| {
            fraction.bytes().take_while(u8::is_ascii_digit).count() > 9
        }) {
            return Err(ToolError::InvalidInput(format!(
                "{field} accepts at most nine fractional second digits"
            )));
        }
        Ok(at)
    })
    .transpose()
}

mod answer;
mod conversations;
mod pagination;
mod plan;
pub(super) mod recall_question;
mod related;
mod said_later;
mod second_ranking;
#[cfg(test)]
mod tests;
