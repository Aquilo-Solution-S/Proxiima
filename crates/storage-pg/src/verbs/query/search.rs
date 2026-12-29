//! `core_search_memories` — projection-first content search.
//!
//! **ONE ranked call per participating spiice.** Not one per schema:
//! a memory has one projection row, which names its schema and carries the
//! vector, the tags and the language, so the whole of a spiice's lexical
//! surface is a composite-index scan with `schema_id` as a row predicate.
//!
//! 1. **ranked** — one call over `<spiice>.projection`. The owner is
//!    an Index Cond on the composite `gin(owner_id, search_tsv)`,
//!    `schema_id = ANY(..)` narrows to the participating schemas, the score
//!    windows come from the spiice's DECLARATION, and the candidate budget
//!    is the spiice's declared `overfetch_k`. Where the bands rank every
//!    exact match above every rescue match, the call reads rescue matches
//!    only for the window the exact matches leave ([`LexicalCandidates`]).
//! 2. **substring** — at most ONE more statement, over exactly the schemas
//!    the ranked arm returned nothing for, and only where the schema
//!    declares an arm. `SubstringArm::Off` contributes no statement and no
//!    rows. There is no blanket "GIN missed, re-query with `LIKE`" retry;
//!    the arm is opt-in per schema.
//! 3. **admit** — owner + optional current-head on the hit `t`s;
//!    `schema_id` is on `memory`. The projection's `owner_id` is an
//!    index accelerator; admit still filters `memory.owner_id`, so
//!    authorization never rests on the copy. Both candidate arms ALSO
//!    apply every filter this step applies — supersession and kind — because
//!    a window spent on rows this step will drop is a window that returns
//!    fewer results than the corpus contains, at a wrong band or not at
//!    all. See [`admit_side_restriction`]. A semantic search skips this
//!    step: its one leg's last round already admitted every hit with this
//!    statement narrowed further, so the page takes those rows.
//! 4. **snippets** — one statement, a primary-key lookup per distinct sidecar
//!    present in the PAGE, after admission and paging have run. The text lives in
//!    exactly one place and is fetched for at most `limit` rows
//!    instead of for the whole candidate window.
//! 5. **pins** — engine neighbor load, only if the caller asked
//!
//! Every eligible declared projection participates in unscoped search.
//! Tags narrow rows and require the schema to declare a `tag_column`.
//! Participating spiices declare `BandComparability::CoreBands` and
//! `RankSource::Projection` — a score this merge cannot compare and a shape
//! this renderer cannot serve are both exclusions the contract states. The
//! semantic arm honours the same scope: its candidate scan requires one
//! of those spiices' projection rows to satisfy the schema set and the
//! request's optional tag predicate before a candidate is accepted.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroU16;

use crate::error::map_err;
use crate::pg_enums::PgMemoryKind;
use crate::projection::{projection_key_ident, sidecar_text_sql};
use crate::tuning::PgTuning;
use crate::vector_index::{Narrowing, TimeWindow};
use crate::verbs::fact_embeddings::since_floor;
use proxiima_core::spiice::{
    Band, BandComparability, LanguagePolicy, SubstringArm, TS_RANK_NORMALIZATION_NONE,
};
use proxiima_core::storage_ports::{
    CandidateBound, VectorCandidate, VectorCandidateFilter, VectorCandidateKind,
    VectorCandidatePage,
};
use proxiima_core::verbs::query::{
    ConversationFrom, ConversationListing, EntityKind, MemorySearchPage, MemorySearchRequest,
    MemorySearchResult, MemorySearchScope, SearchCursor, SearchMode, SearchOrder, SearchTimeBasis,
    SupersessionStatus, TagMatch, like_pattern, search_page_limit,
};
use proxiima_core::verbs::schema::{MemorySearchProjection, PayloadKind, RenderBands};
use proxiima_core::{
    FactPayload, MemoryId, MemoryKind, NextTurn, OwnerId, SchemaId, Speaker, StorageError,
    UtteranceV1,
};
use proxiima_core::{PgIdent, SqlText};
use sqlx::{PgConnection, Postgres};

use super::embedding_candidates::{SEMANTIC_SCAN_CAP, next_candidate_window};
use super::lineage::load_snippets_on_connection;
use super::memories::{TagSpec, tag_predicate};

mod hybrid;
mod observed;
mod searched;

use hybrid::{HYBRID_CANDIDATE_WINDOW, apply_hybrid_fusion, uses_hybrid_fusion};
pub(crate) use searched::Searched;

/// How far past the caller's `limit` one statement fetches before the merge
/// trims. The CAP is declared — [`ProjectionSpec::overfetch_k`], a
/// shard-level property and therefore the spiice's — but the request
/// scaling has no contract home, because it is a function of the request
/// rather than of the shard.
const REQUEST_OVERFETCH_FACTOR: u32 =
    proxiima_core::ledger!(Proxiima.Search.requestOverfetchFactor);

/// The vector candidates' bind in the semantic admission statement…
const SEMANTIC_CANDIDATES_BIND: NonZeroU16 = NonZeroU16::new(7).unwrap();
/// …the tag array's, when the request has tags…
const SEMANTIC_TAGS_BIND: NonZeroU16 = NonZeroU16::new(8).unwrap();
/// …and then the first of the per-spiice schema sets', one per participating
/// spiice in `spiices` order.
const SEMANTIC_SCHEMA_BIND_BASE: NonZeroU16 = NonZeroU16::new(9).unwrap();

#[derive(Debug, Clone)]
struct Hit {
    t: uuid::Uuid,
    // Membership is distinct from a zero raw score.
    lexical_score: Option<f32>,
    similarity_score: Option<f32>,
}

impl Hit {
    fn lexical(t: uuid::Uuid, score: f32) -> Self {
        Self {
            t,
            lexical_score: Some(score.max(0.0)),
            similarity_score: None,
        }
    }
}

/// The ranked arm's row. `schema_id` rides along because the substring arm's
/// trigger is per-SCHEMA: one statement per spiice has no per-projection
/// signal, and reading the trigger as "the spiice's ranked arm returned
/// nothing" would LOSE rows — a query matching a note by lexeme and an
/// utterance only by substring must still return the utterance. One extra
/// column in the select list buys that.
#[derive(Debug, Clone, sqlx::FromRow)]
struct RankedRow {
    t: uuid::Uuid,
    schema_id: String,
    lexical_score: f32,
}

#[derive(Debug, sqlx::FromRow)]
struct SubstringRow {
    t: uuid::Uuid,
    lexical_score: f32,
}

#[derive(Debug, sqlx::FromRow)]
struct AdmitRow {
    series: uuid::Uuid,
    is_current: bool,
    owner_id: uuid::Uuid,
    by: uuid::Uuid,
    via: Option<uuid::Uuid>,
    t: uuid::Uuid,
    /// A Goal has none.
    kind: Option<PgMemoryKind>,
    schema_id: String,
    created_at: time::OffsetDateTime,
    occurred_at: Option<time::OffsetDateTime>,
}

/// An admitted memory, and whether the vector leg may rank it.
#[derive(Debug, sqlx::FromRow)]
struct SemanticAdmitRow {
    #[sqlx(flatten)]
    row: AdmitRow,
    similar: bool,
}

/// Search as `scope`, in one read: every candidate, admission and snippet
/// statement runs on it, one after the other.
pub(crate) async fn search_memories(
    pool: &sqlx::PgPool,
    scope: &proxiima_core::OwnerScope,
    req: &MemorySearchRequest,
    projections: &[MemorySearchProjection],
    tuning: &PgTuning,
    vectors: &crate::vector_index::StoreVectors,
) -> Result<MemorySearchPage, StorageError> {
    let mut settings = SqlText::new("");
    let shown_by_goals = match req.scope {
        // An owner search reads as its owners alone: no Goal adds one in any
        // statement of this read.
        MemorySearchScope::Owner(_) | MemorySearchScope::Owners(_) => {
            settings.push("; SELECT set_config('app.goal_subject', '', true)");
            false
        }
        MemorySearchScope::Readable => scope.goal_principal().is_some(),
    };
    match (req.mode, vectors) {
        // Only the store's own index walks HNSW in this read.
        (SearchMode::Semantic | SearchMode::Hybrid, crate::vector_index::StoreVectors::Local) => {
            settings
                .push("; ")
                .push_text(&crate::pgvector::set_hnsw_search_sql(tuning));
        }
        (SearchMode::Lexical, _) | (_, crate::vector_index::StoreVectors::Remote(_)) => {}
    }
    let mut read = crate::owner_scope::begin_owner_read_with(pool, scope, &settings).await?;
    // Requested owners narrow the authenticated routes; they never add
    // authority. Goal candidates include exact admitted publications.
    let searched = Searched::of(req.kind);
    let authenticated: Vec<uuid::Uuid> = if shown_by_goals || searched == Searched::Goals {
        sqlx::query_scalar(match searched {
            Searched::Memories => SEARCH_OWNERS_SQL,
            Searched::Goals => "SELECT proxiima_core.goal_search_owner_ids()",
        })
        .fetch_one(&mut *read)
        .await
        .map_err(map_err)?
    } else {
        crate::owner_scope::search_owners(scope)
    };
    let mut req = req.clone();
    align_bounds(&mut req)?;
    req.read_owners
        .retain(|owner| authenticated.contains(&owner.into_inner()));
    search_memories_on_connection(&mut read, &req, projections, vectors).await
}

/// Moves both bounds inwards to a tick PostgreSQL holds, so that a statement
/// that compares ids and one that compares times admit the same memories.
fn align_bounds(req: &mut MemorySearchRequest) -> Result<(), StorageError> {
    const TICK_NS: u32 = proxiima_core::ledger!(Proxiima.Memory.occurrenceQuantumNanoseconds);
    if let Some(since) = &mut req.since {
        let ns = since.nanosecond();
        let advance = ns.next_multiple_of(TICK_NS) - ns;
        *since = since
            .checked_add(time::Duration::nanoseconds(i64::from(advance)))
            .ok_or_else(|| {
                StorageError::ConstraintViolation("since exceeds the last observation tick".into())
            })?;
    }
    if let Some(until) = &mut req.until {
        let remainder = until.nanosecond() % TICK_NS;
        *until -= time::Duration::nanoseconds(i64::from(remainder));
    }
    Ok(())
}

async fn search_memories_on_connection(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    projections: &[MemorySearchProjection],
    vectors: &crate::vector_index::StoreVectors,
) -> Result<MemorySearchPage, StorageError> {
    let searched = Searched::of(req.kind);
    // Goals are listed by their own read, by state and motivation.
    let lists_goals = req.query.is_none() && searched == Searched::Goals;
    if lists_goals || req.limit == 0 {
        return Ok(MemorySearchPage {
            results: Vec::new(),
            has_more: false,
            candidate_bound: if lists_goals {
                CandidateBound::Complete
            } else {
                CandidateBound::Bounded
            },
            recency_resume_before: None,
            purge_epochs: Vec::new(),
        });
    }
    if let Some(after) = req.after {
        after
            .check_order(req.order, req.time_basis)
            .map_err(|why| StorageError::ConstraintViolation(why.into()))?;
    }
    let limit = search_page_limit(req.limit, req.query.as_deref());
    let spiices = core_search_spiices(req, projections);
    if req.query.is_none() {
        let mut page = listing_on_connection(&mut *connection, req, &spiices, limit).await?;
        hydrate_snippets_on_connection(&mut *connection, projections, searched, &mut page.results)
            .await?;
        return Ok(page);
    }
    let mut hits = SearchHits {
        rows: BTreeMap::new(),
        bound: CandidateBound::Complete,
        recency_resume_before: None,
    };
    // Every result of a page is admitted by one statement, so under
    // READ COMMITTED a page reads its memories at one snapshot.
    let mut purge_epochs = Vec::new();
    let mut admitted = match req.mode {
        SearchMode::Lexical => {
            merge_hits(
                &mut hits,
                scan_spiices_on_connection(&mut *connection, req, &spiices, limit, true).await?,
            );
            admit_hits_on_connection(&mut *connection, req, &hits.rows).await?
        }
        SearchMode::Semantic => {
            let semantic = scan_embeddings_on_connection(
                connection,
                req,
                &spiices,
                candidate_overfetch(req, limit, SEMANTIC_SCAN_CAP),
                vectors,
                &HitBatch::empty(),
            )
            .await?;
            merge_hits(&mut hits, semantic.batch);
            purge_epochs = semantic.purge_epochs;
            admitted_results(req, &hits.rows, semantic.admitted)
        }
        SearchMode::Hybrid => {
            let (lexical, semantic) =
                scan_hybrid_legs_on_connection(connection, req, &spiices, limit, vectors).await?;
            merge_hits(&mut hits, lexical);
            match semantic {
                Some(semantic) => {
                    merge_hits(&mut hits, semantic.batch);
                    purge_epochs = semantic.purge_epochs;
                    admitted_results(req, &hits.rows, semantic.admitted)
                }
                None => admit_hits_on_connection(&mut *connection, req, &hits.rows).await?,
            }
        }
    };
    if uses_hybrid_fusion(req) {
        hits.bound = hits
            .bound
            .combine(apply_hybrid_fusion(req, &mut admitted, &hits.rows));
    }
    // `Proxiima.Search.candidateStages`.
    let mut page = page_hits(req, limit, admitted, hits.bound, hits.recency_resume_before);
    page.purge_epochs = purge_epochs;
    hydrate_snippets_on_connection(&mut *connection, projections, searched, &mut page.results)
        .await?;
    Ok(page)
}

/// The top-K window covers the requested page when the declared cap meets
/// demand and candidate selection is complete. A cap below demand can
/// produce a bounded page.
fn overfetch(limit: u32, overfetch_k: u32, after: Option<SearchCursor>) -> u32 {
    let base = limit.saturating_mul(REQUEST_OVERFETCH_FACTOR).max(limit);
    // Relevance candidates are ranked from the beginning before the cursor
    // is applied. Retain room for the prior rows, this page, and a has_more
    // witness even when the caller shrinks its page size. Recency keysets
    // already filter the lexical SQL and keep their existing scan budget.
    let needed = match after {
        Some(SearchCursor::Relevance { seen, .. }) => seen.saturating_add(limit).saturating_add(1),
        _ => base,
    };
    // The window grows by doubling, not with every page: a wider approximate
    // scan can find rows that rank above the cursor, and no later page shows
    // them (docs/operate.md), so the fewer windows a search goes through the
    // fewer rows it loses.
    let steps = needed
        .div_ceil(base.max(1))
        .checked_next_power_of_two()
        .unwrap_or(u32::MAX);
    base.saturating_mul(steps).min(overfetch_k)
}

/// Hybrid retains one fixed window regardless of page size, cursor depth,
/// or requested output order. Neither clock follows similarity rank. Keep
/// the same `Proxiima.Search.semanticScanCap` on every semantic recency page
/// so shrinking a page cannot remove candidates before the cursor is applied.
fn candidate_overfetch(req: &MemorySearchRequest, limit: u32, cap: u32) -> u32 {
    // `Proxiima.Search.candidateHorizon` and `Proxiima.Search.recency_horizon`.
    if uses_hybrid_fusion(req) {
        HYBRID_CANDIDATE_WINDOW.min(cap)
    } else if req.mode == SearchMode::Semantic && req.order == SearchOrder::Recency {
        cap
    } else {
        overfetch(limit, cap, req.after)
    }
}

fn candidate_order(req: &MemorySearchRequest) -> SearchOrder {
    if uses_hybrid_fusion(req) {
        SearchOrder::Relevance
    } else {
        req.order
    }
}

/// One spiice's participating schemas, grouped for the ONE statement that
/// serves them.
///
/// Every property that statement can spell only once — the lexical
/// configuration, the score windows, the weight array — is read off
/// [`Self::head`], and freeze is what makes that legal: a spiice declaring
/// `RankSource::Projection` whose schemas disagree about any of them is a
/// registry error, not a query-build-time `StorageError` on a hot path.
struct SpiiceScan<'a> {
    schemas: Vec<&'a MemorySearchProjection>,
    /// The windows this spiice's statements render, taken off the head.
    ///
    /// Held rather than looked up: [`Self::new`] is the only way to build a
    /// scan and it refuses a head with no render bands, so every renderer
    /// below reads a value freeze proved instead of resolving three names
    /// by string on the query path.
    bands: RenderBands,
}

impl<'a> SpiiceScan<'a> {
    /// A scan over schemas the selection has already admitted.
    ///
    /// `None` for an empty set or a head that declares no render bands —
    /// both of which `core_search_spiices` filters out before it gets here,
    /// which is what makes [`Self::bands`] total.
    fn new(schemas: Vec<&'a MemorySearchProjection>) -> Option<Self> {
        let bands = schemas.first()?.render_bands?;
        Some(Self { schemas, bands })
    }

    /// A projection table holds memories or Goals, never both.
    fn searched(&self) -> Searched {
        Searched::declared(self.head().kind)
    }

    fn schema_ids(&self) -> Vec<&'a str> {
        self.schemas.iter().map(|p| p.schema_id.as_str()).collect()
    }

    /// The schema whose declaration the spiice-wide statement renders.
    fn head(&self) -> &'a MemorySearchProjection {
        self.schemas[0]
    }
}

fn core_search_spiices<'a>(
    req: &MemorySearchRequest,
    projections: &'a [MemorySearchProjection],
) -> Vec<SpiiceScan<'a>> {
    let mut by_schema = BTreeMap::<&str, &MemorySearchProjection>::new();
    // `Proxiima.Search.projectionRequirements`.
    for projection in projections {
        // A spiice's score enters this merge only if its spiice
        // says the score is comparable, and only if its read shape is one
        // this renderer can serve.
        if !has_comparable_renderer_bands(projection) {
            continue;
        }
        if !payload_kind_matches(req.kind, projection.kind) {
            continue;
        }
        if let Some(schema_id) = &req.schema_id
            && projection.schema_id != *schema_id
        {
            continue;
        }
        if req
            .exclude_schema_ids
            .iter()
            .any(|excluded| excluded == projection.schema_id.as_str())
        {
            continue;
        }
        if !req.tags.is_empty() && projection.tag_column.is_none() {
            continue;
        }
        // Keyed by schema, not by sidecar table: the scan filters the
        // projection row's `schema_id`, so a table shared by two schemas must
        // be scanned for both.
        by_schema
            .entry(projection.schema_id.as_str())
            .or_insert(projection);
    }
    // `projection_table` IS the spiice: `ProjectionSpec::table`, one per
    // spiice by construction, in the spiice's own schema.
    let mut by_spiice = BTreeMap::<&str, Vec<&MemorySearchProjection>>::new();
    for projection in by_schema.into_values() {
        by_spiice
            .entry(projection.projection_table.as_str())
            .or_default()
            .push(projection);
    }
    by_spiice
        .into_values()
        .filter_map(SpiiceScan::new)
        .collect()
}

/// The listing statement with its binds so far. It lists each row's admission
/// id and its time on the requested clock.
type ListingQuery<'q> = sqlx::query::QueryAs<
    'q,
    Postgres,
    (uuid::Uuid, time::OffsetDateTime),
    sqlx::postgres::PgArguments,
>;

/// When `m` was stored, which its id says.
const STORED: &str = "proxiima_core.memory_created_at(m.t)";
/// The day `m` is about: when a Fact happened or was said, and [`STORED`] for
/// every other memory, which has no such time (`Proxiima.Query.clockTime`,
/// `Proxiima.Memory.occurrenceSource`).
const OBSERVED: &str = "COALESCE(m.occurred_at, proxiima_core.memory_created_at(m.t))";

/// The ids stored within a window: the first inside, and the first after it.
/// An id tells whole milliseconds, so that one is the first at or past the next
/// instant.
fn stored_window(
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
) -> (Option<uuid::Uuid>, Option<uuid::Uuid>) {
    (
        since.map(since_floor),
        until.map(|until| since_floor(until.saturating_add(time::Duration::NANOSECOND))),
    )
}

/// The earliest a memory about a day of this window was stored: no Fact is
/// stored more than [`proxiima_core::OCCURRED_AT_FUTURE_BOUND`] before it
/// happened. An id tells the millisecond it was stored in, so this is the start
/// of one.
fn stored_since(since: Option<time::OffsetDateTime>) -> Option<time::OffsetDateTime> {
    since.map(|since| {
        let earliest = since.saturating_sub(proxiima_core::OCCURRED_AT_FUTURE_BOUND);
        earliest
            .replace_millisecond(earliest.millisecond())
            .unwrap_or(earliest)
    })
}

/// The window of a search as its candidate functions take it: when a row was
/// stored, and when it happened. A window on when it happened also says since
/// when its rows can have been stored.
#[derive(Clone, Copy)]
struct CandidateWindow {
    stored_since: Option<time::OffsetDateTime>,
    stored_until: Option<time::OffsetDateTime>,
    observed_since: Option<time::OffsetDateTime>,
    observed_until: Option<time::OffsetDateTime>,
}

impl CandidateWindow {
    fn of(req: &MemorySearchRequest) -> Self {
        match req.time_basis {
            SearchTimeBasis::Created => Self {
                stored_since: req.since,
                stored_until: req.until,
                observed_since: None,
                observed_until: None,
            },
            SearchTimeBasis::Observed => Self {
                stored_since: stored_since(req.since),
                stored_until: None,
                observed_since: req.since,
                observed_until: req.until,
            },
        }
    }
}

/// Whether `m` happened in the window of a query from `since` to `until`, two
/// parameters of which one may be null (`Proxiima.Search.windowHoldsTurn`).
pub(crate) fn observed_window_sql(since: &'static str, until: &'static str) -> SqlText {
    let mut sql = SqlText::new("((");
    sql.push(since)
        .push(" IS NULL OR ")
        .push(OBSERVED)
        .push(" >= ")
        .push(since)
        .push(
            ")
                    AND (",
        )
        .push(until)
        .push(" IS NULL OR ")
        .push(OBSERVED)
        .push(" <= ")
        .push(until)
        .push(")")
        .push_text(&dated_turns_sql())
        .push(")");
    sql
}

/// How one stream of a listing reads its rows' time.
#[derive(Clone, Copy)]
enum StreamClock {
    /// When `m` or a head `h` was stored: a range of its ids.
    Stored(&'static str),
    /// When the Fact `m` happened or was said.
    Occurred,
    /// Either, whichever `m` has.
    Observed,
}

impl StreamClock {
    fn sql(self) -> SqlText {
        let mut sql = SqlText::new("");
        match self {
            Self::Stored(alias) => sql
                .push("proxiima_core.memory_created_at(")
                .push(alias)
                .push(".t)"),
            Self::Occurred => sql.push("m.occurred_at"),
            Self::Observed => sql.push(OBSERVED),
        };
        sql
    }

    const fn alias(self) -> &'static str {
        match self {
            Self::Stored(alias) => alias,
            Self::Occurred | Self::Observed => "m",
        }
    }
}

/// What a listing narrows on beyond its owners (`$1`) and participating
/// schemas (`$2`, already narrowed by kind, `schema_id`, tags and
/// exclusions). Each narrowing is present only when the request asks for it,
/// so a generic plan still seeks the `(owner_id, t DESC)` index instead of
/// testing `$n IS NULL`; the SQL and the binds are rendered from this one
/// value, in the same order.
struct ListingNarrowing<'a> {
    /// The closed kind label, spliced as a literal so a per-kind partial
    /// index predicate can be proven.
    kind: Option<&'static str>,
    since: Option<time::OffsetDateTime>,
    until: Option<time::OffsetDateTime>,
    time_basis: SearchTimeBasis,
    /// How many of the participating schemas, which come first, are Facts'.
    fact_schemas: usize,
    before: Option<(time::OffsetDateTime, uuid::Uuid)>,
    tag_specs: Vec<TagSpec>,
    tags: &'a [String],
    tag_match: TagMatch,
    /// One conversation's turns, oldest first. Only on the observation clock.
    conversation: Option<&'a ConversationListing>,
}

impl ListingNarrowing<'_> {
    /// The listing statement: each readable owner's newest rows through its
    /// `(owner_id, t DESC)` index, and the Goal-visible stream, merged,
    /// past the newest `skip` and cut to `fetch_limit`. Each stream reads
    /// `skip + fetch_limit` rows, enough for any window of the merge, so the
    /// skipped rows are rows this statement lists.
    fn statement(&self, heads_only: bool, skip: u64, fetch_limit: u64) -> SqlText {
        if self.time_basis == SearchTimeBasis::Observed {
            return if self.conversation.is_some() {
                self.conversation_statement(heads_only, skip, fetch_limit)
            } else {
                self.observed_statement(heads_only, skip, fetch_limit)
            };
        }
        let stream_limit = skip.saturating_add(fetch_limit);
        // Heads come from `memory_head`, which carries no forgotten mark, so
        // the live check stays; every version comes from `live_memory` itself.
        let (source, alias, live_check, goal_source) = if heads_only {
            (
                "proxiima_core.memory_head",
                "h",
                " AND EXISTS (SELECT 1 FROM proxiima_core.live_memory live WHERE live.t = h.t)",
                "proxiima_core.goal_visible_memory_heads()",
            )
        } else {
            (
                "proxiima_core.live_memory",
                "m",
                "",
                "proxiima_core.goal_visible_memory_ids()",
            )
        };
        // Each owner's ordered stream is bounded before the merge, using its
        // (owner_id, t DESC) index; Goal publications form a separate stream.
        let mut sql = SqlText::new(
            "SELECT t, proxiima_core.memory_created_at(t) FROM ((SELECT page.t FROM proxiima_core.owners o CROSS JOIN LATERAL (SELECT ",
        );
        sql.push(alias)
            .push(".t FROM ")
            .push(source)
            .push(" ")
            .push(alias)
            .push(" WHERE ")
            .push(alias)
            .push(".owner_id = o.owner_id")
            .push_text(&self.predicates(StreamClock::Stored(alias)))
            .push(live_check)
            .push(" ORDER BY ")
            .push(alias)
            .push(".t DESC LIMIT ")
            .push_u64(stream_limit)
            .push(") page WHERE o.owner_id = ANY($1::uuid[])) UNION (SELECT m.t FROM ")
            .push(goal_source)
            .push(" v JOIN proxiima_core.live_memory m ON m.t = v.memory_t WHERE NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL AND v.owner_id = ANY($1::uuid[])")
            .push_text(&self.predicates(StreamClock::Stored("m")))
            .push(" ORDER BY m.t DESC LIMIT ")
            .push_u64(stream_limit)
            .push(")) candidates ORDER BY t DESC");
        if skip > 0 {
            sql.push(" OFFSET ").push_u64(skip);
        }
        sql.push(" LIMIT ").push_u64(fetch_limit);
        sql
    }

    /// One conversation's turns, oldest first
    /// (`Proxiima.Query.conversationPageKeys`). The index on the conversation
    /// drives the read, so it needs no stream per owner and schema.
    fn conversation_statement(&self, heads_only: bool, skip: u64, fetch_limit: u64) -> SqlText {
        let mut sql = SqlText::new(
            "SELECT m.t, m.occurred_at FROM proxiima_core.live_memory m
                WHERE m.occurred_at IS NOT NULL AND (m.owner_id = ANY($1::uuid[])
                OR m.t IN (",
        );
        sql.push(goal_visible_memories_sql(if heads_only {
            SupersessionStatus::HeadsOnly
        } else {
            SupersessionStatus::IncludeSuperseded
        }))
        .push("))")
        .push_text(&self.predicates(StreamClock::Occurred));
        if heads_only {
            sql.push(" AND (")
                .push_text(&is_series_head(Searched::Memories))
                .push(")");
        }
        sql.push(" ORDER BY m.occurred_at, m.t OFFSET ")
            .push_u64(skip)
            .push(" LIMIT ")
            .push_u64(fetch_limit);
        sql
    }

    /// The listing on the observation clock, newest first. `memory_head` lacks
    /// the occurrence, so each readable owner's newest memories of each
    /// participating schema come from `memory`: Facts through
    /// `memory_owner_schema_occurred_idx`, which orders them by it, and every
    /// other schema, whose memories have none, through
    /// `memory_owner_schema_t_idx`. The Goal-visible stream joins them as in
    /// [`Self::statement`]. A window seeks in the first index and never changes
    /// which version is the head.
    fn observed_statement(&self, heads_only: bool, skip: u64, fetch_limit: u64) -> SqlText {
        // The head is looked up per row the stream reads: the OFFSET keeps a
        // plan from hashing every head before the ordered stream starts. A
        // head only a Goal shows comes from the Goal-visible stream.
        let (head, goal_visible) = if heads_only {
            (
                " CROSS JOIN LATERAL (SELECT 1 FROM proxiima_core.memory_head h
                    WHERE h.owner_id = m.owner_id AND h.handle = m.handle AND h.t = m.t
                    OFFSET 0) head",
                SupersessionStatus::HeadsOnly,
            )
        } else {
            ("", SupersessionStatus::IncludeSuperseded)
        };
        let stream_limit = skip.saturating_add(fetch_limit);
        let mut sql = SqlText::new("SELECT t, at FROM (");
        // A stored time is read off `t`, so `t` alone orders by it.
        for (clock, has_occurrence, order, places) in [
            (
                StreamClock::Occurred,
                "m.occurred_at IS NOT NULL",
                "m.occurred_at DESC, m.t DESC",
                " <= ",
            ),
            (
                StreamClock::Stored("m"),
                "m.occurred_at IS NULL",
                "m.t DESC",
                " > ",
            ),
        ] {
            sql.push("(SELECT page.t, page.at FROM proxiima_core.owners o CROSS JOIN unnest($2::text[]) WITH ORDINALITY s(schema_id, place) CROSS JOIN LATERAL (SELECT m.t, ")
                .push_text(&clock.sql())
                .push(" AS at FROM proxiima_core.live_memory m")
                .push(head)
                .push(" WHERE m.owner_id = o.owner_id AND m.schema_id = s.schema_id AND ")
                .push(has_occurrence)
                .push_text(&self.predicates(clock))
                .push(" ORDER BY ")
                .push(order)
                .push(" LIMIT ")
                .push_u64(stream_limit)
                .push(") page WHERE o.owner_id = ANY($1::uuid[]) AND s.place")
                .push(places)
                .push_u64(self.fact_schemas as u64)
                .push(") UNION ");
        }
        sql.push("(SELECT m.t, ")
            .push(OBSERVED)
            .push(" AS at FROM (")
            .push(goal_visible_memories_sql(goal_visible))
            .push(") v JOIN proxiima_core.live_memory m ON m.t = v.memory_t WHERE true")
            .push_text(&self.predicates(StreamClock::Observed))
            .push(" ORDER BY at DESC, m.t DESC LIMIT ")
            .push_u64(stream_limit)
            .push(")) candidates ORDER BY at DESC, t DESC OFFSET ")
            .push_u64(skip)
            .push(" LIMIT ")
            .push_u64(fetch_limit);
        sql
    }

    /// The ids a [`StreamClock::Stored`] stream of the observation clock reads:
    /// those of the window, and none newer than the resume point.
    fn stored_ids(&self) -> (Option<uuid::Uuid>, Option<uuid::Uuid>) {
        let resume = self
            .before
            .map(|(at, _)| at)
            .filter(|_| self.time_basis == SearchTimeBasis::Observed);
        let end = self.until.into_iter().chain(resume).min();
        stored_window(self.since, end)
    }

    /// The values of [`Self::predicates`]'s placeholders after `$2`, in the
    /// order it renders them.
    fn bind<'q>(&'q self, mut query: ListingQuery<'q>) -> ListingQuery<'q> {
        let (first, end) = self.stored_ids();
        for id in first.into_iter().chain(end) {
            query = query.bind(id);
        }
        if self.time_basis == SearchTimeBasis::Observed {
            for at in self.since.into_iter().chain(self.until) {
                query = query.bind(at);
            }
        }
        if let Some((at, before)) = self.before {
            if self.time_basis == SearchTimeBasis::Observed {
                query = query.bind(at);
            }
            query = query.bind(before);
        }
        if !self.tag_specs.is_empty() {
            for spec in &self.tag_specs {
                query = query.bind(&spec.schema_id);
            }
            query = query.bind(self.tags);
        }
        if let Some(conversation) = self.conversation {
            query = query.bind(&conversation.conversation_id);
            if let ConversationFrom::At(position) | ConversationFrom::After(position) =
                conversation.from
            {
                query = query
                    .bind(position.occurred_at)
                    .bind(position.memory_id.into_inner());
            }
        }
        query
    }

    /// What a stream that reads its rows' time by `clock` narrows by.
    fn predicates(&self, clock: StreamClock) -> SqlText {
        let alias = clock.alias();
        let mut sql = SqlText::new(" AND ");
        sql.push(alias).push(".schema_id = ANY($2::text[])");
        if let Some(kind) = self.kind {
            sql.push(" AND ")
                .push(alias)
                .push(".kind = '")
                .push(kind)
                .push("'::proxiima_core.memory_kind");
        }
        let mut next: u64 = 3;
        let (first, end) = self.stored_ids();
        for (bound, op) in [(first, ".t >= $"), (end, ".t < $")] {
            if bound.is_some() {
                if matches!(clock, StreamClock::Stored(_)) {
                    sql.push(" AND ").push(alias).push(op).push_u64(next);
                }
                next += 1;
            }
        }
        if self.time_basis == SearchTimeBasis::Observed {
            for (bound, op) in [(self.since, " >= $"), (self.until, " <= $")] {
                if bound.is_some() {
                    if !matches!(clock, StreamClock::Stored(_)) {
                        sql.push(" AND ")
                            .push_text(&clock.sql())
                            .push(op)
                            .push_u64(next);
                    }
                    next += 1;
                }
            }
        }
        if self.before.is_some() {
            match self.time_basis {
                SearchTimeBasis::Created => {
                    sql.push(" AND ").push(alias).push(".t < $").push_u64(next)
                }
                SearchTimeBasis::Observed => {
                    sql.push(" AND (")
                        .push_text(&clock.sql())
                        .push(", m.t) < ($")
                        .push_u64(next);
                    next += 1;
                    sql.push(", $").push_u64(next).push(")")
                }
            };
            next += 1;
        }
        if !self.tag_specs.is_empty() {
            sql.push_text(&tag_predicate(
                alias,
                &self.tag_specs,
                usize::try_from(next).unwrap_or(usize::MAX),
                next + self.tag_specs.len() as u64,
                self.tag_match,
            ));
            next += self.tag_specs.len() as u64 + 1;
        }
        if let Some(conversation) = self.conversation {
            // The hash index on the conversation ID drives the read, whatever
            // the ID's length.
            sql.push(" AND ")
                .push(alias)
                .push(".t IN (SELECT u.t FROM proxiima_core.utterance_v1 u WHERE u.conversation_id = $")
                .push_u64(next)
                .push(")");
            let from = match conversation.from {
                ConversationFrom::Beginning => None,
                ConversationFrom::At(_) => Some(">="),
                ConversationFrom::After(_) => Some(">"),
            };
            if let Some(op) = from {
                sql.push(" AND (m.occurred_at, m.t) ")
                    .push(op)
                    .push(" ($")
                    .push_u64(next + 1)
                    .push(", $")
                    .push_u64(next + 2)
                    .push(")");
            }
        }
        sql
    }
}

fn search_owner_ids(req: &MemorySearchRequest) -> Vec<uuid::Uuid> {
    req.read_owners
        .iter()
        .copied()
        .map(OwnerId::into_inner)
        .collect()
}

/// Hybrid selects its fixed candidates before seeking in the fused results.
fn recency_seek(req: &MemorySearchRequest) -> Option<(time::OffsetDateTime, uuid::Uuid)> {
    match req.after {
        Some(SearchCursor::Recency {
            recency_at,
            memory_id,
            ..
        }) if !uses_hybrid_fusion(req) => Some((recency_at, memory_id.into_inner())),
        _ => None,
    }
}

/// What a listing's first statement found: the page's rows, and where the next
/// page resumes when it listed more. Admission is a later statement, so a row
/// forgotten in between leaves the page short, or empty, and never ends the
/// listing.
struct Listed {
    hits: BTreeMap<uuid::Uuid, Hit>,
    resume: Option<(time::OffsetDateTime, MemoryId)>,
}

async fn listing_on_connection(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    spiices: &[SpiiceScan<'_>],
    limit: u32,
) -> Result<MemorySearchPage, StorageError> {
    let listed = list_on_connection(connection, req, spiices, limit).await?;
    admit_listed_on_connection(connection, req, listed, limit).await
}

async fn admit_listed_on_connection(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    listed: Listed,
    limit: u32,
) -> Result<MemorySearchPage, StorageError> {
    let admitted = admit_hits_on_connection(connection, req, &listed.hits).await?;
    let mut page = page_hits(req, limit, admitted, CandidateBound::Complete, None);
    page.has_more = listed.resume.is_some();
    page.recency_resume_before = listed.resume;
    Ok(page)
}

async fn list_on_connection(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    spiices: &[SpiiceScan<'_>],
    limit: u32,
) -> Result<Listed, StorageError> {
    let owner_ids = search_owner_ids(req);
    let mut participating: Vec<_> = spiices.iter().flat_map(|spiice| &spiice.schemas).collect();
    participating.sort_by_key(|projection| projection.kind != PayloadKind::Fact);
    let fact_schemas =
        participating.partition_point(|projection| projection.kind == PayloadKind::Fact);
    let schema_ids: Vec<_> = participating
        .iter()
        .map(|projection| projection.schema_id.as_str())
        .collect();
    if schema_ids.is_empty() {
        return Ok(Listed {
            hits: BTreeMap::new(),
            resume: None,
        });
    }
    let mut tag_specs = Vec::new();
    if !req.tags.is_empty() {
        for projection in &participating {
            if let Some(tag_column) = projection.tag_column.as_deref() {
                tag_specs.push(TagSpec {
                    schema_id: projection.schema_id.as_str().to_owned(),
                    table: PgIdent::table(&projection.sidecar_table)?,
                    key_column: PgIdent::column(&projection.sidecar_key_column)?,
                    tag_column: PgIdent::column(tag_column)?,
                });
            }
        }
    }
    let narrowing = ListingNarrowing {
        kind: kind_literal(req.kind),
        since: req.since,
        until: req.until,
        time_basis: req.time_basis,
        fact_schemas,
        before: recency_seek(req),
        tag_specs,
        tags: &req.tags,
        tag_match: req.tag_match,
        conversation: req.conversation.as_ref(),
    };
    let sql = narrowing.statement(
        matches!(req.supersession, SupersessionStatus::HeadsOnly),
        u64::from(req.skip),
        u64::from(limit) + 1,
    );
    let query = sqlx::query_as::<_, (uuid::Uuid, time::OffsetDateTime)>(sql)
        .bind(&owner_ids)
        .bind(&schema_ids);
    let mut rows = narrowing
        .bind(query)
        .fetch_all(&mut *connection)
        .await
        .map_err(map_err)?;
    // The row past the page says only that there is more.
    let page_len = usize::try_from(limit).unwrap_or(usize::MAX);
    let more = rows.len() > page_len;
    rows.truncate(page_len);
    let resume = rows
        .last()
        .filter(|_| more)
        .map(|&(t, at)| (at, MemoryId::new(t)));
    let hits = rows
        .into_iter()
        .map(|(t, _)| {
            (
                t,
                Hit {
                    t,
                    lexical_score: None,
                    similarity_score: None,
                },
            )
        })
        .collect();
    Ok(Listed { hits, resume })
}

fn payload_kind_matches(requested: Option<EntityKind>, kind: PayloadKind) -> bool {
    matches!(
        (requested, kind),
        (
            None,
            PayloadKind::Fact | PayloadKind::Abstraction | PayloadKind::Perspective
        ) | (Some(EntityKind::Fact), PayloadKind::Fact)
            | (Some(EntityKind::Abstraction), PayloadKind::Abstraction)
            | (Some(EntityKind::Perspective), PayloadKind::Perspective)
            | (Some(EntityKind::Goal), PayloadKind::Goal)
    )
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

struct HitBatch {
    rows: Vec<Hit>,
    bound: CandidateBound,
    recency_resume_before: Option<(time::OffsetDateTime, MemoryId)>,
}

impl HitBatch {
    fn empty() -> Self {
        Self {
            rows: Vec::new(),
            bound: CandidateBound::Complete,
            recency_resume_before: None,
        }
    }

    fn extend(&mut self, other: Self) {
        self.bound = self.bound.combine(other.bound);
        self.recency_resume_before =
            newest_recency_boundary(self.recency_resume_before, other.recency_resume_before);
        self.rows.extend(other.rows);
    }
}

struct SearchHits {
    rows: BTreeMap<uuid::Uuid, Hit>,
    bound: CandidateBound,
    recency_resume_before: Option<(time::OffsetDateTime, MemoryId)>,
}

/// The semantic leg's hits, and the admission rows of these and of the lexical
/// hits given to it: all from the one statement of its last round.
struct SemanticHits {
    batch: HitBatch,
    admitted: Vec<AdmitRow>,
    /// [`MemorySearchPage::purge_epochs`] of the vector read.
    purge_epochs: Vec<(OwnerId, u64)>,
}

impl SemanticHits {
    fn empty() -> Self {
        Self {
            batch: HitBatch::empty(),
            admitted: Vec::new(),
            purge_epochs: Vec::new(),
        }
    }
}

fn merge_hits(into: &mut SearchHits, batch: HitBatch) {
    into.bound = into.bound.combine(batch.bound);
    into.recency_resume_before =
        newest_recency_boundary(into.recency_resume_before, batch.recency_resume_before);
    for hit in batch.rows {
        into.rows
            .entry(hit.t)
            .and_modify(|existing| {
                existing.lexical_score = maximum_present(existing.lexical_score, hit.lexical_score);
                existing.similarity_score =
                    maximum_present(existing.similarity_score, hit.similarity_score);
            })
            .or_insert(hit);
    }
}

fn maximum_present(left: Option<f32>, right: Option<f32>) -> Option<f32> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (left, right) => left.or(right),
    }
}

// Exact lexical statements have no hidden chunk cap: underfill exhausts
// their predicate. This is measured before any later local admission.
fn statement_bound(fetched: usize, budget: u32) -> CandidateBound {
    if fetched >= usize::try_from(budget).unwrap_or(usize::MAX) {
        CandidateBound::Bounded
    } else {
        CandidateBound::Complete
    }
}

/// One job per participating SPIICE, not one per schema.
///
/// A spiice's ranked arm is one call against its own shard, plus at
/// most one substring statement over the schemas that arm returned nothing
/// for. A request that reaches a second spiice runs the same
/// again against that spiice's shard.
async fn scan_spiices_on_connection(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    spiices: &[SpiiceScan<'_>],
    limit: u32,
    rescue: bool,
) -> Result<HitBatch, StorageError> {
    let mut hits = HitBatch::empty();
    for spiice in spiices {
        hits.extend(scan_one_spiice_on_connection(connection, req, spiice, limit, rescue).await?);
    }
    Ok(hits)
}

async fn scan_one_spiice_on_connection(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    spiice: &SpiiceScan<'_>,
    limit: u32,
    rescue: bool,
) -> Result<HitBatch, StorageError> {
    let query_text = req.query.as_deref().ok_or_else(|| {
        StorageError::ConstraintViolation("lexical search requires a query".into())
    })?;
    if req.time_basis == SearchTimeBasis::Observed && candidate_order(req) == SearchOrder::Recency {
        return observed::scan(connection, req, spiice, query_text, limit, rescue).await;
    }
    let window = CandidateWindow::of(req);
    let budget = candidate_overfetch(req, limit, spiice.head().overfetch_k);
    let owner_ids = search_owner_ids(req);
    let schema_ids = spiice.schema_ids();
    let recency_t = recency_seek(req).map(|(_, id)| id);
    let overfetch = i64::from(budget);
    let tags = (!req.tags.is_empty()).then_some(req.tags.as_slice());
    let (rows, known_present, presence_incomplete, mut bound, recency_resume_before) =
        scan_ranked_candidates_on_connection(
            connection,
            spiice,
            req,
            limit,
            budget,
            tags,
            recency_t,
            &owner_ids,
            &schema_ids,
            rescue,
        )
        .await?;
    let mut hits: Vec<Hit> = rows
        .iter()
        .map(|row| Hit::lexical(row.t, row.lexical_score))
        .collect();
    let fallback_groups = substring_fallback_groups(
        connection,
        req,
        tags,
        recency_t,
        rescue,
        &owner_ids,
        spiice,
        &rows,
        known_present,
        presence_incomplete,
    )
    .await?;
    if !fallback_groups.is_empty() {
        let sql = crate::search_candidates::call_sql(&spiice.head().projection_table, true)?;
        for (missing_ids, group_owners) in fallback_groups {
            let rows: Vec<SubstringRow> = sqlx::query_as(sql.clone())
                .bind(like_pattern(query_text))
                .bind(overfetch)
                .bind(tags)
                .bind(window.stored_since)
                .bind(window.stored_until)
                .bind(recency_t)
                .bind(&group_owners)
                .bind(&missing_ids)
                .bind(rescue)
                .bind(matches!(candidate_order(req), SearchOrder::Recency))
                .bind(matches!(req.supersession, SupersessionStatus::HeadsOnly))
                .bind(kind_literal(req.kind))
                .bind(matches!(req.tag_match, TagMatch::All))
                .bind(window.observed_since)
                .bind(window.observed_until)
                .fetch_all(&mut *connection)
                .await
                .map_err(map_err)?;
            bound = bound.combine(statement_bound(rows.len(), budget));
            hits.extend(
                rows.into_iter()
                    .map(|row| Hit::lexical(row.t, row.lexical_score)),
            );
        }
    }
    if uses_hybrid_fusion(req) {
        // Ranked and optional substring statements share the spiice's cap.
        hits.sort_by(|a, b| {
            b.lexical_score
                .unwrap_or_default()
                .total_cmp(&a.lexical_score.unwrap_or_default())
                .then_with(|| b.t.cmp(&a.t))
        });
        bound = bound.combine(statement_bound(hits.len(), budget));
        hits.truncate(usize::try_from(budget).unwrap_or(usize::MAX));
    }
    Ok(HitBatch {
        rows: hits,
        bound,
        recency_resume_before,
    })
}

/// The exact `f32` value SQL emits for a band score rendered to
/// `Proxiima.Search.bandDecimalPlaces` decimal places (matching
/// [`SqlText::push_f32_fixed`], e.g. `0.256` -> `0.26`).
pub(super) fn rendered_band_score(score: f32) -> f32 {
    let places: usize = proxiima_core::ledger!(Proxiima.Search.bandDecimalPlaces);
    format!("{score:.places$}").parse::<f32>().unwrap_or(score)
}

/// The exact maximum `f32` score SQL can emit for `band`, computed from the
/// same separately rounded floor (`push_band_floor`) and width
/// (`push_band_width`) that SQL adds and casts to `::real`.
pub(super) fn rendered_band_max(band: Band) -> f32 {
    let places: usize = proxiima_core::ledger!(Proxiima.Search.bandDecimalPlaces);
    let floor = format!("{:.places$}", band.floor)
        .parse::<f64>()
        .unwrap_or(f64::from(band.floor));
    let width = format!("{:.places$}", band.ceiling - band.floor)
        .parse::<f64>()
        .unwrap_or(f64::from(band.ceiling - band.floor));
    #[allow(clippy::cast_possible_truncation)]
    let max = (floor + width) as f32;
    max
}

/// Next batch size for a bounded recency `min_score` scan: starts at the
/// request's initial `budget`, doubles each round up to `max_scan_cap` so the
/// full shard-level `overfetch_k` cap is traversed in O(log cap) statements,
/// and never exceeds `remaining = max_scan_cap - scanned`.
pub(super) fn next_recency_scan_batch(
    batch_budget: u32,
    scanned: usize,
    max_scan_cap: u32,
) -> Option<u32> {
    let max_scan = usize::try_from(max_scan_cap).unwrap_or(usize::MAX);
    let remaining = max_scan.saturating_sub(scanned);
    if remaining == 0 {
        return None;
    }
    let remaining_u32 = u32::try_from(remaining).unwrap_or(u32::MAX);
    Some(batch_budget.min(remaining_u32).min(max_scan_cap).max(1))
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct PerOwnerRankedRow {
    owner_id: uuid::Uuid,
    t: uuid::Uuid,
    created_at: time::OffsetDateTime,
    schema_id: String,
    lexical_score: f32,
}

struct OwnerRecencyScan {
    owner_id: uuid::Uuid,
    before_id: Option<uuid::Uuid>,
    last_seen: Option<(time::OffsetDateTime, uuid::Uuid)>,
    scanned: usize,
    batch_budget: u32,
}

/// Scan ranked lexical candidates for one spiice.
///
/// When recency order enforces `min_score`:
/// - Prunes rescue-only matches in SQL whenever `min_score` exceeds the
///   spiice's rendered rescue band ceiling.
/// - Scans active owners via one set-based `LATERAL` query per round with each
///   owner capped independently at `spiice.overfetch_k` (so one owner's
///   below-floor rows can never starve another grouped owner), stopping each
///   owner as soon as its cursor passes the `limit + 1`-th newest qualifying
///   hit, its corpus exhausts, or its per-owner `overfetch_k` cap is reached.
/// - When any owner hits its per-owner scan cap, returns the newest
///   `(created_at, memory_id)` frontier across bounded owners so pagination
///   emits `has_more = true` and a recency cursor resuming strictly before
///   that frontier without silently terminating before older qualifying hits.
/// - Retains at most `limit + 1` qualifying rows in memory.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn scan_ranked_candidates_on_connection(
    connection: &mut PgConnection,
    spiice: &SpiiceScan<'_>,
    req: &MemorySearchRequest,
    limit: u32,
    budget: u32,
    tags: Option<&[String]>,
    recency_t: Option<uuid::Uuid>,
    owner_ids: &[uuid::Uuid],
    schema_ids: &[&str],
    rescue: bool,
) -> Result<
    (
        Vec<RankedRow>,
        BTreeSet<(uuid::Uuid, String)>,
        bool,
        CandidateBound,
        Option<(time::OffsetDateTime, MemoryId)>,
    ),
    StorageError,
> {
    let window = CandidateWindow::of(req);
    let is_recency_floored = matches!(candidate_order(req), SearchOrder::Recency)
        && !uses_hybrid_fusion(req)
        && req.min_score.is_some();
    if !is_recency_floored {
        let ranked_sql =
            crate::search_candidates::call_sql(&spiice.head().projection_table, false)?;
        let batch = run_ranked_candidates(
            connection,
            &ranked_sql,
            req,
            i64::from(budget),
            tags,
            recency_t,
            owner_ids,
            schema_ids,
            rescue,
        )
        .await?;
        let bound = statement_bound(batch.len(), budget);
        let presence_incomplete = bound == CandidateBound::Bounded;
        return Ok((batch, BTreeSet::new(), presence_incomplete, bound, None));
    }

    let score_floor = req.min_score.unwrap_or(0.0);
    // Rescue rows can never exceed the separately rendered floor + width SQL
    // computes; skip them in SQL before LIMIT when `min_score` sits above it.
    let effective_rescue = rescue && score_floor <= rendered_band_max(spiice.bands.rescue);
    let target_hits = usize::try_from(limit)
        .unwrap_or(usize::MAX)
        .saturating_add(1);
    let max_scan_cap = spiice.head().overfetch_k.max(budget);
    let max_scan_usize = usize::try_from(max_scan_cap).unwrap_or(usize::MAX);
    let per_owner_sql =
        crate::search_candidates::per_owner_call_sql(&spiice.head().projection_table)?;

    let mut active: Vec<OwnerRecencyScan> = owner_ids
        .iter()
        .copied()
        .map(|owner_id| OwnerRecencyScan {
            owner_id,
            before_id: recency_t,
            last_seen: None,
            scanned: 0,
            batch_budget: budget,
        })
        .collect();
    let mut rows: Vec<RankedRow> = Vec::new();
    let mut present: BTreeSet<(uuid::Uuid, String)> = BTreeSet::new();
    // Track whether any `(owner, schema)` could still have an unseen ranked hit
    // independently of page completeness (`any_bounded`): an early recency
    // cutoff proves no unseen row can enter the page, NOT that other schemas
    // lack older ranked hits that suppress substring fallback.
    let mut presence_incomplete = !effective_rescue && rescue;
    let mut any_bounded = false;
    let mut bounded_resume: Option<(time::OffsetDateTime, MemoryId)> = None;

    while !active.is_empty() {
        let mut round_limit = u32::MAX;
        let mut next_owners = Vec::with_capacity(active.len());
        let mut next_cursors = Vec::with_capacity(active.len());
        for scan in &active {
            if let Some(b) = next_recency_scan_batch(scan.batch_budget, scan.scanned, max_scan_cap)
            {
                round_limit = round_limit.min(b);
                next_owners.push(scan.owner_id);
                next_cursors.push(scan.before_id);
            }
        }
        if next_owners.is_empty() {
            any_bounded = true;
            presence_incomplete = true;
            for scan in &active {
                if let Some((created_at, id)) = scan.last_seen {
                    bounded_resume = newest_recency_boundary(
                        bounded_resume,
                        Some((created_at, MemoryId::new(id))),
                    );
                }
            }
            break;
        }
        let batch: Vec<PerOwnerRankedRow> = sqlx::query_as(per_owner_sql.clone())
            .bind(&req.query)
            .bind(i64::from(round_limit))
            .bind(tags)
            .bind(window.stored_since)
            .bind(window.stored_until)
            .bind(&next_cursors)
            .bind(&next_owners)
            .bind(schema_ids)
            .bind(effective_rescue)
            .bind(true)
            .bind(matches!(req.supersession, SupersessionStatus::HeadsOnly))
            .bind(kind_literal(req.kind))
            .bind(matches!(req.tag_match, TagMatch::All))
            .bind(window.observed_since)
            .bind(window.observed_until)
            .fetch_all(&mut *connection)
            .await
            .map_err(map_err)?;

        let mut per_owner_count: HashMap<uuid::Uuid, usize> =
            HashMap::with_capacity(next_owners.len());
        let mut per_owner_min: HashMap<uuid::Uuid, (time::OffsetDateTime, uuid::Uuid)> =
            HashMap::with_capacity(next_owners.len());
        for row in batch {
            *per_owner_count.entry(row.owner_id).or_insert(0) += 1;
            per_owner_min
                .entry(row.owner_id)
                .and_modify(|min_row| {
                    if row.t < min_row.1 {
                        *min_row = (row.created_at, row.t);
                    }
                })
                .or_insert((row.created_at, row.t));
            present.insert((row.owner_id, row.schema_id.clone()));
            if row.lexical_score >= score_floor {
                rows.push(RankedRow {
                    t: row.t,
                    schema_id: row.schema_id,
                    lexical_score: row.lexical_score,
                });
            }
        }

        // Keep only the newest `target_hits` qualifying rows (recency order =
        // `t DESC`, matching `ORDER BY p.memory_id DESC`) so memory is O(limit).
        rows.sort_by_key(|row| std::cmp::Reverse(row.t));
        rows.truncate(target_hits);
        let cutoff_t = (rows.len() >= target_hits).then(|| rows[target_hits - 1].t);

        let mut still_active = Vec::new();
        for mut scan in active {
            let fetched = per_owner_count.get(&scan.owner_id).copied().unwrap_or(0);
            scan.scanned = scan.scanned.saturating_add(fetched);
            let owner_saturated = statement_bound(fetched, round_limit) == CandidateBound::Bounded;
            if !owner_saturated {
                continue;
            }
            let Some((min_created_at, min_t)) = per_owner_min.get(&scan.owner_id).copied() else {
                presence_incomplete = true;
                continue;
            };
            scan.last_seen = Some((min_created_at, min_t));
            // Once an owner's scan cursor is at or older than the `limit + 1`-th
            // newest qualifying hit, no unseen row of this owner can enter the page,
            // though older unseen rows in other schemas may still establish ranked
            // presence and suppress substring fallback.
            if cutoff_t.is_some_and(|cut| min_t <= cut) {
                presence_incomplete = true;
                continue;
            }
            if scan.scanned >= max_scan_usize {
                any_bounded = true;
                presence_incomplete = true;
                bounded_resume = newest_recency_boundary(
                    bounded_resume,
                    Some((min_created_at, MemoryId::new(min_t))),
                );
                continue;
            }
            if scan.before_id.is_some_and(|prev| min_t >= prev) {
                any_bounded = true;
                presence_incomplete = true;
                bounded_resume = newest_recency_boundary(
                    bounded_resume,
                    Some((min_created_at, MemoryId::new(min_t))),
                );
                continue;
            }
            scan.before_id = Some(min_t);
            scan.batch_budget = scan.batch_budget.saturating_mul(2).min(max_scan_cap);
            still_active.push(scan);
        }
        active = still_active;
    }

    let bound = if any_bounded {
        CandidateBound::Bounded
    } else {
        CandidateBound::Complete
    };
    Ok((rows, present, presence_incomplete, bound, bounded_resume))
}

#[allow(clippy::too_many_arguments)]
async fn run_ranked_candidates(
    connection: &mut PgConnection,
    sql: &SqlText,
    req: &MemorySearchRequest,
    limit: i64,
    tags: Option<&[String]>,
    recency_t: Option<uuid::Uuid>,
    owner_ids: &[uuid::Uuid],
    schema_ids: &[&str],
    rescue: bool,
) -> Result<Vec<RankedRow>, StorageError> {
    let window = CandidateWindow::of(req);
    sqlx::query_as(sql.clone())
        .bind(&req.query)
        .bind(limit)
        .bind(tags)
        .bind(window.stored_since)
        .bind(window.stored_until)
        .bind(recency_t)
        .bind(owner_ids)
        .bind(schema_ids)
        .bind(rescue)
        .bind(matches!(candidate_order(req), SearchOrder::Recency))
        .bind(matches!(req.supersession, SupersessionStatus::HeadsOnly))
        .bind(kind_literal(req.kind))
        .bind(matches!(req.tag_match, TagMatch::All))
        .bind(window.observed_since)
        .bind(window.observed_until)
        .fetch_all(&mut *connection)
        .await
        .map_err(map_err)
}

#[allow(clippy::too_many_arguments)]
async fn substring_fallback_groups<'a>(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    tags: Option<&[String]>,
    recency_t: Option<uuid::Uuid>,
    rescue: bool,
    owner_ids: &[uuid::Uuid],
    spiice: &SpiiceScan<'a>,
    ranked_rows: &[RankedRow],
    mut present: BTreeSet<(uuid::Uuid, String)>,
    ranked_saturated: bool,
) -> Result<BTreeMap<Vec<&'a str>, Vec<uuid::Uuid>>, StorageError> {
    // `Proxiima.Search.usesSubstring`: fallback eligibility is per `(owner, schema)`
    // before the shared candidate limit. Every substring hit in this spiice
    // renders `spiice.bands.substring.floor` at `bandDecimalPlaces`, so a
    // higher `min_score` discards all of them without needing a substring scan.
    if !uses_hybrid_fusion(req)
        && req
            .min_score
            .is_some_and(|floor| floor > rendered_band_score(spiice.bands.substring.floor))
    {
        return Ok(BTreeMap::new());
    }
    let substring_schemas: Vec<&'a str> = spiice
        .schemas
        .iter()
        .filter(|projection| projection.substring != SubstringArm::Off)
        .map(|projection| projection.schema_id.as_str())
        .collect();
    if substring_schemas.is_empty() {
        return Ok(BTreeMap::new());
    }
    if present.is_empty() && !ranked_rows.is_empty() {
        if let [only_owner] = owner_ids {
            for row in ranked_rows {
                present.insert((*only_owner, row.schema_id.clone()));
            }
        } else {
            let hit_ids: Vec<uuid::Uuid> = ranked_rows.iter().map(|row| row.t).collect();
            let owners_by_id: BTreeMap<uuid::Uuid, uuid::Uuid> = sqlx::query_as(
                "SELECT t, owner_id FROM proxiima_core.live_memory WHERE t = ANY($1::uuid[])",
            )
            .bind(&hit_ids)
            .fetch_all(&mut *connection)
            .await
            .map_err(map_err)?
            .into_iter()
            .collect();
            for row in ranked_rows {
                if let Some(&owner_id) = owners_by_id.get(&row.t) {
                    present.insert((owner_id, row.schema_id.clone()));
                }
            }
        }
    }
    let mut missing_owners = Vec::new();
    let mut missing_schemas = Vec::new();
    for &owner_id in owner_ids {
        for &schema_id in &substring_schemas {
            if !present.contains(&(owner_id, schema_id.to_owned())) {
                missing_owners.push(owner_id);
                missing_schemas.push(schema_id);
            }
        }
    }
    if missing_owners.is_empty() {
        return Ok(BTreeMap::new());
    }
    // When a ranked query saturated its shared LIMIT or ran past a recency
    // cursor, a missing pair may still have ranked candidates.
    let owed_sql = crate::search_candidates::substring_owed_sql(
        &spiice.head().projection_table,
        recency_t.is_some() || ranked_saturated,
    )?;
    let window = CandidateWindow::of(req);
    let owed: BTreeSet<(uuid::Uuid, String)> = sqlx::query_as(owed_sql)
        .bind(&req.query)
        .bind(tags)
        .bind(window.stored_since)
        .bind(window.stored_until)
        .bind(&missing_owners)
        .bind(&missing_schemas)
        .bind(rescue)
        .bind(matches!(req.supersession, SupersessionStatus::HeadsOnly))
        .bind(kind_literal(req.kind))
        .bind(matches!(req.tag_match, TagMatch::All))
        .bind(window.observed_since)
        .bind(window.observed_until)
        .fetch_all(&mut *connection)
        .await
        .map_err(map_err)?
        .into_iter()
        .collect();
    let mut fallback_groups: BTreeMap<Vec<&'a str>, Vec<uuid::Uuid>> = BTreeMap::new();
    for &owner_id in owner_ids {
        let owed_ids: Vec<&'a str> = substring_schemas
            .iter()
            .copied()
            .filter(|schema_id| owed.contains(&(owner_id, (*schema_id).to_owned())))
            .collect();
        if !owed_ids.is_empty() {
            fallback_groups.entry(owed_ids).or_default().push(owner_id);
        }
    }
    Ok(fallback_groups)
}

/// One leg of the substring arm: a sidecar table and every schema stored in
/// it. Two schemas sharing a sidecar (core's agent-derivation registers as
/// Abstraction and Perspective) are one leg, so the sidecar is scanned once
/// for one answer.
struct SidecarLeg<'a> {
    /// The first projection declared over the sidecar; the leg reads the
    /// sidecar's text and key columns through it.
    projection: &'a MemorySearchProjection,
    /// The schemas stored in the sidecar, each once.
    schema_ids: BTreeSet<&'a str>,
}

impl SidecarLeg<'_> {
    /// The leg's own schema ids as SQL text literals. The leg joins
    /// `memory`, and only a memory of one of these schemas can have a row in
    /// its sidecar, so naming them lets the planner reach the owner's
    /// memories of just those schemas by index instead of reading every
    /// memory the request's `$8` names (#490).
    fn schema_literals(&self) -> Result<SqlText, StorageError> {
        let mut sql = SqlText::new("");
        for (index, schema) in self.schema_ids.iter().enumerate() {
            if index > 0 {
                sql.push(", ");
            }
            sql.push_literal(schema)?;
        }
        Ok(sql)
    }
}

fn sidecar_legs<'a>(
    schemas: impl IntoIterator<Item = &'a MemorySearchProjection>,
) -> Vec<SidecarLeg<'a>> {
    let mut by_table = BTreeMap::<&str, SidecarLeg<'a>>::new();
    for projection in schemas {
        by_table
            .entry(projection.sidecar_table.as_str())
            .or_insert_with(|| SidecarLeg {
                projection,
                schema_ids: BTreeSet::new(),
            })
            .schema_ids
            .insert(projection.schema_id.as_str());
    }
    by_table.into_values().collect()
}

/// The substring arm: at most ONE statement, over exactly the schemas the
/// ranked arm returned nothing for.
///
/// The shape is `MemoryFirstNestedLoop`, unchanged and deliberately NOT
/// routed at the composite index (probe-measured regression, recorded on
/// the declaration): drive `proxiima_core.memory` on the owner index, probe
/// the sidecar by `t`, filter `LIKE` on an already-fetched row.
///
/// One leg per distinct sidecar, `UNION ALL`ed under one `ORDER BY` and one
/// `LIMIT`, because `lower(<search text>)` is a per-schema expression and
/// no single table alias can stand for four sidecar tables. The legs share the
/// bound schema-id array, which narrows rather than selects: a leg also names
/// the schemas stored in its own sidecar ([`SidecarLeg`]), so after a query
/// that matches nothing, when the array holds every schema, a leg still reads
/// only the memories its sidecar can have a row for.
///
/// The text expression is the DECLARED search fields
/// (`sidecar_text_sql`) — the same expression the stored vector and the
/// snippet are built from, so the three cannot disagree about what a row's
/// searchable text is.
#[cfg(any(test, feature = "testkit"))]
fn substring_sql(
    schemas: &[&MemorySearchProjection],
    bands: RenderBands,
    req: &MemorySearchRequest,
) -> Result<SqlText, StorageError> {
    let scanned = sidecar_legs(schemas.iter().copied());
    let legs = scanned
        .iter()
        .map(|leg| substring_leg_sql(leg, bands, req))
        .collect::<Result<Vec<_>, StorageError>>()?;
    // Every leg projects its memory id as `t` whatever its sidecar calls
    // the column, so the union's own ordering stays one spelling.
    if let ([only], [_leg]) = (legs.as_slice(), scanned.as_slice()) {
        let order_by = match candidate_order(req) {
            SearchOrder::Relevance => "lexical_score DESC, t DESC",
            SearchOrder::Recency => "t DESC",
        };
        let mut sql = only.clone();
        sql.push("\n          ORDER BY ")
            .push(order_by)
            .push("\n          LIMIT $2");
        return Ok(sql);
    }
    let order_by = match candidate_order(req) {
        SearchOrder::Relevance => "s.lexical_score DESC, s.t DESC",
        SearchOrder::Recency => "s.t DESC",
    };
    let mut sql = SqlText::new("SELECT s.t, s.lexical_score\n               FROM (\n          ");
    for (index, leg) in legs.iter().enumerate() {
        if index > 0 {
            sql.push("\n          UNION ALL\n");
        }
        sql.push_text(leg);
    }
    sql.push("\n                    ) s\n              ORDER BY ")
        .push(order_by)
        .push("\n              LIMIT $2");
    Ok(sql)
}

/// One sidecar's leg of the substring arm.
///
/// There is no query-side CTE here: the `LIKE` predicate reads no tsquery,
/// so computing a `websearch_to_tsquery` and a `plainto_tsquery` per
/// statement would be paid for and never read.
#[cfg(any(test, feature = "testkit"))]
fn substring_leg_sql(
    leg: &SidecarLeg<'_>,
    bands: RenderBands,
    req: &MemorySearchRequest,
) -> Result<SqlText, StorageError> {
    let projection = leg.projection;
    let mut tag_pred = SqlText::new("");
    if let Some(column) = projection.tag_column.as_deref()
        && !req.tags.is_empty()
    {
        tag_pred
            .push(" AND c.")
            .push_ident(&PgIdent::column(column)?)
            .push(" ")
            .push(tag_operator(req.tag_match))
            .push(" $3::text[]");
    }
    substring_leg_sql_parts(
        leg,
        bands,
        &tag_pred,
        &admit_side_restriction(req, SUBSTRING_MEMORY_ID)?,
    )
}

fn substring_leg_sql_parts(
    leg: &SidecarLeg<'_>,
    bands: RenderBands,
    tag_pred: &SqlText,
    admit_pred: &SqlText,
) -> Result<SqlText, StorageError> {
    let projection = leg.projection;
    let own_schemas = leg.schema_literals()?;
    let table = PgIdent::table(&projection.sidecar_table)?;
    let key = projection_key_ident(projection)?;
    let search_text = sidecar_text_sql(projection)?;
    // A flat band: the substring arm ranks nothing, it only admits — hence
    // zero width, and no `ts_rank` call to normalize.
    let mut floor = SqlText::new("");
    floor.push_f32_fixed(
        bands.substring.floor,
        proxiima_core::ledger!(Proxiima.Search.bandDecimalPlaces),
    )?;
    // Same reason as the ranked arm's: this window is shared across the
    // missing schemas now, so a row admission will drop must not spend a
    // slot in it. See `admit_side_restriction`.
    // `c.{key}` is the sidecar's DECLARED memory-key column and `m.t` the
    // kernel memory table's own; the leg aliases its projection back to `t`
    // so the row shape and the union's ordering are one spelling whatever
    // a spiice names its column.
    let mut sql = SqlText::new(
        "SELECT * FROM (
         WITH eligible_memory AS MATERIALIZED (
             SELECT source.t, source.handle, source.kind, source.owner_id, source.schema_id,
                    source.occurred_at
               FROM proxiima_core.live_memory source
              WHERE source.owner_id = ANY($7::uuid[])
                AND source.schema_id = ANY($8::text[])
                AND source.schema_id = ANY(ARRAY[",
    );
    sql.push_text(&own_schemas)
        .push(
            "]::text[])
         )
         SELECT m.t AS t,
                ",
        )
        .push_text(&floor)
        .push(
            "::real AS lexical_score
           FROM eligible_memory m
           JOIN ",
        )
        .push_ident(&table)
        .push(
            " c
             ON c.",
        )
        .push_ident(&key)
        .push(
            " = m.t
            AND (lower(",
        )
        .push_text(&search_text)
        .push(
            ") LIKE $1 ESCAPE '\\')
            ",
        )
        .push_text(tag_pred)
        .push(
            "
          WHERE EXISTS (SELECT 1 FROM eligible_memory)
            ",
        )
        .push_text(admit_pred)
        .push(
            "
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(m.t) <= $5)
            AND ($6::uuid IS NULL OR m.t < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0 OR ",
        )
        .push_text(&observed_window_sql("$13", "$14"))
        .push(
            ")
         ) leg",
        );
    Ok(sql)
}

/// The ranked arm: `<spiice>.projection` ALONE, one statement for the whole
/// spiice.
///
/// "Alone" is literal and load-bearing, in two ways.
///
/// The owner predicate reads `p.owner_id`, not `memory.owner_id` through a
/// join, which is the only spelling the composite
/// `gin(owner_id, search_tsv)` can serve — a join puts the owner on the
/// other side of the index and leaves the GIN with the tsvector half of a
/// two-column index. The two columns cannot disagree: the projection row is
/// FK'd to `memory (t) ON DELETE CASCADE`, so it never outlives its
/// admission, and owner transfer rewrites both in one transaction
/// (`access::transfer`, driven by the projection surface's declared
/// `TransferLeg::Rehomed` like every other followed table).
///
/// And there is no sidecar join at all. `{sidecar}` is a per-SCHEMA value;
/// one statement over a spiice's five projected schemas cannot name it, so
/// the snippet is fetched after paging instead. The arm therefore binds no
/// `LIKE` pattern, and `every_bind_is_where_the_scan_binds_it` pins the
/// emitted placeholder numbering against the order the scan binds.
///
/// `schema_id` is a row predicate — `= ANY($8)` — rather than a
/// projection-selection criterion, which is what lets one statement serve
/// the whole participating set.
///
/// The admit-side restriction ([`admit_side_restriction`]) is the third
/// predicate that has to be here rather than only at admit. See that
/// function.
#[cfg(any(test, feature = "testkit"))]
fn ranked_projection_sql(
    spiice: &SpiiceScan<'_>,
    req: &MemorySearchRequest,
    rescue: bool,
) -> Result<SqlText, StorageError> {
    let mut tag_pred = SqlText::new("");
    if !req.tags.is_empty() {
        // Every participating schema declares a `tag_column` when the
        // request carries tags — `core_search_spiices` drops the ones that
        // do not — and the predicate reads `p.tag`, a column every
        // projection row has (default `'{}'`). So it is uniform across the
        // spiice and only the SCHEMA SET narrows.
        tag_pred
            .push(" AND p.tag ")
            .push(tag_operator(req.tag_match))
            .push(" $3::text[]");
    }
    let rows = if rescue {
        RankedRows::Both
    } else {
        RankedRows::Exact
    };
    let admit = admit_side_restriction(req, RANKED_MEMORY_ID)?;
    // This statement's admission side already holds the reader's filters.
    ranked_projection_sql_parts(spiice, QuerySide::Analyzed, rows, &tag_pred, None)
        .map(|parts| parts.body(&admit).statement(candidate_order(req)))
}

/// The unbounded matching rows and the bounded per-pair recency statement.
pub(crate) struct RankedCandidates {
    pub(crate) body: SqlText,
    recency: SqlText,
}

impl RankedCandidates {
    pub(crate) fn order_sql(order: SearchOrder) -> &'static str {
        match order {
            SearchOrder::Relevance => "lexical_score DESC, p.memory_id DESC",
            SearchOrder::Recency => "p.memory_id DESC",
        }
    }

    pub(crate) fn statement(&self, order: SearchOrder) -> SqlText {
        match order {
            SearchOrder::Relevance => Self::first_rows(self.body.clone(), order),
            SearchOrder::Recency => self.recency.clone(),
        }
    }

    /// The first `$2` rows of `sql` in `order`.
    fn first_rows(mut sql: SqlText, order: SearchOrder) -> SqlText {
        sql.push("\n          ORDER BY ")
            .push(Self::order_sql(order))
            .push("\n          LIMIT $2");
        sql
    }
}

/// The statements of a spiice's migrated lexical candidate function.
///
/// When every exact score renders above every rescue score
/// ([`bands_are_disjoint`]), relevance order puts each exact match before
/// each rescue match. The function then returns the exact matches first and
/// asks for rescue matches only to fill the window they leave: the single
/// pass's rows, in its order. Bands that overlap interleave the two kinds,
/// and only one statement over both ranks them.
pub(crate) enum LexicalCandidates {
    /// One statement analyzes the query and ranks both kinds of match.
    SinglePass(RankedCandidates),
    /// The function analyzes the query once and runs the stages it needs.
    Staged(Box<StagedCandidates>),
}

/// The stages of a spiice whose exact band renders above its rescue band.
///
/// Each reads the query its function analyzed once: `$1` is the analyzed
/// text, `$15` the exact tsquery, `$16` the rescue tsquery and `$17` the
/// rescue tsquery of each of its words.
pub(crate) struct StagedCandidates {
    multilingual: bool,
    /// The rows the exact query matches.
    pub(crate) exact: StagedStatement,
    /// The rows the rescue query matches and the exact one does not.
    pub(crate) rescue: StagedStatement,
    /// The rows either query matches, for recency order, which interleaves
    /// the two kinds.
    pub(crate) merged: StagedStatement,
}

/// One stage of the staged function, in its two shapes over one ranked core.
///
/// The probe ranks the projection alone and checks each of its first
/// [`probe_limit_sql`] rows' authorization in the stage's order, so a stage
/// whose window fills from them authorizes no row beyond them. When a row
/// happened stands on its memory alone, so a period reads that of every
/// matching row first. The full statement authorizes every matching row; the
/// function runs it only when the probe saw its whole budget and still had rows
/// left to fill, where the probe cannot know which rows lie beyond it.
pub(crate) struct StagedStatement {
    parts: RankedParts,
}

impl StagedStatement {
    /// Every authorized matching row, before its ordering and limit.
    pub(crate) fn full(&self) -> RankedCandidates {
        self.parts.body(&candidate_authorization(
            self.parts.searched,
            "p.memory_id",
            &SqlText::new(""),
        ))
    }

    /// The first [`probe_limit_sql`] of `$2` matching rows in `order`, each as
    /// `t, schema_id, lexical_score, admitted`, in that order.
    pub(crate) fn probe(&self, order: SearchOrder) -> SqlText {
        self.parts.probe(order)
    }
}

/// How many projection rows a stage's probe reads for a window of `limit`:
/// four times the window, so a window survives three rows in four failing
/// authorization, and never more than 4 000, so the probe stays a bounded
/// prefix of the full statement.
pub(crate) fn probe_limit_sql(limit: &'static str) -> SqlText {
    SqlText::fill(
        "LEAST({limit} * 4, 4000)",
        &[("{limit}", &SqlText::new(limit))],
    )
}

impl StagedCandidates {
    /// The text the tsqueries are built from, from the raw query `raw`.
    pub(crate) fn analyzed_sql(&self, raw: &'static str) -> SqlText {
        analyzed_query_sql(self.multilingual, raw)
    }

    /// The exact tsquery of the analyzed text `text`.
    pub(crate) fn exact_tsquery_sql(&self, text: &'static str) -> SqlText {
        tsquery_sql(self.multilingual, EXACT_TSQUERY, text)
    }

    /// The rescue tsquery of the analyzed text `text`.
    pub(crate) fn rescue_tsquery_sql(&self, text: &'static str) -> SqlText {
        tsquery_sql(self.multilingual, RESCUE_TSQUERY, text)
    }

    /// The rescue tsquery of each word of the analyzed text `text`.
    pub(crate) fn rescue_words_sql(&self, text: &'static str) -> SqlText {
        rescue_words_sql(self.multilingual, text)
    }
}

/// Which of a query's matches a ranked statement selects.
#[derive(Clone, Copy)]
enum RankedRows {
    /// The rows the exact query matches, at their exact score.
    Exact,
    /// The rows the rescue query matches and the exact one does not, at
    /// their rescue score.
    RescueOnly,
    /// The rows either query matches, at the higher of their two scores.
    Both,
}

/// Where a ranked statement reads its query from.
#[derive(Clone, Copy)]
enum QuerySide {
    /// The statement analyzes the raw query `$1` itself, in its `q` CTE.
    Analyzed,
    /// The function analyzed it before the statement: `$1` is the analyzed
    /// text, `$15` the exact tsquery, `$16` the rescue tsquery and `$17` the
    /// rescue tsquery of each of its words.
    Bound,
}

impl QuerySide {
    /// The `WITH` entries that precede the `SELECT`, and what follows the
    /// projection's alias in its `FROM`.
    fn prelude(self, multilingual: bool) -> (Vec<SqlText>, &'static str) {
        match self {
            Self::Analyzed => (vec![query_side_cte(multilingual)], " p, q"),
            Self::Bound => (Vec::new(), " p"),
        }
    }

    /// Each registered configuration's exact tsquery, computed once per
    /// statement rather than once per matching row.
    fn language_tsqueries(self) -> SqlText {
        let (text, _, _) = self.operands();
        let from = match self {
            Self::Analyzed => ", q",
            Self::Bound => "",
        };
        SqlText::fill(
            "lang_tsq AS MATERIALIZED (
             SELECT l.config, websearch_to_tsquery(l.config, {text}) AS tsq
               FROM proxiima_core.lexical_languages l{from}
         )",
            &[
                ("{text}", &SqlText::new(text)),
                ("{from}", &SqlText::new(from)),
            ],
        )
    }

    /// The analyzed text, the exact tsquery and the rescue tsquery.
    fn operands(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Analyzed => ("q.analyzed", "q.tsq", "q.any_tsq"),
            Self::Bound => ("$1", "$15::tsquery", "$16::tsquery"),
        }
    }

    /// The set of the query's words a projection row holds, one bit for each
    /// word's place in the list. A bound list is a constant to the planner, so
    /// the places after its last word cost nothing.
    fn held_words(self) -> SqlText {
        let mut sql = SqlText::new("(0::bigint");
        for place in 0..RESCUE_WORDS_MAX {
            sql.push(" + CASE WHEN p.search_tsv @@ ")
                .push(match self {
                    Self::Analyzed => "q.word_tsqs",
                    Self::Bound => "($17::tsquery[])",
                })
                .push("[")
                .push_u64(place + 1)
                .push("] THEN ")
                .push_u64(1 << place)
                .push(" ELSE 0 END");
        }
        sql.push(")");
        sql
    }

    /// How many words the query has.
    fn word_count(self) -> &'static str {
        match self {
            Self::Analyzed => "cardinality((SELECT q.word_tsqs FROM q))",
            Self::Bound => "cardinality($17::tsquery[])",
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "the statement text is the length of the function"
)]
fn ranked_projection_sql_parts(
    spiice: &SpiiceScan<'_>,
    side: QuerySide,
    rows: RankedRows,
    tag_pred: &SqlText,
    rescue_switch: Option<&'static str>,
) -> Result<RankedParts, StorageError> {
    let head = spiice.head();
    let table = PgIdent::table(&head.projection_table)?;
    let tsv = "p.search_tsv";
    let multilingual = multilingual(head);
    let (mut ctes, from) = side.prelude(multilingual);
    let (_, exact_tsq, rescue_tsq) = side.operands();
    // A per-row surface ranks each row against the query analyzed in the
    // row's own configuration: one tsquery per registered configuration,
    // joined on the row's. Every row's configuration is registered (its
    // column references `lexical_languages`), and the function asserts the
    // owner scope that reads them, so the join keeps every row.
    let ranks_exact = !matches!(rows, RankedRows::RescueOnly);
    let per_language = multilingual && ranks_exact;
    let rank_tsq = if per_language {
        ctes.push(side.language_tsqueries());
        "lt.tsq"
    } else {
        exact_tsq
    };
    let weights = rank_weight_array(head)?;
    // The score windows and the `ts_rank` normalization flags are READ OFF
    // the declaration, resolved by name. Raw `ts_rank` is not comparable
    // across corpora; a band is, which is what makes a cross-spiice merge
    // meaningful — and a band whose normalization is undeclared is a window
    // two renderers can fill differently while claiming the same number.
    let exact = spiice.bands.exact;
    let rescue_band = spiice.bands.rescue;
    let mut exact_match = SqlText::new(tsv);
    exact_match.push(" @@ ").push(exact_tsq);
    let mut rescue_match = SqlText::new("");
    if let Some(flag) = rescue_switch {
        rescue_match.push(flag).push(" AND ");
    }
    rescue_match
        .push(rescue_tsq)
        .push(" IS NOT NULL AND ")
        .push(tsv)
        .push(" @@ ")
        .push(rescue_tsq);
    let mut exact_score = SqlText::new("");
    push_band_floor(&mut exact_score, exact)?;
    exact_score
        .push(" + LEAST(COALESCE(ts_rank_cd(")
        .push_text(&weights)
        .push(tsv)
        .push(", ")
        .push(rank_tsq);
    push_normalization(&mut exact_score, exact);
    exact_score.push("), 0.0), 1.0) * ");
    push_band_width(&mut exact_score, exact)?;
    let mut rescue_score = SqlText::new("");
    push_band_floor(&mut rescue_score, rescue_band)?;
    rescue_score
        .push(" + LEAST(COALESCE(ts_rank(")
        .push_text(&weights)
        .push(tsv)
        .push(", ")
        .push(rescue_tsq);
    push_normalization(&mut rescue_score, rescue_band);
    rescue_score.push("), 0.0) * 100.0, 1.0) * ");
    push_band_width(&mut rescue_score, rescue_band)?;
    // Ranked by relevance, a rescue match scores by the words it holds.
    let weighed = match rows {
        RankedRows::Exact => None,
        RankedRows::RescueOnly => Some((SqlText::new("NULL::real"), side.held_words())),
        RankedRows::Both => Some((
            SqlText::fill(
                "CASE WHEN {exact_match} THEN {exact_score} END",
                &[
                    ("{exact_match}", &exact_match),
                    ("{exact_score}", &exact_score),
                ],
            ),
            SqlText::fill(
                "CASE WHEN {rescue_match} THEN {held} END",
                &[
                    ("{rescue_match}", &rescue_match),
                    ("{held}", &side.held_words()),
                ],
            ),
        )),
    };
    // A row scores the higher of the arms that rank it. A statement that
    // selects one arm's rows has already matched each of them on that arm.
    let (scores, matched) = match rows {
        RankedRows::Exact => (exact_score, exact_match),
        RankedRows::RescueOnly => {
            let mut matched = rescue_match;
            matched
                .push(" AND NOT COALESCE(")
                .push_text(&exact_match)
                .push(", false)");
            (rescue_score, matched)
        }
        RankedRows::Both => {
            let scores = SqlText::fill(
                "CASE WHEN {exact_match}
                         THEN {exact_score}
                         ELSE 0.0 END, CASE WHEN {rescue_match}
                    THEN {rescue_score}
                    ELSE 0.0 END",
                &[
                    ("{exact_match}", &exact_match),
                    ("{exact_score}", &exact_score),
                    ("{rescue_match}", &rescue_match),
                    ("{rescue_score}", &rescue_score),
                ],
            );
            let mut matched = exact_match;
            matched.push(" OR (").push_text(&rescue_match).push(")");
            (scores, matched)
        }
    };
    let mut source = SqlText::new("");
    source.push_ident(&table).push(from);
    if per_language {
        source.push(", lang_tsq lt");
    }
    let mut select = SqlText::new(
        "
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    ",
    );
    select
        .push_text(&scores)
        .push(
            ",
                    0.0
                )::real AS lexical_score
           FROM ",
        )
        .push_text(&source);
    let weighed = weighed
        .map(|(exact_score, words)| {
            let mut floor = SqlText::new("");
            push_band_floor(&mut floor, rescue_band)?;
            let mut width = SqlText::new("");
            push_band_width(&mut width, rescue_band)?;
            Ok::<_, StorageError>(Weighed {
                select: SqlText::fill(
                    "SELECT p.memory_id, p.schema_id, {exact_score} AS exact_score,
                {words} AS words,
                {read_in_full} AS counted
           FROM {source}",
                    &[
                        (
                            "{read_in_full}",
                            &SqlText::new(spiice.searched().owner_read_in_full()),
                        ),
                        ("{exact_score}", &exact_score),
                        ("{words}", &words),
                        ("{source}", &source),
                    ],
                ),
                word_count: side.word_count(),
                floor,
                width,
            })
        })
        .transpose()?;
    let mut filters = SqlText::new("");
    if per_language {
        filters.push(
            "
            AND lt.config = p.lexical_language",
        );
    }
    filters
        .push(
            "
            AND (",
        )
        .push_text(&matched)
        .push(
            ")
            ",
        )
        .push_text(tag_pred)
        .push(
            "
            AND ($4::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) >= $4)
            AND ($5::timestamptz IS NULL
                 OR proxiima_core.memory_created_at(p.memory_id) <= $5)
            AND ($6::uuid IS NULL OR p.memory_id < $6)
            AND (num_nonnulls($13::timestamptz, $14::timestamptz) = 0
                 OR EXISTS (SELECT 1 FROM ",
        )
        .push(spiice.searched().versions())
        .push(" m WHERE m.t = p.memory_id AND ")
        .push_text(&observed_window_sql("$13", "$14"))
        .push("))");
    Ok(RankedParts {
        searched: spiice.searched(),
        ctes,
        select,
        weighed,
        filters,
    })
}

/// One ranked query, split where its statements supply the owner/schema scope.
struct RankedParts {
    searched: Searched,
    ctes: Vec<SqlText>,
    select: SqlText,
    weighed: Option<Weighed>,
    filters: SqlText,
}

/// What a relevance statement ranks rescue matches by: which of the query's
/// words each row holds, a rarer word counting more.
///
/// A row's score is its band's floor plus the band's width times the share its
/// words have in the weight of all the query's words. A word's weight is
/// `ln(1 + most / held)`: `held` is how many of the counted rows hold it,
/// `most` the count of the word most of them hold, each at least one. The
/// counts come from the rows the statement matches, in the same pass and
/// before their authorization, so the probe and the full statement score a row
/// alike; counted are the rescue matches of the owners the reader reads in
/// full ([`Searched::owner_read_in_full`]), since the words of a row the reader may not
/// read would show in the scores of others. An exact match holds the whole
/// query: its share is one.
struct Weighed {
    /// The matching rows as `memory_id, schema_id, exact_score, words,
    /// counted`, before the owner/schema scope.
    select: SqlText,
    word_count: &'static str,
    floor: SqlText,
    width: SqlText,
}

impl Weighed {
    /// The matching rows of `scope`, then the share of each set of words.
    fn ctes(&self, scope: &SqlText) -> [SqlText; 4] {
        let mut matched = SqlText::new("matched AS MATERIALIZED (");
        matched.push_text(&self.select).push_text(scope).push(")");
        let mut weights = SqlText::new(
            "word_weights AS MATERIALIZED (
             SELECT place, ln(1 + GREATEST(max(held) OVER (), 1)::float8 / GREATEST(held, 1)) AS weight
               FROM (SELECT place,
                            sum(rows) FILTER (WHERE words & (1::bigint << place) <> 0) AS held
                       FROM word_sets CROSS JOIN generate_series(0, ",
        );
        weights.push(self.word_count).push(
            " - 1) AS place
                      GROUP BY place) counted
         )",
        );
        [
            matched,
            SqlText::new(
                "word_sets AS MATERIALIZED (
             SELECT words, count(*) FILTER (WHERE counted AND exact_score IS NULL) AS rows
               FROM matched GROUP BY words
         )",
            ),
            weights,
            SqlText::new(
                "word_shares AS MATERIALIZED (
             SELECT words, sum(weight) / (SELECT sum(weight) FROM word_weights) AS share
               FROM word_sets JOIN word_weights ON words & (1::bigint << place) <> 0
              GROUP BY words
         )",
            ),
        ]
    }

    /// The scored rows that `admit` lets through.
    fn scored(&self, admit: &SqlText) -> SqlText {
        SqlText::fill(
            "
         SELECT p.memory_id AS t,
                p.schema_id,
                GREATEST(
                    p.exact_score,
                    CASE WHEN p.words IS NOT NULL
                         THEN {floor} + CASE WHEN p.exact_score IS NULL
                                             THEN COALESCE(s.share, 0.0)
                                             ELSE 1.0 END * {width} END,
                    0.0
                )::real AS lexical_score
           FROM matched p
           LEFT JOIN word_shares s ON s.words = p.words
          WHERE true{admit}",
            &[
                ("{floor}", &self.floor),
                ("{width}", &self.width),
                ("{admit}", admit),
            ],
        )
    }
}

impl RankedParts {
    /// The rows of the owners and schemas a request names.
    const SCOPE: &str = "p.owner_id = ANY($7::uuid[]) AND p.schema_id = ANY($8::text[])";

    /// `WITH` and the entries, `extra` last, or nothing.
    fn with(&self, extra: &[SqlText]) -> SqlText {
        let mut sql = SqlText::new("");
        for (index, cte) in self.ctes.iter().chain(extra).enumerate() {
            sql.push(if index == 0 { "WITH " } else { ", " })
                .push_text(cte);
        }
        sql
    }

    fn matches(&self, scope: &'static str, admit: &SqlText) -> SqlText {
        let mut sql = self.select.clone();
        sql.push_text(&self.within(scope)).push_text(admit);
        sql
    }

    /// The `WHERE` clause of the rows of `scope`, before any authorization.
    fn within(&self, scope: &'static str) -> SqlText {
        let mut sql = SqlText::new(" WHERE ");
        sql.push(scope).push_text(&self.filters);
        sql
    }

    /// The newest K rows of the union must be among the newest K of each
    /// owner/schema pair. Keep the two range keys in the inner ordering.
    /// With scalar equality PostgreSQL discards them as constant sort keys
    /// and can walk the global primary key past every newer neighbour.
    /// Singleton ANY keeps the range ordering visible to the planner.
    fn newest(&self, admit: &SqlText, limit: &SqlText) -> SqlText {
        let mut sql = SqlText::new(
            " SELECT page.t, page.schema_id, page.lexical_score
               FROM (SELECT DISTINCT unnest($7::uuid[]) AS owner_id) owners
              CROSS JOIN (SELECT DISTINCT unnest($8::text[]) AS schema_id) schemas
              CROSS JOIN LATERAL (",
        );
        sql.push_text(&self.matches(
            "p.owner_id = ANY(ARRAY[owners.owner_id]) AND p.schema_id = ANY(ARRAY[schemas.schema_id])",
            admit,
        ))
        .push(" ORDER BY p.owner_id, p.schema_id, p.memory_id DESC LIMIT ")
        .push_text(limit)
        .push(") page ORDER BY page.t DESC LIMIT ")
        .push_text(limit);
        sql
    }

    /// Every match that `admit` lets through, scored for relevance order, and
    /// the `WITH` entries it reads.
    fn scoped_matches(&self, admit: &SqlText) -> (Vec<SqlText>, SqlText) {
        match &self.weighed {
            Some(weighed) => (
                weighed.ctes(&self.within(Self::SCOPE)).into(),
                weighed.scored(admit),
            ),
            None => (Vec::new(), self.matches(Self::SCOPE, admit)),
        }
    }

    /// The full statement applies authorization before taking any window.
    fn body(&self, admit: &SqlText) -> RankedCandidates {
        let (ctes, matches) = self.scoped_matches(admit);
        let mut body = self.with(&ctes);
        body.push_text(&matches);
        let mut recency = self.with(&[]);
        recency.push_text(&self.newest(admit, &SqlText::new("$2::bigint")));
        RankedCandidates { body, recency }
    }

    fn probe(&self, order: SearchOrder) -> SqlText {
        let mut top = SqlText::new("top_proj AS MATERIALIZED (");
        let limit = probe_limit_sql("$2::bigint");
        let admit = SqlText::new("");
        let (mut ctes, matches) = match order {
            SearchOrder::Recency => (Vec::new(), self.newest(&admit, &limit)),
            SearchOrder::Relevance => self.scoped_matches(&admit),
        };
        top.push_text(&matches);
        match order {
            SearchOrder::Recency => &mut top,
            SearchOrder::Relevance => top
                .push(" ORDER BY ")
                .push(RankedCandidates::order_sql(order))
                .push(" LIMIT ")
                .push_text(&limit),
        };
        top.push(")");
        ctes.push(top);
        let mut sql = self.with(&ctes);
        sql.push(
            "
         SELECT tp.t, tp.schema_id, tp.lexical_score, (admitted.ok IS NOT NULL) AS admitted
           FROM top_proj tp
           LEFT JOIN LATERAL (SELECT 1 AS ok FROM ",
        )
        .push(self.searched.versions())
        .push(" authorized_memory WHERE ")
        .push_text(&candidate_authorization_body(
            self.searched,
            "tp.t",
            &SqlText::new(""),
        ))
        .push(
            " LIMIT 1) admitted ON true
          ORDER BY ",
        )
        .push(match order {
            SearchOrder::Relevance => "tp.lexical_score DESC, tp.t DESC",
            SearchOrder::Recency => "tp.t DESC",
        });
        sql
    }
}

/// Whether every exact score the ranked statements render lies above every
/// rescue score they render, whatever the ranks: an exact score is at least
/// its band's rendered floor, a rescue score at most its band's rendered
/// floor plus its rendered width. Freeze admits bands that overlap.
fn bands_are_disjoint(bands: RenderBands) -> Result<bool, StorageError> {
    let lowest_exact = band_units(bands.exact.floor)?;
    let highest_rescue =
        band_units(bands.rescue.floor)? + band_units(bands.rescue.ceiling - bands.rescue.floor)?;
    Ok(lowest_exact > highest_rescue)
}

/// A band number as the statements render it: at
/// `Proxiima.Search.bandDecimalPlaces`, as `Band::parts` does.
fn band_number(value: f32) -> Result<SqlText, StorageError> {
    let mut sql = SqlText::new("");
    sql.push_f32_fixed(
        value,
        proxiima_core::ledger!(Proxiima.Search.bandDecimalPlaces),
    )?;
    Ok(sql)
}

/// [`band_number`] in units of its last rendered place.
fn band_units(value: f32) -> Result<i64, StorageError> {
    let rendered = band_number(value)?;
    rendered.as_str().replace('.', "").parse().map_err(|_| {
        StorageError::Internal(format!(
            "band number {value} renders as {}",
            rendered.as_str()
        ))
    })
}

/// The band's floor, as [`band_number`] renders it.
fn push_band_floor(sql: &mut SqlText, band: Band) -> Result<(), StorageError> {
    sql.push_text(&band_number(band.floor)?);
    Ok(())
}

/// The band's width, as [`band_number`] renders it.
fn push_band_width(sql: &mut SqlText, band: Band) -> Result<(), StorageError> {
    sql.push_text(&band_number(band.ceiling - band.floor)?);
    Ok(())
}

/// The trailing `ts_rank` normalization argument, omitted when the band
/// declares none (as `Band::normalization_arg` does).
fn push_normalization(sql: &mut SqlText, band: Band) {
    if band.normalization != TS_RANK_NORMALIZATION_NONE {
        sql.push(", ").push_i64(i64::from(band.normalization));
    }
}

/// The candidate-side spelling of "this row's memory" in the ranked arm.
#[cfg(any(test, feature = "testkit"))]
const RANKED_MEMORY_ID: &str = "p.memory_id";
/// …and in a substring leg, which already drives `proxiima_core.memory m`.
#[cfg(any(test, feature = "testkit"))]
const SUBSTRING_MEMORY_ID: &str = "m.t";

/// The lexical candidate function's statements: staged when the spiice's
/// bands are disjoint, one single pass when they overlap.
pub(crate) fn projection_ranked_candidates(
    projections: &[MemorySearchProjection],
) -> Result<Option<LexicalCandidates>, StorageError> {
    let Some(spiice) = core_band_scan(projections) else {
        return Ok(None);
    };
    let candidates = if bands_are_disjoint(spiice.bands)? {
        LexicalCandidates::Staged(Box::new(StagedCandidates {
            multilingual: multilingual(spiice.head()),
            exact: staged_statement(&spiice, RankedRows::Exact)?,
            rescue: staged_statement(&spiice, RankedRows::RescueOnly)?,
            merged: staged_statement(&spiice, RankedRows::Both)?,
        }))
    } else {
        LexicalCandidates::SinglePass(candidate_statement(
            &spiice,
            QuerySide::Analyzed,
            RankedRows::Both,
        )?)
    };
    Ok(Some(candidates))
}

/// One statement of the lexical candidate function, before its ordering.
/// Request switches are values; table names and scoring remain
/// contract-owned. The single pass switches its rescue arm on `$9`; a stage
/// runs only when the function asks for its rows.
fn candidate_statement(
    spiice: &SpiiceScan<'_>,
    side: QuerySide,
    rows: RankedRows,
) -> Result<RankedCandidates, StorageError> {
    let admit = candidate_authorization(spiice.searched(), "p.memory_id", &SqlText::new(""));
    candidate_parts(spiice, side, rows).map(|parts| parts.body(&admit))
}

/// A stage of the staged function: its full statement and its probe.
fn staged_statement(
    spiice: &SpiiceScan<'_>,
    rows: RankedRows,
) -> Result<StagedStatement, StorageError> {
    candidate_parts(spiice, QuerySide::Bound, rows).map(|parts| StagedStatement { parts })
}

/// The candidate statements' ranked core, before their authorization.
fn candidate_parts(
    spiice: &SpiiceScan<'_>,
    side: QuerySide,
    rows: RankedRows,
) -> Result<RankedParts, StorageError> {
    // The scope's owners as one value per statement: the function's own
    // `search_path` keeps the planner from inlining it, so a bare call runs
    // once for every row the tsquery matches.
    let mut tags = SqlText::new(" AND (p.owner_id = ANY((SELECT ");
    tags.push(spiice.searched().owner_ids()).push(
        ")::uuid[])
                   OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                       AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[]))))",
    );
    tags.push_text(&candidate_tags(&SqlText::new("p.tag")));
    let rescue_switch = match side {
        QuerySide::Analyzed => Some("$9::boolean"),
        QuerySide::Bound => None,
    };
    ranked_projection_sql_parts(spiice, side, rows, &tags, rescue_switch)
}

/// The participating schemas the candidate functions render: those on core
/// bands, which the merge can compare.
fn core_band_scan(projections: &[MemorySearchProjection]) -> Option<SpiiceScan<'_>> {
    SpiiceScan::new(
        projections
            .iter()
            .filter(|projection| has_comparable_renderer_bands(projection))
            .collect(),
    )
}

fn has_comparable_renderer_bands(projection: &MemorySearchProjection) -> bool {
    matches!(projection.band_comparability, BandComparability::CoreBands)
        && projection.render_bands.is_some()
}

#[cfg(any(test, feature = "testkit"))]
const fn candidate_order_of(recency: bool) -> SearchOrder {
    if recency {
        SearchOrder::Recency
    } else {
        SearchOrder::Relevance
    }
}

/// One sidecar's leg of the substring candidate statement and the schemas it
/// reads. A leg whose schemas the request does not name matches no row, so
/// the function leaves it out of the statement it plans.
pub(crate) struct CandidateLeg {
    pub(crate) table: String,
    pub(crate) schemas: Vec<String>,
    pub(crate) sql: SqlText,
}

/// The substring candidate statement as its legs and the ordering that
/// merges them: ONE author of both the whole statement the plan guards read
/// and the per-request statement the migrated function assembles.
pub(crate) struct SubstringCandidates {
    pub(crate) legs: Vec<CandidateLeg>,
}

impl SubstringCandidates {
    /// The text a statement over some of the legs is made of: what comes
    /// before the legs, between them and after them. The whole statement the
    /// plan guards read and the one the migrated function assembles per
    /// request are both this frame around their legs.
    pub(crate) fn frame() -> (&'static str, &'static str, &'static str) {
        ("SELECT s.t, s.lexical_score FROM (", " UNION ALL ", ") s")
    }

    pub(crate) fn order_sql(order: SearchOrder) -> &'static str {
        match order {
            SearchOrder::Relevance => "s.lexical_score DESC, s.t DESC",
            SearchOrder::Recency => "s.t DESC",
        }
    }

    #[cfg(any(test, feature = "testkit"))]
    fn statement<'a>(legs: impl Iterator<Item = &'a CandidateLeg>, order: SearchOrder) -> SqlText {
        let (open, between, close) = Self::frame();
        let mut sql = SqlText::new(open);
        for (index, leg) in legs.enumerate() {
            if index > 0 {
                sql.push(between);
            }
            sql.push_text(&leg.sql);
        }
        sql.push(close)
            .push(" ORDER BY ")
            .push(Self::order_sql(order))
            .push(" LIMIT $2");
        sql
    }
}

pub(crate) fn projection_substring_candidates(
    projections: &[MemorySearchProjection],
) -> Result<Option<SubstringCandidates>, StorageError> {
    let Some(spiice) = core_band_scan(projections) else {
        return Ok(None);
    };
    substring_candidate_legs(&spiice)
}

fn substring_candidate_legs(
    spiice: &SpiiceScan<'_>,
) -> Result<Option<SubstringCandidates>, StorageError> {
    let legs = sidecar_legs(
        spiice
            .schemas
            .iter()
            .copied()
            .filter(|projection| projection.substring != SubstringArm::Off),
    )
    .iter()
    .map(|leg| {
        let tags = match leg.projection.tag_column.as_deref() {
            None => SqlText::new(" AND $3::text[] IS NULL"),
            Some(column) => {
                let mut qualified = SqlText::new("c.");
                qualified.push_ident(&PgIdent::column(column)?);
                candidate_tags(&qualified)
            }
        };
        // A head carries its memory's schema (`memory_align_head`), so the
        // leg's own schemas bound the heads it checks as well: without
        // them the head check reads every head the owner has.
        let mut heads_of_leg = SqlText::new(" AND authorized_head.schema_id = ANY(ARRAY[");
        heads_of_leg
            .push_text(&leg.schema_literals()?)
            .push("]::text[])");
        let sql = substring_leg_sql_parts(
            leg,
            spiice.bands,
            &tags,
            &candidate_authorization(spiice.searched(), "m.t", &heads_of_leg),
        )?;
        Ok(CandidateLeg {
            table: leg.projection.sidecar_table.clone(),
            schemas: leg
                .schema_ids
                .iter()
                .map(|schema| (*schema).to_owned())
                .collect(),
            sql,
        })
    })
    .collect::<Result<Vec<_>, StorageError>>()?;
    if legs.is_empty() {
        return Ok(None);
    }
    Ok(Some(SubstringCandidates { legs }))
}

fn candidate_tags(column: &SqlText) -> SqlText {
    let mut sql = SqlText::new(
        " AND ($3::text[] IS NULL OR CASE WHEN $12::boolean \
         THEN ",
    );
    sql.push_text(column)
        .push(" @> $3::text[] ELSE ")
        .push_text(column)
        .push(" && $3::text[] END)");
    sql
}

/// The candidate statements' authorization of `memory_id`; `head_filter` is
/// an extra predicate on `authorized_head`, or empty.
///
/// A head has its versions' owner (`Proxiima.Identity.seriesContract`), so
/// the physical head is looked up among its memory's owner's heads alone.
fn candidate_authorization(
    searched: Searched,
    memory_id: &'static str,
    head_filter: &SqlText,
) -> SqlText {
    let mut sql = SqlText::new(" AND EXISTS (SELECT 1 FROM ");
    sql.push(searched.versions())
        .push(" authorized_memory WHERE ")
        .push_text(&candidate_authorization_body(
            searched,
            memory_id,
            head_filter,
        ))
        .push(")");
    sql
}

/// The condition [`candidate_authorization`] asks of `authorized_memory`,
/// the live memory version `memory_id`.
fn candidate_authorization_body(
    searched: Searched,
    memory_id: &'static str,
    head_filter: &SqlText,
) -> SqlText {
    let mut sql = SqlText::new("authorized_memory.t = ");
    sql
    .push(memory_id)
    // `Proxiima.Decisions.foundByWords`,
    // `Proxiima.Decisions.a_found_word_is_a_shown_word`: the searched text of
    // a decision holds sentences, and the audience of a Goal is told only
    // their number.
    .push(" \
         AND (authorized_memory.schema_id <> 'core/decision-v1' \
              OR authorized_memory.owner_id = ANY((SELECT proxiima_core.search_owner_ids())::uuid[])) \
         AND (authorized_memory.owner_id = ANY($7::uuid[]) \
              OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL \
                  AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($7::uuid[])))) \
         AND ($11::text IS NULL OR authorized_memory.kind::text = $11) \
         AND (NOT $10::boolean \
              OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL \
                  AND authorized_memory.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads())) \
              OR EXISTS (SELECT 1 FROM ")
    .push(searched.heads())
    .push(" authorized_head \
         WHERE authorized_head.owner_id = authorized_memory.owner_id \
         AND authorized_head.t = authorized_memory.t \
         AND authorized_head.handle = authorized_memory.handle")
    .push_text(head_filter)
    .push("))");
    sql
}

/// The closed Memory kind label shared by candidate selection and admission.
/// The active candidate functions bind it as a search value.
fn kind_literal(kind: Option<EntityKind>) -> Option<&'static str> {
    kind.and_then(proxiima_core::MemoryKind::of)
        .map(PgMemoryKind::from)
        .map(PgMemoryKind::label)
}

/// Every filter admission applies, applied to the CANDIDATE statements too.
///
/// Admission is not candidate-preserving. `search_admit_sql` drops rows the
/// candidate window already paid for, so a window spent on rows this step
/// will drop is a window that admits fewer than `limit` results while
/// admissible rows sat just below the cut. With ONE global top-`overfetch`
/// per spiice it is reachable at `limit = 1` (`overfetch` =
/// 20): twenty-five doomed rows of one schema starve another schema's live
/// row out of the window entirely, the starved schema is then reported
/// "missing", and the substring arm re-finds it at its FLAT floor — a real
/// result at a wrong, lower score, or no result at all when the match is
/// lexeme-only.
///
/// TWO filters land here:
///
/// 1. **Supersession.** `HeadsOnly` is the tool default and what
///    `core_recall` sends. Measured on a 25-revision backlog: the starved
///    row scores `0.250000` (substring floor) without this predicate and
///    `0.545455` (its exact band) with it.
/// 2. **Kind.** `kind` does NOT narrow the participating schema set the way
///    `schema_id` does, because ONE schema id may register under two kinds —
///    spiice #0's `core/agent-derivation-v1` is both an `Abstraction` and a
///    `Perspective`. The projection carries no kind column, so under
///    `kind = Perspective` the abstraction-kind rows of that same schema id
///    enter the window and admit drops them after. Measured on the same
///    tree, same row: `0.250000` at `limit = 1` and `0.545455` at
///    `limit = 8`. A score that depends on the page size is not a score.
///
/// Mirror admission predicates before limiting candidates so rejected versions
/// cannot spend the candidate budget.
///
/// # Cost
///
/// One index probe into `proxiima_core.memory` (`UNIQUE (t)`) per MATCHING
/// row — not per RETURNED candidate. `ORDER BY lexical_score DESC` has no
/// index to walk, so the sort is fed by every row the `@@` matches and
/// `overfetch_k` bounds only what comes back out; the EXISTS is evaluated
/// below that sort. Measured at 50 000 matching rows: **+51%**. `HeadsOnly`
/// adds a second probe into `memory_head` (keyed by `handle`).
///
/// The planner is free to answer with a hash join instead, and at 25 000
/// heads it was FASTER doing so (51.5 ms vs 85.8 ms), so the plan pin asserts
/// the nested loop's index names when it gets a nested loop and does not
/// forbid the alternative. `include_superseded` requests with no `kind`
/// filter render nothing here and keep the unfiltered window.
#[cfg(any(test, feature = "testkit"))]
fn admit_side_restriction(
    req: &MemorySearchRequest,
    memory_id: &'static str,
) -> Result<SqlText, StorageError> {
    let heads_only = matches!(req.supersession, SupersessionStatus::HeadsOnly);
    let kind = kind_literal(req.kind);
    let mut sql = SqlText::new("");
    if !heads_only && kind.is_none() {
        return Ok(sql);
    }
    if memory_id == SUBSTRING_MEMORY_ID {
        // The leg already drives `proxiima_core.live_memory m`, so the kind is a
        // column predicate on a row it has already fetched and only the head
        // lookup needs a probe.
        if let Some(kind) = kind {
            sql.push("\n            AND m.kind = ").push_literal(kind)?;
        }
        if heads_only {
            sql.push(
                "
            AND EXISTS (SELECT 1
                          FROM proxiima_core.memory_head hh
                         WHERE hh.handle = m.handle AND hh.t = m.t)",
            );
        }
        return Ok(sql);
    }
    sql.push(
        "
            AND EXISTS (SELECT 1
                          FROM proxiima_core.live_memory hm",
    );
    if heads_only {
        sql.push(
            "
                          JOIN proxiima_core.memory_head hh
                            ON hh.handle = hm.handle AND hh.t = hm.t",
        );
    }
    sql.push(
        "
                         WHERE hm.t = ",
    )
    .push(memory_id);
    if let Some(kind) = kind {
        sql.push("\n                           AND hm.kind = ")
            .push_literal(kind)?;
    }
    sql.push(")");
    Ok(sql)
}

/// Load snippets by sidecar key for the rows that made the page. A row without a loaded snippet keeps an empty snippet.
/// Admission checks declared sidecar presence independently of hydration.
async fn hydrate_snippets_on_connection(
    connection: &mut PgConnection,
    projections: &[MemorySearchProjection],
    searched: Searched,
    results: &mut [MemorySearchResult],
) -> Result<(), StorageError> {
    let keys = results
        .iter()
        .map(|result| (result.memory_id.into_inner(), result.schema_id.as_str()));
    let snippets = load_snippets_on_connection(connection, projections, searched, keys).await?;
    for result in results {
        if let Some(snippet) = snippets.get(&result.memory_id.into_inner()) {
            result.snippet.clone_from(snippet);
        }
    }
    Ok(())
}

fn tag_operator(tag_match: TagMatch) -> &'static str {
    match tag_match {
        TagMatch::Any => "&&",
        TagMatch::All => "@>",
    }
}

/// Whether the query side must OR one `websearch_to_tsquery` per registered
/// configuration. Only a `PerRow` policy leaves the row's language unknown
/// to the query; a pinned one is known at build time.
fn multilingual(projection: &MemorySearchProjection) -> bool {
    matches!(projection.language, LanguagePolicy::PerRow { .. })
}

/// `ts_rank`'s weight array, or the empty string when the unit declares one
/// uniform level. Passing no array is not the same as passing the default
/// one only in spelling: with a single level every lexeme is class `D` and
/// the default `{0.1,0.2,0.4,1.0}` would scale every score by 0.1.
fn rank_weight_array(projection: &MemorySearchProjection) -> Result<SqlText, StorageError> {
    let mut sql = SqlText::new("");
    let Some(weights) = projection.rank_weights else {
        return Ok(sql);
    };
    sql.push("'{");
    for (index, weight) in weights.iter().enumerate() {
        if index > 0 {
            sql.push(",");
        }
        sql.push_f32(*weight)?;
    }
    sql.push("}'::float4[], ");
    Ok(sql)
}

/// Whether this search leaves out turns sent without a time, whose stored
/// occurrence is only the time of storing (`Proxiima.Search.windowHoldsTurn`,
/// `Proxiima.Search.no_window_holds_every_turn`).
fn leaves_undated_turns_out(req: &MemorySearchRequest) -> bool {
    req.time_basis == SearchTimeBasis::Observed
        && !window_holds_turn(
            req.query.is_some(),
            req.since.is_some() || req.until.is_some(),
            false,
        )
}

/// A query's window holds no turn that was sent without a time
/// (`Proxiima.Search.windowHoldsTurn`).
const fn window_holds_turn(ranked: bool, windowed: bool, time_sent: bool) -> bool {
    !(ranked && windowed) || time_sent
}

/// Keeps `m` unless it is a turn sent without a time.
fn dated_turns_sql() -> SqlText {
    let mut sql = SqlText::new(" AND (m.schema_id <> '");
    sql.push(UtteranceV1::SCHEMA_ID)
        .push("' OR m.occurred_at <> proxiima_core.memory_created_at(m.t))");
    sql
}

/// What was said around a turn in its conversation.
pub(crate) struct SaidAround {
    pub(crate) next: Option<NextTurn>,
    /// The first line of the person's next turn, where `next` is the agent's.
    pub(crate) person_reply: Option<String>,
    /// The first line of the person's last turn before it, where it is the
    /// agent's.
    pub(crate) replies_to: Option<String>,
    /// The turns these lines are of.
    pub(crate) turns: Vec<MemoryId>,
}

/// The turn, its next one's speaker and text, the person's reply, what the turn
/// itself replies to, and which turns these are.
type SaidAroundRow = (
    uuid::Uuid,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Vec<uuid::Uuid>,
);

/// What was said around each of `turns` in its conversation: the first line of
/// the next turn a read of that conversation from the turn would list, in the
/// same order (`Proxiima.Query.conversationPageKeys`), so a turn that is gone
/// is passed over, of the person's next one where the agent spoke first, and
/// before an agent's turn of the person's last one. One statement that reads
/// each conversation of an owner once, however many of `turns` it holds.
pub(crate) async fn load_turns_around_on_connection(
    connection: &mut PgConnection,
    turns: &[MemoryId],
) -> Result<HashMap<MemoryId, SaidAround>, StorageError> {
    let ids: Vec<uuid::Uuid> = turns.iter().map(|turn| turn.into_inner()).collect();
    let rows = sqlx::query_as::<_, SaidAroundRow>(turns_around_sql())
        .bind(ids)
        .bind(UtteranceV1::SCHEMA_ID)
        .fetch_all(connection)
        .await
        .map_err(map_err)?;
    rows.into_iter()
        .map(|(turn, speaker, text, reply, asked, turns)| {
            let speaker = match speaker.as_deref() {
                None => None,
                Some("user") => Some(Speaker::User),
                Some("agent") => Some(Speaker::Agent),
                Some(other) => {
                    return Err(StorageError::Internal(format!(
                        "invalid utterance speaker {other}"
                    )));
                }
            };
            let first_line = |text: String| NextTurn::of(Speaker::User, &text).line;
            let around = SaidAround {
                next: speaker
                    .zip(text)
                    .map(|(speaker, text)| NextTurn::of(speaker, &text)),
                person_reply: reply.map(first_line),
                replies_to: asked.map(first_line),
                turns: turns.into_iter().map(MemoryId::new).collect(),
            };
            Ok((MemoryId::new(turn), around))
        })
        .collect()
}

/// Binds `$1` the turns and `$2` their schema. A turn named and those around it
/// have one owner. Each conversation is read once, through the hash index on its
/// ID. One window hands every row the head nearest after it and the person's
/// nearest one, another an agent's row the person's nearest one before it. Where
/// the person spoke next, the two are one turn, and nothing is read for the
/// reply. Each
/// `LATERAL … OFFSET 0` fixes which side drives a read, so that no plan reads
/// turns outside the conversations named, or one of them again for each turn
/// named. A key is cast before the read that looks it up: under row security a
/// cast in the condition, which is not leakproof, would keep it from the index.
fn turns_around_sql() -> SqlText {
    let mut sql = SqlText::new(
        "WITH talk AS (
             SELECT DISTINCT named.owner_id, u.conversation_id
               FROM proxiima_core.live_memory named
              CROSS JOIN LATERAL (
                    SELECT conversation_id FROM proxiima_core.utterance_v1
                     WHERE t = named.t
                    OFFSET 0
              ) u
              WHERE named.t = ANY($1::uuid[])
         ), said AS (
             SELECT talk.owner_id, talk.conversation_id, c.speaker,
                    turn.t, turn.occurred_at, turn.head
               FROM talk
              CROSS JOIN LATERAL (
                    SELECT t, speaker FROM proxiima_core.utterance_v1
                     WHERE conversation_id = talk.conversation_id
                    OFFSET 0
              ) c
              CROSS JOIN LATERAL (
                    SELECT m.t, m.occurred_at, (",
    );
    sql.push_text(&is_series_head(Searched::Memories)).push(
        ") AS head
                      FROM proxiima_core.live_memory m
                     WHERE m.t = c.t AND m.owner_id = talk.owner_id AND m.schema_id = $2
                    OFFSET 0
              ) turn
         ), placed AS (
             SELECT owner_id, conversation_id, speaker, t, head,
                    row_number() OVER (
                        PARTITION BY owner_id, conversation_id ORDER BY occurred_at, t
                    ) AS place
               FROM said
         ), around AS (
             -- Read backwards, the least place passed is the nearest one after.
             SELECT t,
                    (min(ARRAY[lpad(place::text, 19, '0'), t::text])
                        FILTER (WHERE head) OVER later)[2]::uuid AS after,
                    (min(ARRAY[lpad(place::text, 19, '0'), t::text])
                        FILTER (WHERE head AND speaker = 'user') OVER later)[2]::uuid AS reply,
                    CASE WHEN speaker = 'agent' THEN
                        (max(ARRAY[lpad(place::text, 19, '0'), t::text])
                            FILTER (WHERE head AND speaker = 'user') OVER earlier)[2]::uuid
                    END AS asked
               FROM placed
             WINDOW later AS (
                        PARTITION BY owner_id, conversation_id ORDER BY place DESC
                        ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
                    ), earlier AS (
                        PARTITION BY owner_id, conversation_id ORDER BY place
                        ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
                    )
         )
         SELECT around.t, v.speaker, v.text, r.text, b.text,
                array_remove(ARRAY[around.after, around.reply, around.asked], NULL)
           FROM around
           LEFT JOIN LATERAL (
                SELECT speaker, text FROM proxiima_core.utterance_v1
                 WHERE t = around.after
                OFFSET 0
          ) v ON true
           LEFT JOIN LATERAL (
                SELECT text FROM proxiima_core.utterance_v1
                 WHERE t = around.reply AND around.reply <> around.after
                OFFSET 0
          ) r ON true
           LEFT JOIN LATERAL (
                SELECT text FROM proxiima_core.utterance_v1
                 WHERE t = around.asked
                OFFSET 0
          ) b ON true
          WHERE around.t = ANY($1::uuid[])",
    );
    sql
}

/// The turns around a page of hits, binding `$1` the turns and `$2` their schema.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn turns_around_sql_for_tests() -> SqlText {
    turns_around_sql()
}

/// [`search_admit_sql`] as `req` asks for it.
fn request_admit_sql(req: &MemorySearchRequest) -> SqlText {
    let heads_only = matches!(req.supersession, SupersessionStatus::HeadsOnly);
    let mut sql = search_admit_sql(Searched::of(req.kind), heads_only, req.time_basis);
    if leaves_undated_turns_out(req) {
        sql.push_text(&dated_turns_sql());
    }
    sql
}

/// Admission of hit `t`s `$1`. A head has its versions' owner
/// (`Proxiima.Identity.seriesContract`), so `HeadsOnly` looks the physical
/// head up among its memory's owner's heads alone.
fn search_admit_sql(searched: Searched, heads_only: bool, time_basis: SearchTimeBasis) -> SqlText {
    let clock = match time_basis {
        SearchTimeBasis::Created => STORED,
        SearchTimeBasis::Observed => OBSERVED,
    };
    // A heads-only admission keeps the heads alone, so the filter already
    // answers the flag; only a search over every version probes for it.
    let is_head = is_series_head(searched);
    let is_current = if heads_only {
        SqlText::new("TRUE")
    } else {
        is_head.clone()
    };
    let mut sql = SqlText::new(
        "SELECT m.t,
                m.handle AS series,
                (",
    );
    sql.push_text(&is_current)
        .push(
            ") AS is_current,
                m.owner_id,
                m.kind,
                m.schema_id,
                proxiima_core.memory_created_at(m.t) AS created_at,
                m.occurred_at, m.\"by\", m.via
           FROM ",
        )
        .push(searched.versions())
        .push(
            " m
          WHERE m.t = ANY($1::uuid[])
            AND (m.owner_id = ANY($2::uuid[])
                 OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                     AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($2::uuid[]))))
            AND ($3::text IS NULL OR m.kind::text = $3)
            AND ($4::text IS NULL OR m.schema_id = $4)
            AND ($5::timestamptz IS NULL
                 OR ").push(clock).push(" >= $5)
            AND ($6::timestamptz IS NULL
                 OR ").push(clock).push(" <= $6)
            ",
        );
    if heads_only {
        sql.push(" AND (").push_text(&is_head).push(")");
    }
    sql
}

/// Whether `m` is a head its reader sees: its series' head, or the version a
/// Goal publishes to the caller as the head. The one predicate a heads-only
/// admission filters by and a search over every version reports per hit.
fn is_series_head(searched: Searched) -> SqlText {
    let mut sql = SqlText::new("EXISTS (SELECT 1 FROM ");
    sql.push(searched.heads()).push(
        " h
                        WHERE h.owner_id = m.owner_id AND h.handle = m.handle AND h.t = m.t)
                OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                    AND m.t IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()))",
    );
    sql
}

/// The query side of a statement that analyzes the raw query `$1` itself:
/// `q.analyzed`, the exact tsquery `q.tsq`, the rescue tsquery `q.any_tsq`
/// and that of each word `q.word_tsqs`, each computed once.
fn query_side_cte(multilingual: bool) -> SqlText {
    SqlText::fill(
        "analyzed_query AS MATERIALIZED (
             SELECT {analyzed} AS analyzed
         ), q AS MATERIALIZED (
             SELECT s.analyzed,
                    {exact} AS tsq,
                    {rescue} AS any_tsq,
                    {words} AS word_tsqs
               FROM analyzed_query s
         )",
        &[
            ("{analyzed}", &analyzed_query_sql(multilingual, "$1")),
            (
                "{exact}",
                &tsquery_sql(multilingual, EXACT_TSQUERY, "s.analyzed"),
            ),
            (
                "{rescue}",
                &tsquery_sql(multilingual, RESCUE_TSQUERY, "s.analyzed"),
            ),
            ("{words}", &rescue_words_sql(multilingual, "s.analyzed")),
        ],
    )
}

/// The text a query's tsqueries are built from, from the raw query `raw`. A
/// `LanguagePolicy::PerRow` surface analyzes it under the deployment's
/// configuration; a pinned one only scrubs it.
fn analyzed_query_sql(multilingual: bool, raw: &'static str) -> SqlText {
    let template = if multilingual {
        "proxiima_core.lexical_query_text(proxiima_core.lexical_config(), proxiima_core.lexical_scrub({raw}))"
    } else {
        "proxiima_core.lexical_scrub({raw})"
    };
    SqlText::fill(template, &[("{raw}", &SqlText::new(raw))])
}

/// The exact query: the analyzed text as a web search.
const EXACT_TSQUERY: &str = "websearch_to_tsquery({config}, {text})";
/// The rescue query: any one of the analyzed text's lexemes, `NULL` when it
/// has none.
const RESCUE_TSQUERY: &str =
    "NULLIF(replace(plainto_tsquery({config}, {text})::text, ' & ', ' | '), '')::tsquery";

/// How many of a query's words a rescue match is weighed by.
const RESCUE_WORDS_MAX: u64 = proxiima_core::ledger!(Proxiima.Search.rescueWordsMax);

/// The rescue tsquery of each distinct word of the analyzed text `text`, in
/// their order, at most [`RESCUE_WORDS_MAX`]. Two words with one tsquery, as
/// `bike` and `bikes` have, are one. `tsquerysend` tells apart what `=` does
/// not: a prefix or a weight.
fn rescue_words_sql(multilingual: bool, text: &'static str) -> SqlText {
    let mut limit = SqlText::new("");
    limit.push_u64(RESCUE_WORDS_MAX);
    SqlText::fill(
        "ARRAY(SELECT word.tsq
                             FROM (SELECT {tsq} AS tsq, split.place
                                     FROM regexp_split_to_table({text}, '\\s+')
                                          WITH ORDINALITY AS split(word, place)) word
                            WHERE word.tsq IS NOT NULL
                            GROUP BY word.tsq, tsquerysend(word.tsq)
                            ORDER BY min(word.place)
                            LIMIT {limit})",
        &[
            (
                "{tsq}",
                &tsquery_sql(multilingual, RESCUE_TSQUERY, "split.word"),
            ),
            ("{text}", &SqlText::new(text)),
            ("{limit}", &limit),
        ],
    )
}

/// `template`'s tsquery of the analyzed text `text`. A
/// `LanguagePolicy::PerRow` surface cannot know the query's language, so it
/// ORs one per `lexical_languages` row, falling back to `lexical_config()`
/// when there is none; a pinned surface stays on `lexical_config()`.
fn tsquery_sql(multilingual: bool, template: &'static str, text: &'static str) -> SqlText {
    let text = SqlText::new(text);
    let under = |config: &'static str| {
        SqlText::fill(
            template,
            &[("{config}", &SqlText::new(config)), ("{text}", &text)],
        )
    };
    let deployment = under("proxiima_core.lexical_config()");
    if !multilingual {
        return deployment;
    }
    SqlText::fill(
        "COALESCE(
                        (SELECT proxiima_core.tsquery_or_agg({each} ORDER BY l.config)
                           FROM proxiima_core.lexical_languages l),
                        {deployment}
                    )",
        &[
            ("{each}", &under("l.config")),
            ("{deployment}", &deployment),
        ],
    )
}

/// [`semantic_candidate_admission_sql_mode`] for the store's own vectors.
#[cfg(any(test, feature = "testkit"))]
fn semantic_candidate_admission_sql(
    spiices: &[SpiiceScan<'_>],
    req: &MemorySearchRequest,
) -> Result<SqlText, StorageError> {
    semantic_candidate_admission_sql_mode(spiices, req, false)
}

/// Admit both legs' hits (`$1`) in one MVCC snapshot, through the statement
/// every other search admits with, so authorization and request filters have one
/// author. `similar` says of each whether the vector leg may rank it: it is a
/// vector candidate (`$7`) of a participating projection and, when
/// `require_committed_generation` (a host vector index), its score's generation
/// is the committed one. A lexical hit stays when its score is not.
fn semantic_candidate_admission_sql_mode(
    spiices: &[SpiiceScan<'_>],
    req: &MemorySearchRequest,
    require_committed_generation: bool,
) -> Result<SqlText, StorageError> {
    let op = tag_operator(req.tag_match);
    let schema_bind_base = if req.tags.is_empty() {
        SEMANTIC_TAGS_BIND
    } else {
        SEMANTIC_SCHEMA_BIND_BASE
    };
    let mut projection_pred = SqlText::new("");
    for (index, spiice) in spiices.iter().enumerate() {
        let table = PgIdent::table(&spiice.head().projection_table)?;
        let mut tag_pred = SqlText::new("");
        if !req.tags.is_empty() {
            tag_pred
                .push(" AND p.tag ")
                .push(op)
                .push(" ")
                .push_param(SEMANTIC_TAGS_BIND)
                .push("::text[]");
        }
        let schema_bind = u16::try_from(usize::from(schema_bind_base.get()) + index)
            .ok()
            .and_then(NonZeroU16::new)
            .ok_or_else(|| StorageError::Internal("too many search spiices".into()))?;
        let mut schema_bind_sql = SqlText::new("");
        schema_bind_sql.push_param(schema_bind);
        if index > 0 {
            projection_pred.push(" OR ");
        }
        let mut probe = SqlText::new("EXISTS (SELECT 1 FROM ");
        probe
        .push_ident(&table)
        .push(" p
                          WHERE p.memory_id = base.t
                            AND (p.owner_id = ANY($2::uuid[])
                                 OR (NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                                     AND p.memory_id IN (SELECT memory_t FROM proxiima_core.goal_visible_memory_ids() WHERE owner_id=ANY($2::uuid[]))))
                            AND p.schema_id = ANY(")
        .push_text(&schema_bind_sql)
        .push("::text[])")
        .push_text(&tag_pred)
        .push(")");
        projection_pred.push_text(&probe);
    }
    if spiices.is_empty() {
        projection_pred.push("FALSE");
    }
    let mut sql = SqlText::new("SELECT base.*, base.t = ANY(");
    sql.push_param(SEMANTIC_CANDIDATES_BIND)
        .push("::uuid[]) AND (")
        .push_text(&projection_pred)
        .push(")");
    if require_committed_generation {
        let base = usize::from(schema_bind_base.get()) + spiices.len();
        let next_param = |offset: usize| {
            u16::try_from(base + offset)
                .ok()
                .and_then(NonZeroU16::new)
                .ok_or_else(|| StorageError::Internal("too many search parameters".into()))
        };
        let gen_bind = next_param(0)?;
        let model_bind = next_param(1)?;
        let dim_bind = next_param(2)?;
        sql.push(
            " AND EXISTS (
                  SELECT 1
                    FROM proxiima_core.embedding_heads eh
                    JOIN unnest(",
        )
        .push_param(SEMANTIC_CANDIDATES_BIND)
        .push("::uuid[], ")
        .push_param(gen_bind)
        .push(
            "::bigint[]) AS cg(entity_id, generation)
                      ON cg.entity_id = eh.entity_id
                     AND cg.generation = eh.vector_generation
                   WHERE eh.entity_id = base.t
                     AND eh.model_id = ",
        )
        .push_param(model_bind)
        .push(" AND eh.dim = ")
        .push_param(dim_bind)
        .push(" AND eh.vector_generation > 0)");
    }
    sql.push(" AS similar FROM (")
        .push_text(&request_admit_sql(req))
        .push(") base");
    Ok(sql)
}

// `Proxiima.Search.candidateStages`: rank only the participating projections.
// The same selection already accounts for requested kind, schema and exclusions.
fn vector_schemas<'a>(spiices: &[SpiiceScan<'a>]) -> impl Iterator<Item = &'a SchemaId> {
    spiices
        .iter()
        .flat_map(|scan| scan.schemas.iter().map(|p| &p.schema_id))
}

/// What the store's own index narrows its candidates by: every filter the
/// admission applies to `req`.
fn local_narrowing<'a>(req: &'a MemorySearchRequest, spiices: &[SpiiceScan<'a>]) -> Narrowing<'a> {
    Narrowing {
        schema_ids: vector_schemas(spiices).map(SchemaId::as_str).collect(),
        heads_only: matches!(req.supersession, SupersessionStatus::HeadsOnly),
        kind: match Searched::of(req.kind) {
            Searched::Memories => kind_literal(req.kind),
            Searched::Goals => Some(crate::vector_index::GOAL_KIND),
        },
        window: match req.time_basis {
            SearchTimeBasis::Created => {
                let (first, end) = stored_window(req.since, req.until);
                TimeWindow::Stored(first, end)
            }
            SearchTimeBasis::Observed => TimeWindow::Observed {
                stored_since: stored_since(req.since).map(since_floor),
                since: req.since,
                until: req.until,
            },
        },
        tags: (!req.tags.is_empty())
            .then_some((req.tags.as_slice(), matches!(req.tag_match, TagMatch::All))),
    }
}

enum SemanticCandidates<'a> {
    Local(Narrowing<'a>),
    Remote {
        index: &'a dyn proxiima_core::storage_ports::VectorIndex,
        routes: Vec<VectorCandidateFilter>,
    },
}

/// The requested owners the scope reads, and what reaches the caller from the
/// others through a Goal, in one statement: the memories a Goal shows, or the
/// Goals shared with the caller.
async fn remote_candidate_routes(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    spiices: &[SpiiceScan<'_>],
) -> Result<Vec<VectorCandidateFilter>, StorageError> {
    let selectors: Vec<_> = req.read_owners.iter().map(|id| id.into_inner()).collect();
    let mut sql = SqlText::new("SELECT ARRAY(SELECT owner_id FROM unnest(");
    let (kind, read_whole, shown) = match Searched::of(req.kind) {
        Searched::Memories => (
            req.kind
                .and_then(MemoryKind::of)
                .map_or(VectorCandidateKind::AnyMemory, VectorCandidateKind::Memory),
            "proxiima_core.search_owner_ids()",
            goal_visible_memories_sql(req.supersession),
        ),
        Searched::Goals => (
            VectorCandidateKind::Goal,
            "NULLIF(current_setting('app.read_goal', true), '')::uuid[]",
            shared_goals_sql(req.supersession),
        ),
    };
    sql.push(read_whole)
        .push(
            ") owner_id
                       WHERE owner_id=ANY($1::uuid[])),
                ARRAY(",
        )
        .push(shown)
        .push(")");
    let (owners, memories): (Vec<uuid::Uuid>, Vec<uuid::Uuid>) = sqlx::query_as(sql)
        .bind(&selectors)
        .fetch_one(connection)
        .await
        .map_err(map_err)?;
    let route = |owners, memories, supersession| VectorCandidateFilter {
        owners,
        memories,
        schema_ids: vector_schemas(spiices).cloned().collect(),
        kind,
        supersession,
    };
    let mut routes = Vec::new();
    if !owners.is_empty() {
        routes.push(route(
            owners.into_iter().map(OwnerId::new).collect(),
            Vec::new(),
            req.supersession,
        ));
    }
    if !memories.is_empty() {
        // A Goal can show an older head behind a private successor. These
        // exact IDs already passed the requested version selection in SQL.
        routes.push(route(
            Vec::new(),
            memories.into_iter().map(MemoryId::new).collect(),
            SupersessionStatus::IncludeSuperseded,
        ));
    }
    Ok(routes)
}

/// The memories of `$1`'s owners a Goal shows the caller, each series' head
/// or every version, asked only with a Goal subject.
fn goal_visible_memories_sql(supersession: SupersessionStatus) -> &'static str {
    match supersession {
        SupersessionStatus::HeadsOnly => {
            "SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()
              WHERE NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                AND owner_id=ANY($1::uuid[])"
        }
        SupersessionStatus::IncludeSuperseded => {
            "SELECT memory_t FROM proxiima_core.goal_visible_memory_ids()
              WHERE NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL
                AND owner_id=ANY($1::uuid[])"
        }
    }
}

/// The Goals shared with the caller of those of `$1`'s owners whose Goals they
/// do not read anyway, each series' head or every version, once however many
/// grants show it. Asked only with a Goal subject.
fn shared_goals_sql(supersession: SupersessionStatus) -> &'static str {
    match supersession {
        SupersessionStatus::HeadsOnly => {
            "SELECT DISTINCT h.t FROM proxiima_core.goal_grants_held() held
               JOIN proxiima_core.goal_head h ON h.handle = held.goal_handle
              WHERE held.reads_goal AND h.owner_id=ANY($1::uuid[])
                AND h.owner_id <> ALL(COALESCE(
                    NULLIF(current_setting('app.read_goal', true), '')::uuid[], '{}'))"
        }
        SupersessionStatus::IncludeSuperseded => {
            "SELECT DISTINCT g.t FROM proxiima_core.goal_grants_held() held
               JOIN proxiima_core.goal g ON g.handle = held.goal_handle
              WHERE held.reads_goal AND g.owner_id=ANY($1::uuid[])
                AND g.owner_id <> ALL(COALESCE(
                    NULLIF(current_setting('app.read_goal', true), '')::uuid[], '{}'))"
        }
    }
}

/// The owners an owner search may name: the scope's own, and with a Goal
/// subject those whose memories a Goal shows the caller.
const SEARCH_OWNERS_SQL: &str = "SELECT proxiima_core.search_owner_ids() || ARRAY(
    SELECT DISTINCT owner_id FROM proxiima_core.goal_visible_memory_ids()
     WHERE NULLIF(current_setting('app.goal_subject', true), '') IS NOT NULL)";

/// The candidates one round read, and how far down they reach.
struct CandidateRound {
    page: VectorCandidatePage,
    /// No candidate the round left out scores higher: the lowest score of a
    /// route that filled its window, the highest of them when several did.
    left_out: f32,
}

impl CandidateRound {
    fn left_out_of(candidates: &[VectorCandidate], window: u32) -> f32 {
        if candidates.len() < usize::try_from(window).unwrap_or(usize::MAX) {
            return f32::NEG_INFINITY;
        }
        candidates
            .iter()
            .map(|candidate| candidate.similarity_score)
            .fold(f32::INFINITY, f32::min)
    }
}

// Owner roles can stop below Perspective. Their index stream may therefore
// contain higher-kind rows that RLS will reject. Give exact Goal publications
// their own candidate budget so those rows cannot consume that route's window.
async fn remote_nearest(
    index: &dyn proxiima_core::storage_ports::VectorIndex,
    routes: &[VectorCandidateFilter],
    query: &proxiima_core::SpaceVector,
    window: u32,
) -> Result<CandidateRound, StorageError> {
    let mut candidates = BTreeMap::<uuid::Uuid, VectorCandidate>::new();
    let mut bound = CandidateBound::Complete;
    let mut left_out = f32::NEG_INFINITY;
    for route in routes {
        let page = index.nearest(route, query, window).await?;
        bound = bound.combine(page.bound);
        left_out = left_out.max(CandidateRound::left_out_of(&page.candidates, window));
        for candidate in page.candidates {
            if !proxiima_core::verbs::query::valid_search_score(candidate.similarity_score) {
                return Err(StorageError::Unavailable(
                    "vector index nearest answered a score outside 0..=1".into(),
                ));
            }
            candidates
                .entry(candidate.memory_id.into_inner())
                .and_modify(|prior| {
                    if candidate.generation > prior.generation
                        || (candidate.generation == prior.generation
                            && candidate.similarity_score > prior.similarity_score)
                    {
                        *prior = candidate;
                    }
                })
                .or_insert(candidate);
        }
    }
    Ok(CandidateRound {
        page: VectorCandidatePage::new(candidates.into_values().collect(), bound),
        left_out,
    })
}

/// A hybrid search's lexical leg and, given an embedding, its semantic leg.
/// The lexical error comes first, as when the legs ran in turn.
async fn scan_hybrid_legs_on_connection(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    spiices: &[SpiiceScan<'_>],
    limit: u32,
    vectors: &crate::vector_index::StoreVectors,
) -> Result<(HitBatch, Option<SemanticHits>), StorageError> {
    let overfetch = candidate_overfetch(req, limit, SEMANTIC_SCAN_CAP);
    let (query, index) = match (&req.semantic, vectors) {
        (Some(query), crate::vector_index::StoreVectors::Remote(index)) if !spiices.is_empty() => {
            (query, index.as_ref())
        }
        // The store's own index reads every round on the transaction, so
        // the legs run in turn.
        _ => {
            let lexical =
                scan_spiices_on_connection(&mut *connection, req, spiices, limit, true).await?;
            let semantic = match req.semantic {
                Some(_) => Some(
                    scan_embeddings_on_connection(
                        connection, req, spiices, overfetch, vectors, &lexical,
                    )
                    .await?,
                ),
                None => None,
            };
            return Ok((lexical, semantic));
        }
    };
    // A host index reads no store transaction, so it answers the first
    // round while the lexical statements run, on the one connection the
    // search holds. What that round needs from the store is read first; its
    // error, like the round's, waits for the lexical statements.
    let setup = host_round_setup(&mut *connection, req, spiices).await;
    let (lexical, (admission, routes, first_round)) = beside_lexical(
        scan_spiices_on_connection(&mut *connection, req, spiices, limit, true),
        async {
            let (admission, routes) = setup?;
            let first_round = remote_nearest(index, &routes, query, overfetch).await?;
            Ok((admission, routes, first_round))
        },
    )
    .await?;
    let leg = SemanticLeg::new(
        req,
        spiices,
        query,
        SemanticCandidates::Remote { index, routes },
        admission,
        overfetch,
        Some(first_round),
    );
    let semantic = leg.scan(connection, req, &lexical).await?;
    Ok((lexical, Some(semantic)))
}

/// Prepare the admission statement and both access routes once per search.
/// A savepoint lets the lexical statements run even if route lookup fails.
async fn host_round_setup(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    spiices: &[SpiiceScan<'_>],
) -> Result<(SqlText, Vec<VectorCandidateFilter>), StorageError> {
    let admission = semantic_candidate_admission_sql_mode(spiices, req, true)?;
    sqlx::raw_sql("SAVEPOINT proxiima_remote_filter")
        .execute(&mut *connection)
        .await
        .map_err(map_err)?;
    let routes = remote_candidate_routes(&mut *connection, req, spiices).await;
    let cleanup = if routes.is_ok() {
        "RELEASE SAVEPOINT proxiima_remote_filter"
    } else {
        "ROLLBACK TO SAVEPOINT proxiima_remote_filter; RELEASE SAVEPOINT proxiima_remote_filter"
    };
    sqlx::raw_sql(cleanup)
        .execute(&mut *connection)
        .await
        .map_err(map_err)?;
    Ok((admission, routes?))
}

/// The lexical leg's hits and what runs `beside` it meanwhile. The lexical
/// error comes first: it drops `beside` at once, while an error of `beside`
/// waits for the lexical statements to end, so none is left halfway on the
/// connection.
async fn beside_lexical<T>(
    lexical: impl Future<Output = Result<HitBatch, StorageError>>,
    beside: impl Future<Output = Result<T, StorageError>>,
) -> Result<(HitBatch, T), StorageError> {
    tokio::pin!(lexical, beside);
    tokio::select! {
        biased;
        hits = &mut lexical => {
            let hits = hits?;
            Ok((hits, beside.await?))
        }
        answer = &mut beside => {
            let hits = lexical.await?;
            Ok((hits, answer?))
        }
    }
}

async fn scan_embeddings_on_connection(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    spiices: &[SpiiceScan<'_>],
    overfetch: u32,
    vectors: &crate::vector_index::StoreVectors,
    lexical: &HitBatch,
) -> Result<SemanticHits, StorageError> {
    match SemanticLeg::open(connection, req, spiices, overfetch, vectors).await? {
        Some(leg) => leg.scan(connection, req, lexical).await,
        None => Ok(SemanticHits::empty()),
    }
}

/// The semantic leg of one search, opened on its transaction: where its
/// rounds read candidates, and the one statement each round admits them with.
struct SemanticLeg<'a> {
    query: &'a proxiima_core::SpaceVector,
    candidates: SemanticCandidates<'a>,
    admission: SqlText,
    owner_ids: Vec<uuid::Uuid>,
    schema_sets: Vec<Vec<&'a str>>,
    overfetch: u32,
    /// A host index's answer to the first round, read while the lexical leg
    /// ran.
    host_round: Option<CandidateRound>,
}

impl<'a> SemanticLeg<'a> {
    /// `None` when no spiice participates.
    async fn open(
        connection: &mut PgConnection,
        req: &'a MemorySearchRequest,
        spiices: &[SpiiceScan<'a>],
        overfetch: u32,
        vectors: &'a crate::vector_index::StoreVectors,
    ) -> Result<Option<Self>, StorageError> {
        let Some(query) = req.semantic.as_ref() else {
            return Err(StorageError::ConstraintViolation(
                "semantic search requires a query embedding".into(),
            ));
        };
        if spiices.is_empty() {
            return Ok(None);
        }
        let admission = semantic_candidate_admission_sql_mode(
            spiices,
            req,
            matches!(vectors, crate::vector_index::StoreVectors::Remote(_)),
        )?;
        let candidates = match vectors {
            crate::vector_index::StoreVectors::Local => {
                SemanticCandidates::Local(local_narrowing(req, spiices))
            }
            crate::vector_index::StoreVectors::Remote(index) => SemanticCandidates::Remote {
                index: index.as_ref(),
                routes: remote_candidate_routes(&mut *connection, req, spiices).await?,
            },
        };
        Ok(Some(Self::new(
            req, spiices, query, candidates, admission, overfetch, None,
        )))
    }

    fn new(
        req: &'a MemorySearchRequest,
        spiices: &[SpiiceScan<'a>],
        query: &'a proxiima_core::SpaceVector,
        candidates: SemanticCandidates<'a>,
        admission: SqlText,
        overfetch: u32,
        host_round: Option<CandidateRound>,
    ) -> Self {
        Self {
            query,
            candidates,
            admission,
            owner_ids: search_owner_ids(req),
            schema_sets: spiices.iter().map(SpiiceScan::schema_ids).collect(),
            overfetch,
            host_round,
        }
    }

    /// Read vector candidates until enough of them are admitted, and admit the
    /// `lexical` hits with them.
    async fn scan(
        mut self,
        connection: &mut PgConnection,
        req: &MemorySearchRequest,
        lexical: &HitBatch,
    ) -> Result<SemanticHits, StorageError> {
        let require_committed_generation =
            matches!(self.candidates, SemanticCandidates::Remote { .. });
        let mut window = self.overfetch;
        let mut purge_epochs = None;
        // Every candidate a round found, at the score of the latest round that
        // found it. Each round admits all of them in one statement and the leg
        // returns the last round's: one snapshot, which keeps a candidate a later
        // window leaves out.
        let mut discovered = BTreeMap::<uuid::Uuid, (f32, i64)>::new();
        let (hits, admitted, bound) = loop {
            // The route revisions are admitted before the first vector read
            // in this store, and after the remote index answered, so a purge
            // that committed before either fails the read, and one that comes
            // later waits on the shared route revision lock until it ends.
            let CandidateRound { page, left_out } = match &self.candidates {
                SemanticCandidates::Local(narrowing) => {
                    admit_search_route(connection, req, &mut purge_epochs).await?;
                    let page = crate::vector_index::local_nearest(
                        connection,
                        &req.read_owners,
                        self.query,
                        window,
                        narrowing,
                    )
                    .await?;
                    let left_out = CandidateRound::left_out_of(&page.candidates, window);
                    CandidateRound { page, left_out }
                }
                SemanticCandidates::Remote { index, routes } => {
                    // The read-ahead answered round one, at `self.overfetch`.
                    let round = match self.host_round.take() {
                        Some(round) => round,
                        None => remote_nearest(*index, routes, self.query, window).await?,
                    };
                    admit_search_route(connection, req, &mut purge_epochs).await?;
                    round
                }
            };
            let bound = page.bound;
            let candidates = page.candidates;
            let fetched = candidates.len();
            discovered.extend(candidates.into_iter().map(|candidate| {
                (
                    candidate.memory_id.into_inner(),
                    (candidate.similarity_score, candidate.generation),
                )
            }));
            let candidate_ids: Vec<uuid::Uuid> = discovered.keys().copied().collect();
            let candidate_generations: Vec<i64> = discovered
                .values()
                .map(|&(_, generation)| generation)
                .collect();
            let remote_generations = require_committed_generation
                .then_some((candidate_generations.as_slice(), self.query));
            let admitted = admit_semantic_candidates_on_connection(
                &mut *connection,
                &self.admission,
                req,
                &self.owner_ids,
                &self.schema_sets,
                lexical,
                &candidate_ids,
                remote_generations,
            )
            .await?;
            let hits = semantic_hits_for_admitted(&discovered, &admitted);
            let (usable, wanted) = if uses_hybrid_fusion(req) {
                (hits.len(), self.overfetch)
            } else {
                // Only a row past the cursor fills this page or says that
                // another follows, since a wider window may have found some
                // before it, and only one no left-out candidate can precede:
                // the next page's cursor passes that candidate for good.
                let past_cursor = |ranked| match req.after {
                    Some(SearchCursor::Relevance {
                        score_bits,
                        memory_id,
                        ..
                    }) => relevance_ranks_after(ranked, score_bits, memory_id),
                    _ => true,
                };
                let settled = hits.values().filter(|hit| {
                    let score = hit.similarity_score.unwrap_or_default();
                    score > left_out && past_cursor((score, hit.t))
                });
                (
                    settled.count(),
                    search_page_limit(req.limit, req.query.as_deref()).saturating_add(1),
                )
            };
            let Some(next) = next_candidate_window(window, fetched, usable, wanted) else {
                break (hits, admitted, bound);
            };
            window = next;
        };
        let batch = HitBatch {
            rows: hits.into_values().collect(),
            bound,
            recency_resume_before: None,
        };
        Ok(SemanticHits {
            batch,
            admitted: admitted.into_values().map(|hit| hit.row).collect(),
            purge_epochs: purge_epochs.unwrap_or_default(),
        })
    }
}

/// Admit the route revision of every Owner the read covers, once per read
/// ([`MemorySearchRequest::route_revisions`]), and keep each Owner's purge
/// epoch read under the same lock. An Owner the request names no revision
/// for is admitted as unrouted (`None`), which an Owner without a minimum
/// admits and a fenced Owner refuses: a caller cannot skip the check by
/// leaving an Owner out.
async fn admit_search_route(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    purge_epochs: &mut Option<Vec<(OwnerId, u64)>>,
) -> Result<(), StorageError> {
    if purge_epochs.is_none() {
        let revisions: Vec<(proxiima_core::OwnerId, Option<u64>)> = req
            .read_owners
            .iter()
            .map(|owner| {
                let revision = req
                    .route_revisions
                    .iter()
                    .find(|(routed, _)| routed == owner)
                    .and_then(|(_, revision)| *revision);
                (*owner, revision)
            })
            .collect();
        *purge_epochs = Some(
            crate::verbs::fact_embeddings::admit_read_routes_tx(&mut *connection, &revisions)
                .await?,
        );
    }
    Ok(())
}

fn semantic_hits_for_admitted(
    discovered: &BTreeMap<uuid::Uuid, (f32, i64)>,
    admitted: &BTreeMap<uuid::Uuid, SemanticAdmitRow>,
) -> BTreeMap<uuid::Uuid, Hit> {
    discovered
        .iter()
        .filter(|(t, _)| admitted.get(t).is_some_and(|hit| hit.similar))
        .map(|(&t, &(score, _))| {
            (
                t,
                Hit {
                    t,
                    lexical_score: None,
                    similarity_score: Some(score),
                },
            )
        })
        .collect()
}

/// The rows of `lexical` and `candidate_ids` that `sql`, the
/// [`semantic_candidate_admission_sql_mode`], admits, by `t`.
#[allow(clippy::too_many_arguments)]
async fn admit_semantic_candidates_on_connection(
    connection: &mut PgConnection,
    sql: &SqlText,
    req: &MemorySearchRequest,
    owner_ids: &[uuid::Uuid],
    schema_sets: &[Vec<&str>],
    lexical: &HitBatch,
    candidate_ids: &[uuid::Uuid],
    remote_generations: Option<(&[i64], &proxiima_core::SpaceVector)>,
) -> Result<BTreeMap<uuid::Uuid, SemanticAdmitRow>, StorageError> {
    let hit_ids: Vec<uuid::Uuid> = lexical
        .rows
        .iter()
        .map(|hit| hit.t)
        .chain(candidate_ids.iter().copied())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if hit_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut query = sqlx::query_as(sql.clone())
        .bind(hit_ids)
        .bind(owner_ids)
        .bind(kind_literal(req.kind))
        .bind(req.schema_id.as_ref().map(SchemaId::as_str))
        .bind(req.since)
        .bind(req.until)
        .bind(candidate_ids);
    if !req.tags.is_empty() {
        query = query.bind(&req.tags);
    }
    for schema_ids in schema_sets {
        query = query.bind(schema_ids);
    }
    if let Some((generations, semantic)) = remote_generations {
        query = query
            .bind(generations)
            .bind(semantic.space().model_id())
            .bind(crate::pgvector::Lane::of(semantic.space().dim()).width);
    }
    let rows: Vec<SemanticAdmitRow> = query.fetch_all(connection).await.map_err(map_err)?;
    Ok(rows.into_iter().map(|hit| (hit.row.t, hit)).collect())
}

/// Admit `hits` in one statement.
async fn admit_hits_on_connection(
    connection: &mut PgConnection,
    req: &MemorySearchRequest,
    hits: &BTreeMap<uuid::Uuid, Hit>,
) -> Result<Vec<MemorySearchResult>, StorageError> {
    if hits.is_empty() {
        return Ok(Vec::new());
    }
    let hit_ts: Vec<uuid::Uuid> = hits.keys().copied().collect();
    let sql = request_admit_sql(req);
    let rows: Vec<AdmitRow> = sqlx::query_as(sql)
        .bind(&hit_ts)
        .bind(search_owner_ids(req))
        .bind(kind_literal(req.kind))
        .bind(req.schema_id.as_ref().map(SchemaId::as_str))
        .bind(req.since)
        .bind(req.until)
        .fetch_all(&mut *connection)
        .await
        .map_err(map_err)?;
    Ok(admitted_results(req, hits, rows))
}

/// The results of the admitted `rows`. A row without a hit is a vector
/// candidate its leg may not rank and no word found.
fn admitted_results(
    req: &MemorySearchRequest,
    hits: &BTreeMap<uuid::Uuid, Hit>,
    rows: Vec<AdmitRow>,
) -> Vec<MemorySearchResult> {
    rows.into_iter()
        .filter_map(|row| admit_row_to_result(req, hits, row))
        .collect()
}

/// An admitted row's result, scored from its hit in `hits`, where both legs'
/// scores are merged.
fn admit_row_to_result(
    req: &MemorySearchRequest,
    hits: &BTreeMap<uuid::Uuid, Hit>,
    row: AdmitRow,
) -> Option<MemorySearchResult> {
    let hit = hits.get(&row.t)?;
    let score = match req.mode {
        SearchMode::Semantic => hit.similarity_score.unwrap_or_default(),
        // Hybrid with an embedding is fused after admission. Without
        // an embedding its effective ranking remains lexical.
        SearchMode::Lexical | SearchMode::Hybrid => hit.lexical_score.unwrap_or_default(),
    };
    Some(MemorySearchResult {
        memory_id: MemoryId::new(row.t),
        series: row.series,
        is_current: row.is_current,
        owner_id: OwnerId::new(row.owner_id),
        writer: proxiima_core::WriterAttribution {
            by: row.by,
            via: row.via,
        },
        kind: row.kind.map_or(EntityKind::Goal, EntityKind::from),
        schema_id: SchemaId::new(row.schema_id),
        created_at: row.created_at,
        occurred_at: row.occurred_at,
        snippet: String::new(),
        score,
        lexical_score: hit.lexical_score.unwrap_or_default(),
        similarity_score: hit.similarity_score.unwrap_or_default(),
    })
}

fn page_hits(
    req: &MemorySearchRequest,
    limit: u32,
    mut results: Vec<MemorySearchResult>,
    candidate_bound: CandidateBound,
    recency_resume_before: Option<(time::OffsetDateTime, MemoryId)>,
) -> MemorySearchPage {
    if !uses_hybrid_fusion(req)
        && let Some(floor) = req.min_score
    {
        results.retain(|result| result.score >= floor);
    }
    if let Some(after) = req.after {
        results.retain(|result| ranks_after_cursor(result, after, req));
    }
    match req.order {
        // `Proxiima.Query.conversationPageKeys`.
        _ if req.conversation.is_some() => {
            results.sort_by_key(|result| (result.occurred_at, result.memory_id.into_inner()));
        }
        SearchOrder::Relevance => results.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.memory_id.into_inner().cmp(&a.memory_id.into_inner()))
        }),
        SearchOrder::Recency => results.sort_by(|a, b| {
            recency_of(b, req)
                .cmp(&recency_of(a, req))
                .then_with(|| b.memory_id.into_inner().cmp(&a.memory_id.into_inner()))
        }),
    }
    let page_len = usize::try_from(limit).unwrap_or(usize::MAX);
    let had_recency_resume =
        recency_resume_before.is_some() && matches!(req.order, SearchOrder::Recency);
    let recency_resume_before = if let Some(resume) = recency_resume_before
        && matches!(req.order, SearchOrder::Recency)
    {
        results.retain(|result| {
            (recency_of(result, req), result.memory_id.into_inner())
                >= (resume.0, resume.1.into_inner())
        });
        if page_len > 0 && results.len() >= page_len {
            None
        } else {
            Some(resume)
        }
    } else {
        None
    };
    let has_more = results.len() > page_len || had_recency_resume;
    results.truncate(page_len);
    MemorySearchPage {
        results,
        has_more,
        candidate_bound,
        recency_resume_before,
        purge_epochs: Vec::new(),
    }
}

fn recency_of(result: &MemorySearchResult, req: &MemorySearchRequest) -> time::OffsetDateTime {
    req.time_basis.recency_at(result, req.query.is_some())
}

fn ranks_after_cursor(
    result: &MemorySearchResult,
    after: SearchCursor,
    req: &MemorySearchRequest,
) -> bool {
    match after {
        SearchCursor::Relevance {
            score_bits,
            memory_id,
            ..
        } => relevance_ranks_after(
            (result.score, result.memory_id.into_inner()),
            score_bits,
            memory_id,
        ),
        SearchCursor::Recency {
            recency_at,
            memory_id,
            ..
        } => {
            (recency_of(result, req), result.memory_id.into_inner())
                < (recency_at, memory_id.into_inner())
        }
    }
}

/// Whether a row of this score and id follows the relevance cursor's row.
/// `Proxiima.Search.relevanceCursorKeys`.
fn relevance_ranks_after(
    (score, t): (f32, uuid::Uuid),
    score_bits: u32,
    memory_id: MemoryId,
) -> bool {
    score
        .total_cmp(&f32::from_bits(score_bits))
        .then_with(|| t.cmp(&memory_id.into_inner()))
        .is_lt()
}

/// The ranked arm, for the plan pins.
///
/// It takes the spiice's participating schemas rather than one projection,
/// because that is what one statement serves.
///
/// # Errors
///
/// Propagates the builder's, including a schema whose declaration is
/// missing a band the renderer resolves by name.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub fn ranked_projection_sql_for_tests(
    schemas: &[&MemorySearchProjection],
    req: &MemorySearchRequest,
    rescue: bool,
) -> Result<SqlText, StorageError> {
    ranked_projection_sql(
        &SpiiceScan::new(schemas.to_vec())
            .ok_or_else(|| StorageError::Internal("no render bands on head".into()))?,
        req,
        rescue,
    )
}

/// The substring arm, for the plan pins.
///
/// # Errors
///
/// Propagates the builder's.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub fn substring_sql_for_tests(
    schemas: &[&MemorySearchProjection],
    req: &MemorySearchRequest,
) -> Result<SqlText, StorageError> {
    let bands = schemas
        .first()
        .and_then(|projection| projection.render_bands)
        .ok_or_else(|| StorageError::Internal("fixture declares no render bands".into()))?;
    substring_sql(schemas, bands, req)
}

/// The substring candidate statement the migrated `search_substring_candidates`
/// function runs, for the plan pins. It binds the function's parameters in
/// order, all but `recency`, which picks the ordering.
///
/// # Errors
///
/// Propagates the builder's; refuses projections that declare no substring leg.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub fn substring_candidate_sql_for_tests(
    projections: &[MemorySearchProjection],
    recency: bool,
) -> Result<SqlText, StorageError> {
    projection_substring_candidates(projections)?
        .map(|candidates| {
            SubstringCandidates::statement(candidates.legs.iter(), candidate_order_of(recency))
        })
        .ok_or_else(|| StorageError::Internal("no substring leg in the projections".into()))
}

/// Global-sort reference for the lexical function: the rows, order and
/// scores its per-pair windows and staged execution must preserve. It binds the
/// function's parameters in order, all but `recency`, which picks the
/// ordering.
///
/// # Errors
///
/// Propagates the builder's; refuses projections that declare no ranked arm.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub fn ranked_candidate_sql_for_tests(
    projections: &[MemorySearchProjection],
    recency: bool,
) -> Result<SqlText, StorageError> {
    let spiice = core_band_scan(projections)
        .ok_or_else(|| StorageError::Internal("no ranked arm in the projections".into()))?;
    let parts = candidate_parts(&spiice, QuerySide::Analyzed, RankedRows::Both)?;
    let admit = candidate_authorization(spiice.searched(), "p.memory_id", &SqlText::new(""));
    let every_match = if recency {
        let mut unweighed = parts.with(&[]);
        unweighed.push_text(&parts.matches(RankedParts::SCOPE, &admit));
        unweighed
    } else {
        parts.body(&admit).body
    };
    Ok(RankedCandidates::first_rows(
        every_match,
        candidate_order_of(recency),
    ))
}

/// The stages of the migrated `search_lexical_candidates` function, for the
/// plan pins: the exact and the rescue stage in relevance order, and the
/// statement over both in recency order. They bind the function's
/// parameters in order, except that `$1` is the analyzed query, and they add
/// `$15`, the exact tsquery, `$16`, the rescue tsquery, and `$17`, that of each
/// of its words.
///
/// # Errors
///
/// Propagates the builder's; refuses projections that declare no ranked arm
/// or whose bands overlap, which run the single pass.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub fn staged_candidate_sql_for_tests(
    projections: &[MemorySearchProjection],
) -> Result<[SqlText; 3], StorageError> {
    match projection_ranked_candidates(projections)? {
        Some(LexicalCandidates::Staged(stages)) => Ok([
            stages.exact.full().statement(SearchOrder::Relevance),
            stages.rescue.full().statement(SearchOrder::Relevance),
            stages.merged.full().statement(SearchOrder::Recency),
        ]),
        Some(LexicalCandidates::SinglePass(_)) => Err(StorageError::Internal(
            "the projections' bands overlap; their function runs the single pass".into(),
        )),
        None => Err(StorageError::Internal(
            "no ranked arm in the projections".into(),
        )),
    }
}

/// The probes of the migrated `search_lexical_candidates` function's stages,
/// for the plan pins: the exact stage's in relevance and in recency order,
/// the rescue stage's in relevance order, and the recency statement's. They
/// bind what [`staged_candidate_sql_for_tests`]'s statements bind.
///
/// # Errors
///
/// As [`staged_candidate_sql_for_tests`].
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub fn staged_probe_sql_for_tests(
    projections: &[MemorySearchProjection],
) -> Result<[SqlText; 4], StorageError> {
    match projection_ranked_candidates(projections)? {
        Some(LexicalCandidates::Staged(stages)) => Ok([
            stages.exact.probe(SearchOrder::Relevance),
            stages.exact.probe(SearchOrder::Recency),
            stages.rescue.probe(SearchOrder::Relevance),
            stages.merged.probe(SearchOrder::Recency),
        ]),
        Some(LexicalCandidates::SinglePass(_)) => Err(StorageError::Internal(
            "the projections' bands overlap; their function runs the single pass".into(),
        )),
        None => Err(StorageError::Internal(
            "no ranked arm in the projections".into(),
        )),
    }
}

/// The store's RLS admission query for vector-port candidates.
///
/// # Errors
/// Refuses invalid projection identifiers.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
pub fn semantic_candidate_admission_sql_for_tests(
    req: &MemorySearchRequest,
    projections: &[MemorySearchProjection],
) -> Result<SqlText, StorageError> {
    semantic_candidate_admission_sql(&core_search_spiices(req, projections), req)
}

#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn search_admit_sql_for_tests(heads_only: bool) -> SqlText {
    search_admit_sql(Searched::Memories, heads_only, SearchTimeBasis::Created)
}

/// The page of a conversation that resumes after a turn, binding `$1` the
/// owners, `$2` the schemas, `$3` the conversation, then `$4` and `$5` the
/// turn's occurrence and admission.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn conversation_listing_sql_for_tests() -> SqlText {
    let conversation = ConversationListing {
        conversation_id: String::new(),
        from: ConversationFrom::After(proxiima_core::verbs::query::ConversationPosition {
            occurred_at: time::OffsetDateTime::UNIX_EPOCH,
            memory_id: MemoryId::new(uuid::Uuid::nil()),
        }),
    };
    ListingNarrowing {
        kind: kind_literal(Some(EntityKind::Fact)),
        since: None,
        until: None,
        time_basis: SearchTimeBasis::Observed,
        fact_schemas: 1,
        before: None,
        tag_specs: Vec::new(),
        tags: &[],
        tag_match: TagMatch::default(),
        conversation: Some(&conversation),
    }
    .statement(true, 0, 21)
}

/// The listing of a reader's Fact heads on the observation clock, newest
/// first, binding `$1` the owners and `$2` two Fact schemas, and with `windowed`
/// its time window: `$3` and `$4`, the ids stored in it, then `$5` and `$6`,
/// its ends.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn observed_listing_sql_for_tests(windowed: bool) -> SqlText {
    let end = windowed.then_some(time::OffsetDateTime::UNIX_EPOCH);
    ListingNarrowing {
        kind: Some("fact"),
        since: end,
        until: end,
        time_basis: SearchTimeBasis::Observed,
        fact_schemas: 2,
        before: None,
        tag_specs: Vec::new(),
        tags: &[],
        tag_match: TagMatch::default(),
        conversation: None,
    }
    .statement(true, 0, 9)
}

/// The remote vector filter's Goal-visible memories, binding `$1`, the owners.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn goal_visible_memories_sql_for_tests(supersession: SupersessionStatus) -> SqlText {
    SqlText::new(goal_visible_memories_sql(supersession))
}

/// The statement that narrows an owner search's named owners.
#[cfg(any(test, feature = "testkit"))]
#[doc(hidden)]
#[must_use]
pub fn search_owners_sql_for_tests() -> SqlText {
    SqlText::new(SEARCH_OWNERS_SQL)
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
