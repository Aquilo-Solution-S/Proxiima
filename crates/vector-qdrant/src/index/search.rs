//! The search: the graph's shortlist read on to the window's cutoff, each
//! memory it admits scored exactly, then the memories that score zero, as
//! the [index](super) describes it.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;

use prost::Message;
use proxiima_core::storage_ports::{
    CandidateBound, VectorCandidate, VectorCandidateFilter, VectorCandidateKind,
    VectorCandidatePage,
};
use proxiima_core::verbs::query::SupersessionStatus;
use proxiima_core::{EmbeddingSpace, MemoryId, SpaceVector, StorageError};
use qdrant_client::qdrant::with_vectors_selector::SelectorOptions;
use qdrant_client::qdrant::{
    Condition, Filter, GetPointsBuilder, PayloadIncludeSelector, QuantizationSearchParamsBuilder,
    QueryPointGroupsBuilder, SearchParamsBuilder, VectorsSelector,
};
use uuid::Uuid;

use super::{
    CHUNK_OVERHEAD_BYTES, MAX_FILTER_BYTES, MAX_IDS_PER_FILTER, MAX_NEAREST_WINDOW,
    MAX_REPLY_BYTES, MAX_RESCORES, MAX_TIE_GROUPS, MAX_UPSERT_COMPONENTS, MAX_ZERO_BAND_SCANNED,
    OVERSAMPLING, QdrantVectorIndex, SCROLL_PAGE, entity_in, is_kind, point, within_budget,
};
use crate::cosine::{cosine, normalize_for_cosine};
use crate::error::{is_not_found, unavailable};
use crate::layout::{
    CHUNK_KIND, CHUNK_VECTOR, ENTITY_ID, IS_HEAD, IS_MEMORY, MEMORY_KIND, METADATA_SYNC_PENDING,
    OWNER_ID, PRESENT, PUBLISHED, RAW_VECTOR, SCHEMA_ID, STATE_KIND, Stamp, chunk_point_id,
    memory_kind_text,
};
use crate::replies::{self, Committed, Eligible, Hit, Publication, Shortlisted, corrupt};

impl QdrantVectorIndex {
    /// Up to `limit` memories outside `excluded` whose best published chunk
    /// on the graph's quantized shortlist scores above zero, by that chunk;
    /// `None` when the space has no collection. The shortlist is
    /// approximate: a memory's stronger chunk may miss it while its weaker
    /// one made it, which [`Self::admit`] scores every chunk for, and a
    /// memory the graph does not reach misses it altogether. Qdrant may
    /// answer fewer groups than `limit` while more remain, as where its
    /// grouping runs out of rounds, so only an empty answer says none is
    /// left. No payload is asked for: the key's state names what ranks.
    pub(super) async fn groups(
        &self,
        search: &Search<'_>,
        excluded: &BTreeSet<Uuid>,
        limit: u64,
    ) -> Result<Option<Vec<Shortlisted>>, StorageError> {
        let mut filter = search.chunks.clone();
        let ids: Vec<Uuid> = excluded.iter().copied().collect();
        filter
            .must_not
            .extend(ids.chunks(MAX_IDS_PER_FILTER).map(entity_in));
        let request = QueryPointGroupsBuilder::new(&search.collection, ENTITY_ID)
            .query(search.query.clone())
            .using(CHUNK_VECTOR)
            .filter(filter)
            // Strictly above: every positive cosine, a subnormal one too.
            .score_threshold(0.0_f32)
            .group_size(1_u64)
            .limit(limit)
            .params(
                SearchParamsBuilder::default()
                    .hnsw_ef(self.hnsw_ef)
                    .quantization(
                        QuantizationSearchParamsBuilder::default()
                            .rescore(true)
                            .oversampling(OVERSAMPLING),
                    ),
            )
            .with_payload(false)
            .build();
        // The search's own filter fits half a request; the rest is the
        // memories it has read, and more than fit cannot be ordered.
        within_budget(&request).map_err(|_| {
            StorageError::Unavailable(
                "qdrant nearest: more memories tie at the window's cutoff than one search ranks"
                    .into(),
            )
        })?;
        match self.points.query_groups(request).await {
            Ok(response) => replies::shortlist(response, limit, excluded).map(Some),
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(unavailable("nearest", &error)),
        }
    }

    /// The best score of each key's chunks of the committed publication
    /// given, the [`cosine`] of the query and each chunk's components as
    /// they were put, summed in `f64` as the reference sums them; a key is
    /// scored only once every chunk of that publication was read, and left
    /// out where some or all were not. `None` when the space has no
    /// collection. The chunks are read with those components and the
    /// payload fields a chunk is parsed by, as many per page as fit
    /// [`MAX_REPLY_BYTES`]: a page may come after another writer dropped the
    /// chunks a key had left, so a key that was read short is never scored
    /// by the chunks read.
    async fn committed_scores(
        &self,
        search: &Search<'_>,
        keys: &[(Uuid, Committed)],
    ) -> Result<Option<HashMap<Uuid, f32>>, StorageError> {
        let width = search.space.dim().width();
        let max_chunks = MAX_UPSERT_COMPONENTS / width;
        let page = (MAX_REPLY_BYTES / (width * size_of::<f32>() + CHUNK_OVERHEAD_BYTES)).max(1);
        let publications = keys
            .iter()
            .map(|&(entity, committed)| {
                if committed.chunks.get() as usize > max_chunks {
                    return Err(corrupt("search chunk count"));
                }
                let generation =
                    Stamp::new(committed.publication.generation, "committed generation")?;
                Ok((entity, generation, committed.publication, committed.chunks))
            })
            .collect::<Result<Vec<_>, StorageError>>()?;
        let mut chunks =
            publications
                .iter()
                .flat_map(|&(entity, generation, publication, count)| {
                    (0..count.get()).map(move |ordinal| {
                        let id = chunk_point_id(
                            entity,
                            generation,
                            publication.attempt,
                            ordinal as usize,
                        );
                        (id, (entity, publication))
                    })
                });
        // Each key's best score and how many of its chunks were read. Looking
        // up each chunk by its deterministic point id avoids scanning an
        // attempt index and ensures distinct entities sharing a batch attempt
        // never cross-match stale chunks.
        let mut read: HashMap<Uuid, (f32, u32)> = HashMap::with_capacity(keys.len());
        let mut batch: HashMap<Uuid, (Uuid, Publication)> = HashMap::with_capacity(page);
        loop {
            batch.clear();
            batch.extend(chunks.by_ref().take(page));
            if batch.is_empty() {
                break;
            }
            let request = GetPointsBuilder::new(
                &search.collection,
                batch.keys().copied().map(point).collect::<Vec<_>>(),
            )
            .with_payload(PayloadIncludeSelector::new(
                replies::CHUNK_FIELDS.map(String::from),
            ))
            .with_vectors(SelectorOptions::Include(VectorsSelector {
                names: vec![RAW_VECTOR.to_owned()],
            }))
            .build();
            within_budget(&request)?;
            let response = match self.points.get(request).await {
                Ok(response) => response,
                Err(error) if is_not_found(&error) => return Ok(None),
                Err(error) => return Err(unavailable("nearest", &error)),
            };
            for point in &response.result {
                let id = replies::point_uuid(point.id.as_ref())
                    .ok_or_else(|| corrupt("search chunk"))?;
                let Some((expected_entity, expected_pub)) = batch.remove(&id) else {
                    return Err(corrupt("search chunk"));
                };
                let (entity, publication, vector) = replies::chunk_vector(point, width)?;
                if entity != expected_entity || publication != expected_pub {
                    return Err(corrupt("search chunk"));
                }
                let score = cosine(search.exact, &vector);
                let (best, count) = read.entry(entity).or_insert((score, 0));
                *best = best.max(score);
                *count += 1;
            }
        }
        let complete: HashMap<Uuid, u32> = keys
            .iter()
            .map(|(entity, committed)| (*entity, committed.chunks.get()))
            .collect();
        Ok(Some(
            read.into_iter()
                .filter(|(entity, (_, count))| complete.get(entity) == Some(count))
                .map(|(entity, (best, _))| (entity, best))
                .collect(),
        ))
    }

    /// Each of `keys` the search still ranks, scored exactly by its
    /// committed publication; `None` when the space has no collection. A
    /// key whose publication was read short of its chunks, some or all,
    /// changed under the search: it is read again and scored by the
    /// publication it now holds, or left out where the search no longer
    /// admits it. A key still committed at the publication read short, or
    /// one whose publication keeps changing, fails the search: a score by
    /// the chunks that were read, or of zero, would be a guess.
    async fn exact_hits(
        &self,
        search: &Search<'_>,
        mut keys: Vec<(Uuid, Committed)>,
    ) -> Result<Option<HashMap<Uuid, Hit>>, StorageError> {
        let mut hits = HashMap::with_capacity(keys.len());
        for _ in 0..=MAX_RESCORES {
            let Some(scores) = self.committed_scores(search, &keys).await? else {
                return Ok(None);
            };
            let mut missing = Vec::new();
            for (entity, committed) in keys {
                match scores.get(&entity) {
                    Some(&score) => {
                        hits.insert(
                            entity,
                            Hit {
                                entity,
                                score,
                                publication: committed.publication,
                                graph_score: None,
                            },
                        );
                    }
                    None => missing.push((entity, committed)),
                }
            }
            let states = self
                .states(
                    &search.collection,
                    "nearest",
                    missing.iter().map(|(entity, _)| *entity),
                )
                .await?;
            keys = Vec::new();
            for (entity, scored) in missing {
                let Some(state) = states.get(&entity) else {
                    continue;
                };
                match replies::rankable(entity, state, search.space, &search.eligible)? {
                    None => {}
                    Some(committed) if committed == scored => {
                        return Err(StorageError::Unavailable(
                            "qdrant committed publication is missing its chunks".into(),
                        ));
                    }
                    Some(committed) => keys.push((entity, committed)),
                }
            }
            if keys.is_empty() {
                return Ok(Some(hits));
            }
        }
        Err(StorageError::Unavailable(
            "qdrant nearest: a memory's publication kept changing as it was scored".into(),
        ))
    }

    /// The keys the search admits whose state is marked unsynced, each with
    /// its committed publication; `None` when the space has no collection.
    async fn unsynced(
        &self,
        search: &Search<'_>,
    ) -> Result<Option<Vec<(Uuid, Committed)>>, StorageError> {
        let mut filter = search.states.clone();
        filter
            .must
            .push(Condition::matches(METADATA_SYNC_PENDING, true));
        let mut found = Vec::new();
        let mut offset = None;
        loop {
            let Some((points, next)) = self
                .scroll(
                    &search.collection,
                    &filter,
                    SCROLL_PAGE,
                    offset,
                    false,
                    "nearest",
                )
                .await?
            else {
                return Ok(None);
            };
            for point in &points {
                let Some((entity, state, committed)) =
                    replies::listed(point, search.space, &search.eligible)?
                else {
                    continue;
                };
                if !state.unsynced {
                    return Err(corrupt("search state"));
                }
                found.push((entity, committed));
            }
            if found.len() as u64 > MAX_TIE_GROUPS {
                return Err(StorageError::Unavailable(
                    "qdrant nearest: more owner or head updates are unfinished than one search reads"
                        .into(),
                ));
            }
            match next {
                Some(next) => offset = Some(next),
                None => return Ok(Some(found)),
            }
        }
    }

    /// Of `page`, the memories the search may rank, each scored by every
    /// chunk of its committed publication as [`Self::exact_hits`] scores it,
    /// whatever chunk put it on the page: the shortlist may have held a
    /// weaker chunk of it, or another publication's, or one dropped since.
    /// Each keeps the score the page shortlisted it at. One read of the
    /// chunks' vectors per page, as few as fit a reply; `None` when the
    /// space has no collection.
    pub(super) async fn admit(
        &self,
        search: &Search<'_>,
        page: &[Shortlisted],
    ) -> Result<Option<Vec<Hit>>, StorageError> {
        let states = self
            .states(
                &search.collection,
                "nearest",
                page.iter().map(|shortlisted| shortlisted.entity),
            )
            .await?;
        let admitted = replies::admitted(page, &states, search.space, &search.eligible)?;
        let Some(mut hits) = self.exact_hits(search, admitted).await? else {
            return Ok(None);
        };
        for shortlisted in page {
            if let Some(hit) = hits.get_mut(&shortlisted.entity) {
                hit.graph_score = Some(shortlisted.score);
            }
        }
        Ok(Some(hits.into_values().collect()))
    }

    /// The memories read that score above zero, ranked, at most `window` of
    /// them; whether more may score above zero; `None` when the space has no
    /// collection. Unsynced keys are scored apart and left out of the chunk
    /// search. The chunk search reads the graph's shortlist on, each page
    /// without the memories already read and past every short page, until a
    /// page comes back empty or `window` memories read outscore the weakest
    /// shortlisted score of a full page, exactly and as shortlisted, tied
    /// ones read on so the id order decides among them as it does for the
    /// reference. Each memory read is
    /// scored exactly, but the shortlist is approximate: a memory the graph
    /// does not reach is not read here, and may outscore the window.
    async fn positive_band(
        &self,
        search: &Search<'_>,
    ) -> Result<Option<(Vec<Hit>, bool)>, StorageError> {
        let Some(unsynced) = self.unsynced(search).await? else {
            return Ok(None);
        };
        let mut excluded: BTreeSet<Uuid> = unsynced.iter().map(|(entity, _)| *entity).collect();
        let Some(scored) = self.exact_hits(search, unsynced).await? else {
            return Ok(None);
        };
        let mut positives: Vec<Hit> = scored.into_values().filter(|hit| hit.score > 0.0).collect();
        let mut limit = search.window as u64 + 1;
        let mut fetched = 0;
        loop {
            let Some(page) = self.groups(search, &excluded, limit).await? else {
                return Ok(None);
            };
            // The graph reaches no memory left unread.
            let Some(fill) = PageFill::of(&page, limit) else {
                rank(&mut positives);
                let more = positives.len() > search.window;
                positives.truncate(search.window);
                return Ok(Some((positives, more)));
            };
            fetched += page.len() as u64;
            excluded.extend(page.iter().map(|hit| hit.entity));
            let Some(resolved) = self.admit(search, &page).await? else {
                return Ok(None);
            };
            positives.extend(resolved.into_iter().filter(|hit| hit.score > 0.0));
            rank(&mut positives);
            let Some(wider) = next_band(&positives, search.window, fill, limit, fetched)? else {
                // The window is settled; memories may be left unread.
                positives.truncate(search.window);
                return Ok(Some((positives, true)));
            };
            limit = wider;
        }
    }

    /// The `needed` largest memory ids among the memories the search admits
    /// outside `ranked` that score zero, each with its generation, largest
    /// first, and whether more remained; `None` when the space has no
    /// collection. A memory the positive band did not read may score above
    /// zero all the same, as one whose owner or head changed after that
    /// band was read: every memory is scored by its committed chunks as
    /// [`Self::exact_hits`] scores it, a zero query's too, so one whose
    /// chunks are missing fails the search here as it does there, and the
    /// best `window` above zero are answered apart with their scores. The band
    /// reads at most [`MAX_ZERO_BAND_SCANNED`] states, and all of it, every
    /// request included, ends within the index's timeout: past either it
    /// fails. `pause` runs before each page is scored: a test changes a key
    /// there.
    async fn zero_band<F, Fut>(
        &self,
        search: &Search<'_>,
        ranked: &HashSet<Uuid>,
        needed: usize,
        pause: &mut F,
    ) -> Result<Option<ZeroBand>, StorageError>
    where
        F: FnMut(Pause) -> Fut,
        Fut: Future<Output = ()>,
    {
        // The configuration holds the timeout to an hour, so the deadline
        // is always a time.
        let deadline = tokio::time::Instant::now() + self.timeout;
        tokio::time::timeout_at(
            deadline,
            self.zero_band_pages(search, ranked, needed, pause),
        )
        .await
        .unwrap_or_else(|_| Err(ZeroBand::over_budget()))
    }

    /// The pages of [`Self::zero_band`], without its deadline.
    async fn zero_band_pages<F, Fut>(
        &self,
        search: &Search<'_>,
        ranked: &HashSet<Uuid>,
        needed: usize,
        pause: &mut F,
    ) -> Result<Option<ZeroBand>, StorageError>
    where
        F: FnMut(Pause) -> Fut,
        Fut: Future<Output = ()>,
    {
        let mut band = ZeroBand::new(needed, search.window);
        let mut offset = None;
        loop {
            let Some((points, next)) = self
                .scroll(
                    &search.collection,
                    &search.states,
                    SCROLL_PAGE,
                    offset,
                    false,
                    "nearest",
                )
                .await?
            else {
                return Ok(None);
            };
            band.read(points.len())?;
            let mut unscored = Vec::with_capacity(points.len());
            for point in &points {
                let Some((entity, _, committed)) =
                    replies::listed(point, search.space, &search.eligible)?
                else {
                    continue;
                };
                if !ranked.contains(&entity) {
                    unscored.push((entity, committed));
                }
            }
            pause(Pause::Rescore).await;
            let order: Vec<Uuid> = unscored.iter().map(|(entity, _)| *entity).collect();
            let Some(mut hits) = self.exact_hits(search, unscored).await? else {
                return Ok(None);
            };
            // In id order, as the page came: the zero band keeps the largest
            // ids.
            for entity in order {
                if let Some(hit) = hits.remove(&entity) {
                    band.push(hit);
                }
            }
            match next {
                Some(next) => offset = Some(next),
                None => return Ok(Some(band)),
            }
        }
    }

    /// Rank the memories `filter` admits for `query`, running `pause` at
    /// each [`Pause`]: a test changes a key there.
    pub(super) async fn nearest_with<F, Fut>(
        &self,
        filter: &VectorCandidateFilter,
        query: &SpaceVector,
        window: u32,
        mut pause: F,
    ) -> Result<VectorCandidatePage, StorageError>
    where
        F: FnMut(Pause) -> Fut,
        Fut: Future<Output = ()>,
    {
        if window > MAX_NEAREST_WINDOW {
            return Err(StorageError::ConstraintViolation(format!(
                "a semantic window is at most {MAX_NEAREST_WINDOW}"
            )));
        }
        if query.values().iter().any(|value| !value.is_finite()) {
            return Err(StorageError::ConstraintViolation(
                "a semantic query must contain finite values".into(),
            ));
        }
        let complete = || VectorCandidatePage::new(Vec::new(), CandidateBound::Complete);
        if window == 0 || (filter.owners.is_empty() && filter.memories.is_empty()) {
            return Ok(complete());
        }
        let search = Search {
            collection: self.collection(query.space()),
            space: query.space(),
            eligible: Eligible::new(filter),
            chunks: candidate_filter(filter, CHUNK_KIND),
            states: candidate_filter(filter, STATE_KIND),
            query: normalize_for_cosine(query.values()),
            exact: query.values(),
            window: window as usize,
        };
        if search.chunks.encoded_len().max(search.states.encoded_len()) > MAX_FILTER_BYTES {
            return Err(StorageError::ConstraintViolation(format!(
                "a semantic filter is at most {MAX_FILTER_BYTES} bytes for the Qdrant index"
            )));
        }
        // Read as a write reads it: an alias under the space's name would
        // rank another collection's memories, and a shard another peer holds
        // would be left out.
        if self
            .inspect(&search.collection, search.space.dim())
            .await?
            .is_none()
        {
            return Ok(complete());
        }
        // A zero query scores zero against every chunk.
        let (mut positive, mut more_positive) = if search.is_zero() {
            (Vec::new(), false)
        } else {
            match self.positive_band(&search).await? {
                Some(band) => band,
                None => return Ok(complete()),
            }
        };
        pause(Pause::Bands).await;
        let needed = search.window - positive.len();
        let (zero, more_zero) = if needed == 0 {
            (Vec::new(), false)
        } else {
            let scored = positive.iter().map(|hit| hit.entity).collect();
            let Some(band) = self.zero_band(&search, &scored, needed, &mut pause).await? else {
                return Ok(complete());
            };
            more_positive |= band.more_late;
            if !band.late.is_empty() {
                positive.extend(band.late);
                rank(&mut positive);
                more_positive |= positive.len() > search.window;
                positive.truncate(search.window);
            }
            (band.zero.into_iter().rev().collect::<Vec<_>>(), band.more)
        };
        Ok(candidate_page(
            &positive,
            &zero,
            search.window,
            more_positive || more_zero,
        ))
    }
}

/// One `nearest` call: where it searches, what it may rank and for what.
pub(super) struct Search<'s> {
    pub(super) collection: String,
    pub(super) space: &'s EmbeddingSpace,
    pub(super) eligible: Eligible,
    /// The chunk points that may rank a memory.
    pub(super) chunks: Filter,
    /// The state points of the memories that may be ranked.
    pub(super) states: Filter,
    /// The query, scaled to unit length, as the graph searches it.
    pub(super) query: Vec<f32>,
    /// The query as it was given, as every memory is scored against it.
    pub(super) exact: &'s [f32],
    pub(super) window: usize,
}

impl Search<'_> {
    /// Whether the query is zero, which scores zero against every chunk.
    fn is_zero(&self) -> bool {
        self.query.iter().all(|value| *value == 0.0)
    }
}

/// The points of a search where a test changes a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pause {
    /// Once the positive band is read, before the zero band is.
    Bands,
    /// Each time the zero band read a page of states, before it scores it.
    Rescore,
}

/// What a search's zero band read, held to its work budget.
#[derive(Debug)]
pub(super) struct ZeroBand {
    /// The largest ids of the memories scoring zero, ascending, each with
    /// its generation.
    pub(super) zero: VecDeque<(Uuid, i64)>,
    needed: usize,
    /// Whether more memories scored zero.
    pub(super) more: bool,
    /// The best memories the positive band did not read that score above
    /// zero: at most `2 * window`, ranked down to `window` as they come.
    pub(super) late: Vec<Hit>,
    window: usize,
    /// Whether more memories than `late` holds scored above zero.
    pub(super) more_late: bool,
    /// State points read so far.
    scanned: usize,
}

impl ZeroBand {
    pub(super) fn new(needed: usize, window: usize) -> Self {
        Self {
            zero: VecDeque::with_capacity(needed + 1),
            needed,
            more: false,
            late: Vec::new(),
            window,
            more_late: false,
            scanned: 0,
        }
    }

    /// Count `points` more state points read: past
    /// [`MAX_ZERO_BAND_SCANNED`] of them the search fails.
    pub(super) fn read(&mut self, points: usize) -> Result<(), StorageError> {
        self.scanned += points;
        if self.scanned > MAX_ZERO_BAND_SCANNED {
            return Err(Self::over_budget());
        }
        Ok(())
    }

    /// The failure of a band past its reads or its deadline.
    fn over_budget() -> StorageError {
        StorageError::Unavailable("qdrant zero-band fallback exceeded work budget".into())
    }

    /// Take the next memory in id order: one above zero among the late
    /// ones, any other at zero.
    pub(super) fn push(&mut self, hit: Hit) {
        if hit.score > 0.0 {
            self.late.push(hit);
            if self.late.len() >= 2 * self.window.max(1) {
                rank(&mut self.late);
                self.late.truncate(self.window);
                self.more_late = true;
            }
        } else {
            self.zero
                .push_back((hit.entity, hit.publication.generation));
            if self.zero.len() > self.needed {
                self.zero.pop_front();
                self.more = true;
            }
        }
    }
}

/// A cosine as a candidate's score: in `0..=1`.
fn clamped(score: f32) -> f32 {
    score.clamp(0.0, 1.0)
}

/// Hits by score as a candidate shows it, then memory id, both descending.
pub(super) fn rank(hits: &mut [Hit]) {
    hits.sort_by(|a, b| {
        clamped(b.score)
            .total_cmp(&clamped(a.score))
            .then(b.entity.cmp(&a.entity))
    });
}

/// How the graph's answer for `limit` groups bounds the memories it has not
/// shortlisted yet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum PageFill {
    /// It answered every group asked for: none it has not shortlisted yet
    /// ranks above `floor`, its weakest.
    Full { floor: f32 },
    /// It answered fewer, which bounds nothing: Qdrant answers short while
    /// more remain, as where its grouping runs out of rounds.
    Short,
}

impl PageFill {
    /// How `page`, answered for `limit` groups, bounds the rest; `None`
    /// when it is empty, and no memory is left unread.
    pub(super) fn of(page: &[Shortlisted], limit: u64) -> Option<Self> {
        let floor = page.iter().map(|hit| hit.score).reduce(f32::min)?;
        Some(if page.len() as u64 >= limit {
            Self::Full { floor }
        } else {
            Self::Short
        })
    }
}

/// What a search does once `ranked` holds every memory it resolved, the
/// last page of at most `limit` groups was `fill`, and `fetched` groups
/// were read in all: after a full page, settle (`None`) when `window`
/// resolved memories score above its floor, which the graph ranks every
/// memory it has not shortlisted yet at most, else read on; after a short
/// page, read on, however the memories read score. A memory the graph
/// shortlisted is above the floor only where both its exact score and the
/// graph's are: the floor is in Qdrant's `f32`, a rounding off the exact
/// score, so a memory the graph ties with the floor may tie unread ones.
/// Past [`MAX_TIE_GROUPS`] groups the window's cutoff cannot be known, and
/// the search fails closed.
pub(super) fn next_band(
    ranked: &[Hit],
    window: usize,
    fill: PageFill,
    limit: u64,
    fetched: u64,
) -> Result<Option<u64>, StorageError> {
    match fill {
        PageFill::Full { floor } => {
            let above = |score: f32| clamped(score) > clamped(floor);
            let settled = ranked
                .iter()
                .take_while(|hit| above(hit.score) && hit.graph_score.is_none_or(above))
                .count();
            if settled >= window {
                return Ok(None);
            }
        }
        PageFill::Short => {}
    }
    let room = MAX_TIE_GROUPS.saturating_sub(fetched);
    if room == 0 {
        return Err(StorageError::Unavailable(
            "qdrant nearest: one search reads too many memories to settle the window's cutoff"
                .into(),
        ));
    }
    Ok(Some(limit.saturating_mul(2).min(room)))
}

/// The ranked positive band, then the zero band, as candidates with the
/// claim a bounded approximate search can make
/// (`Proxiima.Search.chunkCandidateBound`): a page that reached the window,
/// or left memories out, reached its cap.
pub(super) fn candidate_page(
    positive: &[Hit],
    zero: &[(Uuid, i64)],
    window: usize,
    left_out: bool,
) -> VectorCandidatePage {
    let candidates: Vec<VectorCandidate> = positive
        .iter()
        .map(|hit| (hit.entity, clamped(hit.score), hit.publication.generation))
        .chain(
            zero.iter()
                .map(|&(entity, generation)| (entity, 0.0, generation)),
        )
        .take(window)
        .map(|(entity, similarity_score, generation)| VectorCandidate {
            memory_id: MemoryId::new(entity),
            similarity_score,
            generation,
        })
        .collect();
    let bound = if candidates.is_empty() {
        CandidateBound::Complete
    } else if left_out || candidates.len() >= window {
        CandidateBound::Bounded
    } else {
        CandidateBound::Unknown
    };
    VectorCandidatePage::new(candidates, bound)
}

/// Apply the same restrictions as [`Eligible`] before Qdrant limits state or chunk
/// points.
pub(super) fn candidate_filter(filter: &VectorCandidateFilter, kind: &str) -> Filter {
    let mut must = vec![is_kind(kind)];
    // Every point says whether it is a memory's. A missing layer passes only the
    // layer's restriction (`Proxiima.Search.vectorSchemaEligible`).
    match filter.kind {
        VectorCandidateKind::AnyMemory => must.push(Condition::matches(IS_MEMORY, true)),
        VectorCandidateKind::Memory(layer) => must.extend([
            Condition::matches(IS_MEMORY, true),
            unknown_or(
                MEMORY_KIND,
                [Condition::matches(
                    MEMORY_KIND,
                    memory_kind_text(layer).to_owned(),
                )],
            ),
        ]),
        VectorCandidateKind::Goal => must.push(Condition::matches(IS_MEMORY, false)),
    }
    if kind == CHUNK_KIND {
        must.push(Condition::matches(PUBLISHED, true));
    } else {
        must.push(Condition::matches(PRESENT, true));
    }
    match filter.supersession {
        SupersessionStatus::HeadsOnly => must.push(Condition::matches(IS_HEAD, true)),
        SupersessionStatus::IncludeSuperseded => {}
    }
    // So does a missing schema.
    if !filter.schema_ids.is_empty() {
        let schemas: Vec<String> = filter
            .schema_ids
            .iter()
            .map(|schema| schema.as_str().to_owned())
            .collect();
        must.push(unknown_or(
            SCHEMA_ID,
            schemas
                .chunks(MAX_IDS_PER_FILTER)
                .map(|schemas| Condition::matches(SCHEMA_ID, schemas.to_vec())),
        ));
    }
    // Single-owner (or single-memory) searches put an exact `MatchValue` in
    // `must` so Qdrant's per-tenant HNSW subgraph (`is_tenant = true`) activates
    // directly instead of taking the general `should` + `MatchAny` filter path.
    let should = if filter.owners.len() == 1 && filter.memories.is_empty() {
        must.push(Condition::matches(
            OWNER_ID,
            filter.owners[0].into_inner().to_string(),
        ));
        Vec::new()
    } else if filter.owners.is_empty() && filter.memories.len() == 1 {
        must.push(Condition::matches(
            ENTITY_ID,
            filter.memories[0].into_inner().to_string(),
        ));
        Vec::new()
    } else {
        let owners: Vec<String> = filter
            .owners
            .iter()
            .map(|owner| owner.into_inner().to_string())
            .collect();
        let memories: Vec<String> = filter
            .memories
            .iter()
            .map(|memory| memory.into_inner().to_string())
            .collect();
        owners
            .chunks(MAX_IDS_PER_FILTER)
            .map(|owners| Condition::matches(OWNER_ID, owners.to_vec()))
            .chain(
                memories
                    .chunks(MAX_IDS_PER_FILTER)
                    .map(|memories| Condition::matches(ENTITY_ID, memories.to_vec())),
            )
            .collect()
    };
    Filter {
        must,
        should,
        ..Filter::default()
    }
}

/// Match either an absent field or one of its permitted values.
fn unknown_or(field: &str, matches: impl IntoIterator<Item = Condition>) -> Condition {
    Filter::should(std::iter::once(Condition::is_empty(field)).chain(matches)).into()
}
