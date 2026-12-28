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
        description = "Omit with order=recency to list."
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
        description = "Clock for since, until and recency. Observed selects local Facts only."
    )]
    pub time_basis: SearchTimeBasis,
    #[serde(default)]
    #[schemars(description = "Inclusive RFC 3339.")]
    pub since: Option<String>,
    #[serde(default)]
    #[schemars(description = "Inclusive RFC 3339.")]
    pub until: Option<String>,
    #[serde(default)]
    #[schemars(description = "Recency lists newest first.")]
    pub order: SearchOrder,
    #[serde(default)]
    #[schemars(description = "Raw query score, 0 to 1.")]
    pub min_score: Option<f32>,
    #[serde(default)]
    #[schemars(description = "Hybrid queries only, 0 to 1.")]
    pub semantic_weight: Option<f32>,
    #[serde(default)]
    #[schemars(description = "One hop. All includes reads.")]
    pub neighbor_edges: crate::NeighborEdges,
    #[serde(default)]
    pub include_body: bool,
    #[serde(default)]
    #[schemars(range(min = 1), description = "Default and maximum 8000.")]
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
    /// ([`caller_input_schema`]); without one only this store's number is accepted.
    #[serde(default)]
    #[schemars(skip)]
    pub stores: Option<Vec<u16>>,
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
    /// `true` when more results or unscanned recency candidates remain inside
    /// the ranking horizon. A bounded recency scan with `min_score` can return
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
    /// The remote port's error, or the deadline error on timeout.
    pub why: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SearchRanking {
    Score,
    Rank,
}

/// A score with five significant digits. An `f32` turned into a JSON number
/// spells the nearest `f64`: 17 digits that a reader pays for and cannot use.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde hands a field to its serializer by reference"
)]
fn five_digits<S: serde::Serializer>(score: &f32, serializer: S) -> Result<S::Ok, S::Error> {
    let short: f64 = format!("{score:.4e}")
        .parse()
        .map_err(serde::ser::Error::custom)?;
    serializer.serialize_f64(short)
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchMemoryOutput {
    /// The UUID of this version.
    pub memory: uuid::Uuid,
    /// The series every version of this memory shares.
    pub series: uuid::Uuid,
    /// Whether this version is the head of its series as the caller sees it.
    /// A search with `supersession: all` answers older versions of a series
    /// beside it, with `false`; a heads-only search answers `true` on every
    /// hit. A version a Goal publishes to the caller is its head for that
    /// caller, though the owner reads a newer one.
    pub is_current: bool,
    pub space: String,
    /// The authoritative owner UUID, independent of the selected space key
    /// and the principal that wrote this memory.
    pub owner: uuid::Uuid,
    /// Present where somebody else wrote it, so that its "I" and "my" are not
    /// the caller's. Absent on the caller's own words and in their own space.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_by: Option<WrittenBy>,
    pub by: uuid::Uuid,
    pub via: Option<uuid::Uuid>,
    pub kind: crate::EntityKind,
    pub schema_id: String,
    #[serde(with = "time::serde::rfc3339")]
    #[schemars(with = "String")]
    pub created_at: time::OffsetDateTime,
    /// When the observation occurred (a backdated import's `observed_at`,
    /// else the write time). Present on every Fact of this store.
    /// Used for recency when `time_basis=observed`.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    pub occurred_at: Option<time::OffsetDateTime>,
    pub snippet: String,
    /// The memory's display title. The snippet stays the matched text.
    /// Absent when the payload has no title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Who said a conversation turn, where, with which tool and when. Absent
    /// when the memory is no turn.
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
    #[serde(serialize_with = "five_digits")]
    pub score: f32,
    /// Raw lexical score before hybrid rank fusion.
    #[serde(serialize_with = "five_digits")]
    pub lexical_score: f32,
    /// Raw best-chunk cosine in `0..=1` before hybrid rank fusion.
    #[serde(serialize_with = "five_digits")]
    pub similarity_score: f32,
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// `Some(true)` when the hydrated `body` was cut to `body_max_chars`;
    /// the untruncated text is available via `proxiima://memory/{id}`.
    /// Present only when a body was hydrated (`include_body=true`).
    #[serde(skip_serializing_if = "Option::is_none")]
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

impl Tool for SearchMemoriesTool {
    const NAME: &'static str = protocol_tool::CORE_SEARCH_MEMORIES;
    const OPEN_WORLD: bool = true;
    const TITLE: &'static str = "Search memories";
    const DESCRIPTION: &'static str = concat!(
        "Search memories by text, or omit query with order=recency to list; filter by kind/schema/tag/time/space. Latest versions only unless supersession=all; pages of at most ",
        crate::ledger!(Proxiima.Search.pageSizeMax),
        ", or ",
        crate::ledger!(Proxiima.Search.listingPageSizeMax),
        " in a listing. Hybrid score uses weighted RRF (k=20) over fixed candidate windows, comparable within its result list. With a query, conversation turns come apart in `conversations`; to page them pass schema_id core/utterance-v1. With a query, their since, until and recency mean when each was said, whatever time_basis; an untimed turn is in no window. `next_turn` is the first line said after it. `turn` names the tool and the day (`said_at`): say those known in an answer drawn from one. Read on from a turn with proxiima://conversation?from=<memory>."
    );
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::ReadOnly);
    // `stores` is rendered per caller (see `caller_input_schema`).
    const CALLER_RENDERED_FIELDS: &'static [&'static str] = &["stores"];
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
            args.kind = args
                .time_basis
                .search_kind(args.kind.map(EntityKind::from))
                .map_err(|why| ToolError::InvalidInput(why.into()))?
                .and_then(MemoryKind::of);

            // Read before any store is asked, so that a bad bound reaches none.
            let place = conversations::turns_answered_in(&args, query.is_some());
            // A bound is judged by the finest clock that reads it: the turns
            // a query answers go by the time said, whatever the rest do.
            let bounds_basis = if query.is_some() && place != TurnPlace::Absent {
                conversations::clock_of_turns(&args)
            } else {
                args.time_basis
            };
            let since = parse_rfc3339(args.since.as_deref(), "since", bounds_basis)?;
            let until = parse_rfc3339(args.until.as_deref(), "until", bounds_basis)?;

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
            // A search that names the turns' schema answers them here. The
            // stores above were chosen by the clock the caller sent.
            if query.is_some() && place == TurnPlace::Memories {
                args.time_basis = conversations::clock_of_turns(&args);
            }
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
            Ok(page.finish())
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
        since,
        until,
        order: args.order,
        supersession: SupersessionStatus::from(args.supersession),
        min_score: args.min_score,
        semantic_weight: args.semantic_weight,
        include_body: args.include_body,
        body_max_chars: effective_body_max_chars(args.body_max_chars),
        neighbor_edges: args.neighbor_edges,
    }
}

/// One entry of a search's answer.
type Hit = Listed<SearchMemoryOutput>;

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

    /// As [`Self::cut`], but words said again leave their place to other ones.
    fn choose(&mut self, shown: u32) {
        let shown = usize::try_from(shown).unwrap_or(usize::MAX);
        self.has_more |= self.hits.len() > shown;
        self.hits = choose(std::mem::take(&mut self.hits), shown);
    }
}

/// An answer in the making: `output` without its lists, whose entries still
/// know the turns they stand for.
struct Page {
    asker: Asker,
    memories: Vec<Hit>,
    turns: Option<OnlyPage>,
    output: SearchMemoriesOutput,
}

impl Page {
    fn hits(&self) -> impl Iterator<Item = &Hit> {
        let turns = self.turns.iter().flat_map(|turns| &turns.hits);
        self.memories.iter().chain(turns)
    }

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

    fn finish(mut self) -> SearchMemoriesOutput {
        let survivors: std::collections::HashSet<String> = self
            .hits()
            .flat_map(hit_memories)
            .map(|memory| memory.to_string())
            .collect();
        retain_surviving_neighbor_edges(&survivors, &mut self.output.neighbor_edges);
        self.output.memories = shown_hits(self.memories);
        self.output.conversations = self.turns.map(|turns| SearchConversations {
            turns: shown_hits(turns.hits),
            has_more: turns.has_more,
        });
        self.output
    }
}

/// The memory a hit shows and the copies it names, joined here or by the
/// store that answered it.
fn hit_memories(hit: &Hit) -> impl Iterator<Item = uuid::Uuid> + '_ {
    let joined_there = hit.shown().copies.iter().map(|copy| copy.memory);
    std::iter::once(hit.shown().memory)
        .chain(hit.copied_memories())
        .chain(joined_there)
}

fn shown_hits(hits: Vec<Hit>) -> Vec<SearchMemoryOutput> {
    hits.into_iter()
        .map(|hit| {
            let (mut shown, copies) = hit.into_parts();
            shown.copies.extend(copies);
            shown
        })
        .collect()
}

async fn search_stores(
    ctx: &ToolCtx,
    args: &SearchMemoriesArgs,
) -> Result<super::other_stores::SearchStores, ToolError> {
    let stores = args.stores.as_deref();
    if args.time_basis == SearchTimeBasis::Observed {
        super::other_stores::local_window(ctx, "time_basis=observed", stores)
    } else if args.skip > 0 {
        super::other_stores::local_window(ctx, "skip", stores)
    } else {
        super::other_stores::route_search(ctx, stores, args.schema_id.as_deref()).await
    }
}

/// `core_search_memories`'s `inputSchema` for one caller: with an
/// other-stores port wired, `stores` is added as an enum of this store's
/// number and every readable store's number, with display names as metadata. Without a port
/// (or when the port does not answer in time) the static schema is
/// returned unchanged.
///
/// # Errors
///
/// Refuses an answered inventory containing local or duplicate store numbers.
pub async fn caller_input_schema(
    ctx: &ToolCtx,
    schema: serde_json::Value,
) -> Result<serde_json::Value, crate::storage_ports::other_stores::OtherStoresError> {
    let Some(service) = super::other_stores::service(ctx) else {
        return Ok(schema);
    };
    let engine = ctx.engine();
    let Some(inventory) = service
        .stores_bounded(super::other_stores::caller(ctx), engine.store_number())
        .await?
    else {
        return Ok(schema);
    };
    Ok(with_stores_property(schema, &inventory))
}

fn with_stores_property(
    mut schema: serde_json::Value,
    inventory: &crate::storage_ports::other_stores::StoreInventory,
) -> serde_json::Value {
    use std::fmt::Write as _;
    let local_number = inventory.local_number();
    let mut names = vec![serde_json::Value::from(local_number)];
    let mut described = vec![
        serde_json::json!({"const": local_number, "description": "This deployment's own memories."}),
    ];
    let mut prose = format!("- `{local_number}`: this deployment's own memories.");
    for info in inventory.remotes() {
        names.push(serde_json::Value::from(info.number));
        described.push(
            serde_json::json!({"const": info.number, "title": info.name, "description": info.description}),
        );
        let _ = write!(
            prose,
            "\n- `{}` ({}): {}",
            info.number, info.name, info.description
        );
    }
    let property = serde_json::json!({
        "type": "array",
        "uniqueItems": true,
        "minItems": 1,
        "items": {"type": "integer", "minimum": 0, "maximum": 65535, "enum": names, "oneOf": described},
        "description": format!(
            "Stores to search; omit for all of them. A schema_id only one store declares searches that store only. Other stores answer on the first page only. A federated page may skip local hits pushed past the limit because the local cursor is kept.\n{prose}"
        ),
    });
    if let Some(properties) = schema
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    {
        properties.insert("stores".into(), property);
    }
    schema
}

/// Fuse this store's page with every other store's hits by reciprocal
/// rank (`Proxiima.Search.rankOffset`, k=20), or newest first for recency, before keeping `limit`. Other
/// stores answer on the first page only. The local page keeps its own cursor,
/// so a local hit the merge pushes past `limit` is not repeated on the next
/// page; a caller that needs every local hit pages with an explicit local number.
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
    let (mut hits, edges) = fuse_store_hits(page, local, answered, request, local_number);
    hits.truncate(usize::try_from(request.limit).unwrap_or(usize::MAX));
    keep_touching_edges(&mut page.output, &hits, edges);
    page.memories = hits;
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
    let (hits, edges) = fuse_store_hits(page, turns.hits, answered, request, local_number);
    turns.hits = hits;
    turns.cut(shown);
    keep_touching_edges(&mut page.output, &turns.hits, edges);
    page.turns = Some(turns);
}

/// Every store's edges, each with the store that answered it.
type StoreEdges = Vec<(u16, crate::storage_ports::other_stores::RemoteEdge)>;

/// One list of every store's hits in the request's order, uncut. A turn that
/// its store sent without `turn` is left out and the store named, so a hit
/// without `turn` is no turn.
fn fuse_store_hits(
    page: &mut Page,
    local: Vec<Hit>,
    answered: Vec<(u16, crate::storage_ports::other_stores::RemoteSearchResult)>,
    request: &crate::storage_ports::other_stores::RemoteSearch,
    local_number: u16,
) -> (Vec<Hit>, StoreEdges) {
    let mut lists = vec![
        local
            .into_iter()
            .map(|mut hit| {
                hit.shown_mut().store = Some(local_number);
                hit
            })
            .collect::<Vec<_>>(),
    ];
    let mut edges = Vec::new();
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
            edges.extend(result.neighbor_edges.into_iter().map(|edge| (store, edge)));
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
            // A question over the turns orders them by the time said
            // (`Proxiima.Search.turnTimeBasis`).
            let by_said = request.query.is_some()
                && request
                    .schema_id
                    .as_deref()
                    .is_some_and(conversations::is_turns);
            // A turn sent without a time comes last.
            merged.sort_by_key(|(hit, _)| {
                let shown = hit.shown();
                std::cmp::Reverse(if by_said {
                    shown.turn.as_ref().and_then(|turn| turn.said_at)
                } else {
                    Some(shown.created_at)
                })
            });
        }
    }
    let ranked = page.output.mode.is_some();
    let hits = merged
        .into_iter()
        .map(|(mut hit, score)| {
            hit.shown_mut().score = if ranked { score } else { 0.0 };
            hit
        })
        .collect();
    (hits, edges)
}

/// A store's edge stays while it touches a hit of that store the list kept,
/// or a copy the hit names.
fn keep_touching_edges(output: &mut SearchMemoriesOutput, hits: &[Hit], edges: StoreEdges) {
    let kept = edges.into_iter().filter(|(store, edge)| {
        hits.iter()
            .filter(|hit| hit.shown().store == Some(*store))
            .flat_map(hit_memories)
            .any(|memory| edge.touches(memory))
    });
    output
        .neighbor_edges
        .extend(kept.map(|(_, edge)| NeighborEdge {
            source: edge.source.to_string(),
            target: super::wire_ref::format_remote_target(edge.target),
            kind: edge.kind,
        }));
}

fn remote_hit_output(
    asker: Asker,
    store: u16,
    hit: crate::storage_ports::other_stores::RemoteHit,
    include_body: bool,
    body_max_chars: usize,
) -> SearchMemoryOutput {
    let (body, body_truncated) = match hit.body.filter(|_| include_body) {
        Some(body) => {
            let (text, cut_here) = truncate_body(&body.text, body_max_chars);
            (Some(text), Some(body.truncated || cut_here))
        }
        None => (None, None),
    };
    SearchMemoryOutput {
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
    let mut merge = MergeKind::of(ranking, args.order);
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
        merge = MergeKind::of(ranking, args.order);
        positions = vec![ListPosition::default(); statements.len()];
        fingerprint = statements_fingerprint(query, args, since, until, mode, &statements);
    }
    let ranked = ranked_lists(&statements, positions, results)?;
    refuse_purged_cursor(resumed.as_ref(), &ranked.purge_epochs)?;
    degraded_to_lexical |= ranked.degraded_to_lexical;
    let (mut memories, has_more, next_cursor) = paginate_search_results(
        ctx,
        args,
        merge,
        ranked.lists,
        prepared.limit as usize,
        ranked.any_space_has_more,
        ranked.recency_resume_before,
        after.as_ref().and_then(PageCursor::keyset),
        &base_fp,
        &fingerprint,
        degraded_fp.as_deref(),
        routed_query,
        resumed.map(|resumed| resumed.plan),
        &ranked.purge_epochs,
        &statements,
    )
    .await?;
    if shared.merges_copies {
        // The cursor resumes after the last row read, not the last one shown.
        memories = merge_copies(memories);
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

    let mut page = Page {
        asker: Asker::of(ctx),
        memories,
        turns,
        output: SearchMemoriesOutput {
            mode: query.map(|_| mode),
            degraded_to_lexical,
            ranking,
            memories: Vec::new(),
            conversations: None,
            neighbor_edges: Vec::new(),
            next_cursor,
            has_more,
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
        page.output.neighbor_edges = edges;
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
                embed_owner_routes(mode, query, routed),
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

/// Page the merged lists. A vector-scored page with a next page stores its
/// plan before it answers, so the next page continues on any replica.
#[allow(clippy::too_many_arguments)]
async fn paginate_search_results(
    ctx: &ToolCtx,
    args: &SearchMemoriesArgs,
    merge: MergeKind,
    lists: Vec<RankedList>,
    page_len: usize,
    any_space_has_more: bool,
    recency_resume_before: Option<(time::OffsetDateTime, MemoryId)>,
    after: Option<SearchCursor>,
    base_fp: &str,
    fingerprint: &str,
    degraded_fp: Option<&str>,
    routed_query: bool,
    existing_plan_id: Option<uuid::Uuid>,
    purge_epochs: &[(crate::OwnerId, u64)],
    statements: &[Statement],
) -> Result<(Vec<Hit>, bool, Option<String>), ToolError> {
    let has_vector_plan = routed_query
        && statements
            .iter()
            .any(|statement| statement.arm.semantic().is_some());
    let cursor_fingerprint = if routed_query && !has_vector_plan {
        degraded_fp.unwrap_or(fingerprint)
    } else {
        fingerprint
    };
    let plan_id = has_vector_plan.then(|| existing_plan_id.unwrap_or_else(uuid::Uuid::new_v4));
    let mint_plan_id = || plan_id;
    let page = match merge {
        MergeKind::Keyset => paginate_merged_outputs_with_plan(
            lists.into_iter().flat_map(|list| list.rows).collect(),
            args.order,
            args.time_basis,
            page_len,
            any_space_has_more,
            recency_resume_before,
            after,
            cursor_fingerprint,
            mint_plan_id,
        ),
        MergeKind::Rank => paginate_rank_fused_with_plan(
            lists,
            args.time_basis,
            page_len,
            any_space_has_more,
            cursor_fingerprint,
            mint_plan_id,
        ),
    };
    if let Some(plan_id) = plan_id
        && existing_plan_id.is_none()
        && page.2.is_some()
    {
        let plan = crate::SearchContinuationPlan {
            base_fingerprint: base_fp.to_owned(),
            fingerprint: fingerprint.to_owned(),
            body: freeze_plan(statements, purge_epochs).encode(),
        };
        ctx.engine()
            .search_continuations()
            .store_search_continuation(plan_id, &plan)
            .await?;
    }
    Ok(page)
}

/// Hydrate one-hop neighbor edges once from one list's hits and the copies
/// they name, strictly per hit Owner so embedding-route statement grouping
/// never changes which neighbor edges are returned.
async fn hydrate_neighbor_edges(
    ctx: &ToolCtx,
    authorized: &std::collections::HashMap<crate::OwnerId, crate::engine::AuthorizedSearchOwner>,
    hits: impl Iterator<Item = &Hit>,
    scope: crate::EdgeScope,
) -> Result<Vec<NeighborEdge>, ToolError> {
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
    let mut edges = Vec::new();
    for rows in per_owner {
        edges.extend(neighbor_edges_from_rows(ctx, rows));
    }
    Ok(edges)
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
    let embedded = per_space(
        clients
            .iter()
            .map(|(client, _)| embed_query_for_search(client, query))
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
    embed_owner_routes(requested, query, routed).await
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
    match (after.map(PageCursor::resume_ref), merge) {
        (None, _) => Ok(vec![ListPosition::default(); statements.len()]),
        // A keyset is a per-row predicate, so every list takes the same one
        // and the re-merge is exactly the next page of the merged order.
        (Some(ResumePointRef::Keyset(cursor)), MergeKind::Keyset) => Ok(vec![
            ListPosition {
                after: Some(cursor),
                consumed: 0,
            };
            statements.len()
        ]),
        (Some(ResumePointRef::Ranked(ranked)), MergeKind::Rank) => Ok(statements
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
    output: SearchMemoryOutput,
    /// The turn's whole text, where the search lists each message once.
    turn_text: Option<String>,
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
    if !matches!(args.order, SearchOrder::Recency) {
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
    if args.skip > 0 && (has_query || !matches!(args.order, SearchOrder::Recency)) {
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
        order: args.order,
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
            let recency_at = args
                .time_basis
                .recency_at(&row, args.query.is_some())
                .ok_or_else(|| {
                    ToolError::Storage(crate::StorageError::Internal(
                        "observed search returned a memory without an occurrence".into(),
                    ))
                })?;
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

/// Sort the merged cross-space rows, cut the page, and mint the next
/// opaque cursor from the last emitted row. `seen` accumulates across
/// pages so storage can widen its relevance overfetch window.
#[cfg(test)]
fn paginate_merged_outputs(
    all_memories: Vec<RankedMemoryOutput>,
    order: SearchOrder,
    page_len: usize,
    any_space_has_more: bool,
    after: Option<SearchCursor>,
    fingerprint: &str,
) -> (Vec<SearchMemoryOutput>, bool, Option<String>) {
    let (hits, has_more, cursor) = paginate_merged_outputs_with_plan(
        all_memories,
        order,
        SearchTimeBasis::Created,
        page_len,
        any_space_has_more,
        None,
        after,
        fingerprint,
        || None,
    );
    (shown_hits(hits), has_more, cursor)
}

#[allow(clippy::too_many_arguments)]
fn paginate_merged_outputs_with_plan(
    mut all_memories: Vec<RankedMemoryOutput>,
    order: SearchOrder,
    time_basis: SearchTimeBasis,
    page_len: usize,
    any_space_has_more: bool,
    recency_resume_before: Option<(time::OffsetDateTime, MemoryId)>,
    after: Option<SearchCursor>,
    fingerprint: &str,
    mint_plan_id: impl FnOnce() -> Option<uuid::Uuid>,
) -> (Vec<Hit>, bool, Option<String>) {
    sort_ranked_outputs(&mut all_memories, order);
    let had_recency_resume =
        recency_resume_before.is_some() && matches!(order, SearchOrder::Recency);
    let recency_resume_before = if let Some(resume) = recency_resume_before
        && matches!(order, SearchOrder::Recency)
    {
        all_memories.retain(|item| {
            (item.recency_at, item.output.memory) >= (resume.0, resume.1.into_inner())
        });
        // When a full page already exists at or newer than `resume`, the last
        // emitted row is >= `resume` and must be the cursor so hits between the
        // last emitted row and `resume` from other statements are never skipped.
        if page_len > 0 && all_memories.len() >= page_len {
            None
        } else {
            Some(resume)
        }
    } else {
        None
    };
    let has_more = any_space_has_more || all_memories.len() > page_len || had_recency_resume;
    all_memories.truncate(page_len);
    let next_cursor = if let Some((resume_at, resume_id)) = recency_resume_before {
        let seen = after
            .map_or(0, |cursor| cursor.seen())
            .saturating_add(u32::try_from(all_memories.len()).unwrap_or(u32::MAX));
        let cursor = SearchCursor::Recency {
            time_basis,
            recency_at: resume_at,
            memory_id: resume_id,
            seen,
        };
        let wire = match mint_plan_id() {
            Some(plan) => PageCursor::Routed(RoutedCursor {
                resume: ResumePoint::Keyset(cursor),
                plan,
            }),
            None => PageCursor::Keyset(cursor),
        };
        Some(encode_cursor(&wire, fingerprint))
    } else if has_more && !all_memories.is_empty() {
        let last = all_memories.last().expect("non-empty page");
        let seen = after
            .map_or(0, |cursor| cursor.seen())
            .saturating_add(u32::try_from(all_memories.len()).unwrap_or(u32::MAX));
        let cursor = match order {
            SearchOrder::Relevance => SearchCursor::Relevance {
                time_basis,
                score_bits: last.output.score.to_bits(),
                memory_id: MemoryId::new(last.output.memory),
                seen,
            },
            SearchOrder::Recency => SearchCursor::Recency {
                time_basis,
                recency_at: last.recency_at,
                memory_id: MemoryId::new(last.output.memory),
                seen,
            },
        };
        let wire = match mint_plan_id() {
            Some(plan) => PageCursor::Routed(RoutedCursor {
                resume: ResumePoint::Keyset(cursor),
                plan,
            }),
            None => PageCursor::Keyset(cursor),
        };
        Some(encode_cursor(&wire, fingerprint))
    } else {
        None
    };
    let memories = all_memories
        .into_iter()
        .map(RankedMemoryOutput::into_hit)
        .collect();
    (memories, has_more, next_cursor)
}

/// Reciprocal-rank fusion over lists whose scores are on different scales.
///
/// Every memory sits in exactly one Owner's list, so its fused score
/// `1 / (k + rank)` orders exactly as its rank does, for any `k`: fusion is
/// interleaving the lists by rank, ties to the higher UUID.
///
/// A row's rank is its list's `consumed` plus its place in this fetch, so
/// the merged order is `(rank asc, memory_id desc)` across all pages. Each
/// list's emitted rows are a prefix of that list, so the next page resumes
/// every list from its own last emitted row.
#[cfg(test)]
fn paginate_rank_fused(
    lists: Vec<RankedList>,
    page_len: usize,
    any_space_has_more: bool,
    fingerprint: &str,
) -> (Vec<SearchMemoryOutput>, bool, Option<String>) {
    let (hits, has_more, cursor) = paginate_rank_fused_with_plan(
        lists,
        SearchTimeBasis::Created,
        page_len,
        any_space_has_more,
        fingerprint,
        || None,
    );
    (shown_hits(hits), has_more, cursor)
}

fn paginate_rank_fused_with_plan(
    lists: Vec<RankedList>,
    time_basis: SearchTimeBasis,
    page_len: usize,
    any_space_has_more: bool,
    fingerprint: &str,
    mint_plan_id: impl FnOnce() -> Option<uuid::Uuid>,
) -> (Vec<Hit>, bool, Option<String>) {
    let mut ranked: Vec<(u32, usize, RankedMemoryOutput)> = Vec::new();
    let mut positions: Vec<(crate::OwnerId, ListPosition)> = Vec::with_capacity(lists.len());
    for (index, list) in lists.into_iter().enumerate() {
        let mut rank = list.position.consumed;
        for row in list.rows {
            rank = rank.saturating_add(1);
            ranked.push((rank, index, row));
        }
        positions.push((list.owner, list.position));
    }
    ranked.sort_by(|(a_rank, _, a), (b_rank, _, b)| {
        a_rank
            .cmp(b_rank)
            .then_with(|| b.output.memory.cmp(&a.output.memory))
    });
    let has_more = any_space_has_more || ranked.len() > page_len;
    ranked.truncate(page_len);
    let next_cursor = (has_more && !ranked.is_empty()).then(|| {
        for (_, index, row) in &ranked {
            let position = &mut positions[*index].1;
            position.consumed = position.consumed.saturating_add(1);
            position.after = Some(SearchCursor::Relevance {
                time_basis,
                score_bits: row.output.score.to_bits(),
                memory_id: MemoryId::new(row.output.memory),
                seen: position.consumed,
            });
        }
        let lists = positions
            .iter()
            .filter_map(|(owner, position)| {
                position.after.map(|after| RankedListCursor {
                    owner: owner.to_string(),
                    after,
                    consumed: position.consumed,
                })
            })
            .collect();
        let ranked_cursor = RankedCursor { lists };
        let wire = match mint_plan_id() {
            Some(plan) => PageCursor::Routed(RoutedCursor {
                resume: ResumePoint::Ranked(ranked_cursor),
                plan,
            }),
            None => PageCursor::Ranked(ranked_cursor),
        };
        encode_cursor(&wire, fingerprint)
    });
    let memories = ranked
        .into_iter()
        .map(|(_, _, row)| row.into_hit())
        .collect();
    (memories, has_more, next_cursor)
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
#[serde(untagged)]
enum ResumePoint {
    Keyset(SearchCursor),
    Ranked(RankedCursor),
}

enum ResumePointRef<'a> {
    Keyset(SearchCursor),
    Ranked(&'a RankedCursor),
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
    Keyset(SearchCursor),
    Ranked(RankedCursor),
}

impl PageCursor {
    const fn keyset(&self) -> Option<SearchCursor> {
        match self {
            Self::Keyset(cursor)
            | Self::Routed(RoutedCursor {
                resume: ResumePoint::Keyset(cursor),
                ..
            }) => Some(*cursor),
            Self::Ranked(_)
            | Self::Routed(RoutedCursor {
                resume: ResumePoint::Ranked(_),
                ..
            }) => None,
        }
    }

    const fn resume_ref(&self) -> ResumePointRef<'_> {
        match self {
            Self::Keyset(cursor)
            | Self::Routed(RoutedCursor {
                resume: ResumePoint::Keyset(cursor),
                ..
            }) => ResumePointRef::Keyset(*cursor),
            Self::Ranked(ranked)
            | Self::Routed(RoutedCursor {
                resume: ResumePoint::Ranked(ranked),
                ..
            }) => ResumePointRef::Ranked(ranked),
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
        args.order,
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
/// cap. A caller who wants no bodies has `include_body=false` for that.
fn validate_body_max_chars(requested: Option<usize>) -> Result<(), ToolError> {
    if requested == Some(0) {
        return Err(ToolError::InvalidInput(
            "body_max_chars must be >= 1 when provided; use include_body=false to skip bodies"
                .into(),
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
    // Omitted `stores` takes the default route; an empty list names none.
    if args.stores.as_ref().is_some_and(Vec::is_empty) {
        return Err(ToolError::InvalidInput(
            "stores must name at least one store when given".into(),
        ));
    }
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
        output: SearchMemoryOutput {
            turn,
            next_turn,
            person_reply,
            replies_to,
            ..search_memory_output(asker, space, row, tags, title, body, citation)
        },
        turn_text: None,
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
) -> SearchMemoryOutput {
    let (body, body_truncated) = body.unzip();
    SearchMemoryOutput {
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

/// Embed the query in `embed`'s space, mapping provider failure to a
/// caller-actionable message. The caller decides whether that message
/// hard-fails (pure Semantic) or degrades the Owner to lexical (Hybrid).
async fn embed_query_for_search(
    embed: &BoundEmbeddingClient,
    query: &str,
) -> Result<crate::SpaceVector, String> {
    use tracing::Instrument as _;
    crate::stage_timing::timed(
        "query_embedding",
        embed.embed_query(query, crate::embedding::QueryTask::DEFAULT),
    )
    .instrument(
        tracing::debug_span!(target: "proxiima::stage_timing", "query_embedding", work = "query"),
    )
    .await
    .map_err(|err| {
        tracing::warn!(error = %err, "embedding provider failed");
        EMBEDDING_PROVIDER_UNAVAILABLE.to_string()
    })
}

// `Proxiima.Search.neighborEdgeEligible`.
fn retain_surviving_neighbor_edges(
    surviving: &std::collections::HashSet<String>,
    edges: &mut Vec<NeighborEdge>,
) {
    let mut seen_edges = std::collections::HashSet::new();
    edges.retain(|edge| {
        let touches = surviving.contains(&edge.source) || surviving.contains(&edge.target);
        // Short-circuit so only edges that touch the page are marked seen.
        touches && seen_edges.insert((edge.source.clone(), edge.target.clone(), edge.kind))
    });
}

fn parse_rfc3339(
    raw: Option<&str>,
    field: &str,
    basis: SearchTimeBasis,
) -> Result<Option<time::OffsetDateTime>, ToolError> {
    raw.map(|value| {
        let at = time::OffsetDateTime::parse(value, &Rfc3339)
            .map_err(|err| not_a_timestamp(field, err))?;
        // The RFC 3339 parser silently discards digits beyond nanoseconds.
        // Losing a nonzero digit could move an inclusive bound onto a Fact.
        if basis == SearchTimeBasis::Observed
            && value.split_once('.').is_some_and(|(_, fraction)| {
                fraction.bytes().take_while(u8::is_ascii_digit).count() > 9
            })
        {
            return Err(ToolError::InvalidInput(format!(
                "{field} accepts at most nine fractional second digits for observed searches"
            )));
        }
        Ok(at)
    })
    .transpose()
}

mod conversations;
mod plan;
pub(super) mod recall_question;
mod related;
#[cfg(test)]
mod tests;
