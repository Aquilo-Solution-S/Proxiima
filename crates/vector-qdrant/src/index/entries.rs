//! The listing: each collection's abandoned chunks swept, then its keys
//! whose committed publication is whole, as the [index](super) describes
//! it.

use std::collections::{HashMap, HashSet};

use proxiima_core::storage_ports::{VectorEntry, VectorEntryPage, VectorKey};
use proxiima_core::{EmbeddingDim, EmbeddingSpace, OwnerId, StorageError};
use qdrant_client::qdrant::{
    Condition, Filter, GetPointsBuilder, PointId, PointsUpdateOperation, Value,
};
use uuid::Uuid;

use super::{
    MAX_IDS_PER_GET, MAX_RESCORES, MAX_SWEPT_CHUNKS, PUBLICATION_FIELDS, QdrantVectorIndex,
    SCROLL_PAGE, absent, below, delete_payload, delete_points, exactly, is_kind, point,
    set_payload, state_of, within_budget,
};
use crate::error::unavailable;
use crate::layout::{
    CHUNK_KIND, COMMITTED_ATTEMPT, DELETE_FENCE, GENERATION, PRESENT, STATE_KIND, Stamp,
    chunk_point_id, collection_dim, store_prefix,
};
use crate::replies::{self, Committed, KeyState, Publication, corrupt};

impl QdrantVectorIndex {
    /// The first `limit` entries after `after` across the store's
    /// collections, each collection checked as a write checks it and swept
    /// first ([`Self::sweep_chunks`]).
    pub(super) async fn entry_page(
        &self,
        after: Option<&VectorKey>,
        limit: u32,
    ) -> Result<VectorEntryPage, StorageError> {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let store = store_prefix(&self.prefix, self.store_number);
        let listed = self
            .client
            .list_collections()
            .await
            .map_err(|error| unavailable("entries", &error))?;
        // One more than the page from each space: whether any is left over
        // is whether the merged spaces hold more than the page.
        let keep = limit.saturating_add(1);
        let mut found = Vec::new();
        for collection in listed.collections {
            let Some(dim) = collection_dim(&store, &collection.name) else {
                continue;
            };
            // Checked as a write checks it before the sweep changes it; one
            // made another way fails the listing before anything is dropped.
            if self.inspect(&collection.name, dim).await?.is_none() {
                continue;
            }
            self.sweep_chunks(&collection.name).await?;
            let page = self
                .space_entries(&collection.name, dim, after, keep)
                .await?;
            merge_into(&mut found, page, keep);
        }
        Ok(merged_page(found, limit))
    }

    /// The present entries of one space collection strictly after `after`,
    /// in id order, up to `want`, each publication whole ([`Self::whole`]).
    async fn space_entries(
        &self,
        collection: &str,
        dim: EmbeddingDim,
        after: Option<&VectorKey>,
        want: usize,
    ) -> Result<Vec<VectorEntry>, StorageError> {
        let filter = Filter::must([is_kind(STATE_KIND), Condition::matches(PRESENT, true)]);
        let mut found = Vec::new();
        let mut offset = after.map(|key| key.entity_id);
        loop {
            // One more than wanted: the point at `after`'s own id may be skipped.
            let page = u32::try_from(want - found.len() + 1)
                .map_or(SCROLL_PAGE, |page| page.min(SCROLL_PAGE));
            // Dropped since it was listed: it holds nothing.
            let Some((points, next)) = self
                .scroll(collection, &filter, page, offset, false, "entries")
                .await?
            else {
                return Ok(found);
            };
            let mut listed = Vec::with_capacity(points.len());
            for retrieved in &points {
                let (entity, state) = replies::key_state(retrieved)?;
                // A delete fenced it and stopped before it cleared it: it
                // holds nothing, and the scroll reads on past it.
                let Some((entry, committed)) = self.listed(collection, dim, entity, &state)? else {
                    continue;
                };
                if after.is_none_or(|after| entry.key.order() > after.order()) {
                    listed.push((entry, committed));
                }
            }
            // A publication withdrawn for a lost chunk is left out, and the
            // scroll reads on past it.
            for entry in self.whole(collection, dim, listed).await? {
                found.push(entry);
                if found.len() == want {
                    return Ok(found);
                }
            }
            match next {
                Some(next) => offset = Some(next),
                None => return Ok(found),
            }
        }
    }

    /// Read the next [`MAX_SWEPT_CHUNKS`] chunks in `collection`, reserved,
    /// holding their vector or published alike, from where the last sweep
    /// of it stopped, and drop those whose attempt neither can commit nor
    /// did ([`abandoned`]): a writer that stopped for good left them, and no
    /// retry of it may ever come. The chunks are read before their keys'
    /// states: an attempt claims its key before it reserves a chunk, never
    /// takes back a claim it lost, and names itself committed as its commit
    /// releases the claim, so a state read after the chunk that names
    /// neither its attempt's claim nor its commit says the attempt lost both
    /// for good. A sweep that reaches the collection's end starts the next
    /// one from its beginning, so chunks still under way never hide the ones
    /// behind them. A collection dropped meanwhile holds none. The caller
    /// checked the collection's shape.
    async fn sweep_chunks(&self, collection: &str) -> Result<(), StorageError> {
        let swept = async {
            let chunks = Filter::must([is_kind(CHUNK_KIND)]);
            let from = self.sweep_from(collection);
            let Some((points, next)) = self
                .scroll(
                    collection,
                    &chunks,
                    MAX_SWEPT_CHUNKS,
                    from,
                    false,
                    "entries",
                )
                .await?
            else {
                self.sweep_next(collection, None);
                return Ok(());
            };
            self.sweep_next(collection, next);
            let chunks = points
                .iter()
                .map(replies::chunk)
                .collect::<Result<Vec<_>, _>>()?;
            if chunks.is_empty() {
                return Ok(());
            }
            let states = self
                .states(
                    collection,
                    "entries",
                    chunks.iter().map(|&(_, entity, _)| entity),
                )
                .await?;
            let abandoned: Vec<PointId> = chunks
                .iter()
                .filter(|&&(_, entity, written)| abandoned(states.get(&entity), written))
                .map(|&(id, _, _)| point(id))
                .collect();
            if abandoned.is_empty() {
                return Ok(());
            }
            // By id alone: an abandoned attempt can commit no more for any
            // step it took meanwhile.
            let drop = delete_points(Filter::must([
                Condition::has_id(abandoned),
                is_kind(CHUNK_KIND),
            ]));
            self.update(collection, "entries", vec![drop]).await
        }
        .await;
        match swept {
            Err(_) if self.collection_info(collection).await?.is_none() => {
                self.sweep_next(collection, None);
                Ok(())
            }
            swept => swept,
        }
    }

    /// Where the next sweep of `collection` reads from: `None` from its
    /// beginning.
    fn sweep_from(&self, collection: &str) -> Option<Uuid> {
        self.sweeps().get(collection).copied()
    }

    /// Let the next sweep of `collection` read from `next`, or from its
    /// beginning once this one reached the end.
    fn sweep_next(&self, collection: &str, next: Option<Uuid>) {
        let mut sweeps = self.sweeps();
        match next {
            Some(next) => sweeps.insert(collection.to_owned(), next),
            None => sweeps.remove(collection),
        };
    }

    fn sweeps(&self) -> std::sync::MutexGuard<'_, HashMap<String, Uuid>> {
        // A cursor is only where to read on: one a panic left is as good.
        self.sweeps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A key's state as an entry, checked against its collection, with its
    /// committed publication; `None` while the key is absent, as one a
    /// delete fenced at its generation and has not cleared yet is.
    pub(super) fn listed(
        &self,
        collection: &str,
        dim: EmbeddingDim,
        entity_id: Uuid,
        state: &KeyState,
    ) -> Result<Option<(VectorEntry, Committed)>, StorageError> {
        let (Some(landed), Some(committed)) = (&state.landed, state.committed()) else {
            return Ok(None);
        };
        let space = EmbeddingSpace::new(landed.model_id.clone(), dim);
        if i64::try_from(dim.width()).ok() != Some(landed.dim)
            || self.collection(&space) != collection
        {
            return Err(corrupt("state space"));
        }
        let entry = VectorEntry {
            key: VectorKey { entity_id, space },
            owner: OwnerId::new(landed.owner),
            version: landed.version,
            generation: state.generation,
            is_head: landed.is_head,
        };
        Ok(Some((entry, committed)))
    }

    /// Of `listed`, in id order, the entries whose committed publication
    /// holds every one of its chunks, as a search reads it. One short of a
    /// chunk, which no search ranks, is withdrawn where its key still holds
    /// that publication ([`withdraw_operations`]), so the store's sweep
    /// finds its head without an entry and has it embedded again at a newer
    /// generation; a later sweep drops the chunks it left, which the fence
    /// reaches ([`abandoned`]). A key whose publication changed
    /// before it was withdrawn is read again and listed by what it now
    /// holds, up to [`MAX_RESCORES`] times.
    pub(super) async fn whole(
        &self,
        collection: &str,
        dim: EmbeddingDim,
        mut listed: Vec<(VectorEntry, Committed)>,
    ) -> Result<Vec<VectorEntry>, StorageError> {
        let mut whole = Vec::with_capacity(listed.len());
        for _ in 0..=MAX_RESCORES {
            let short = self.short_of_chunks(collection, &listed).await?;
            let (broken, kept): (Vec<_>, Vec<_>) = listed
                .into_iter()
                .partition(|(entry, _)| short.contains(&entry.key.entity_id));
            whole.extend(kept.into_iter().map(|(entry, _)| entry));
            if broken.is_empty() {
                whole.sort_by_key(|entry| entry.key.entity_id);
                return Ok(whole);
            }
            let withdrawals = broken
                .iter()
                .map(|(entry, committed)| {
                    withdraw_operations(entry.key.entity_id, committed.publication)
                })
                .collect::<Result<Vec<_>, _>>()?;
            self.update(collection, "entries", withdrawals.concat())
                .await?;
            let states = self
                .states(
                    collection,
                    "entries",
                    broken.iter().map(|(entry, _)| entry.key.entity_id),
                )
                .await?;
            listed = Vec::new();
            for (entity, state) in &states {
                listed.extend(self.listed(collection, dim, *entity, state)?);
            }
        }
        Err(StorageError::Unavailable(
            "qdrant entries: a key's publication kept changing as it was checked".into(),
        ))
    }

    /// The keys of `listed` whose committed publication misses a chunk in
    /// `collection`. Each chunk is looked up by the id its attempt gave it,
    /// [`MAX_IDS_PER_GET`] at a time, without its payload or vectors.
    async fn short_of_chunks(
        &self,
        collection: &str,
        listed: &[(VectorEntry, Committed)],
    ) -> Result<HashSet<Uuid>, StorageError> {
        let publications = listed
            .iter()
            .map(|(entry, committed)| {
                let publication = committed.publication;
                let generation = Stamp::new(publication.generation, "committed generation")?;
                Ok((
                    entry.key.entity_id,
                    generation,
                    publication.attempt,
                    committed.chunks,
                ))
            })
            .collect::<Result<Vec<_>, StorageError>>()?;
        let mut chunks = publications
            .iter()
            .flat_map(|&(entity, generation, attempt, chunks)| {
                (0..chunks.get()).map(move |ordinal| {
                    let id = chunk_point_id(entity, generation, attempt, ordinal as usize);
                    (id, entity)
                })
            });
        let mut short = HashSet::new();
        let mut batch: HashMap<Uuid, Uuid> = HashMap::with_capacity(MAX_IDS_PER_GET);
        loop {
            batch.clear();
            batch.extend(chunks.by_ref().take(MAX_IDS_PER_GET));
            if batch.is_empty() {
                return Ok(short);
            }
            let request = GetPointsBuilder::new(
                collection,
                batch.keys().copied().map(point).collect::<Vec<_>>(),
            )
            .with_payload(false)
            .with_vectors(false)
            .build();
            within_budget(&request)?;
            let response = self
                .points
                .get(request)
                .await
                .map_err(|error| unavailable("entries", &error))?;
            for found in &response.result {
                let id = replies::point_uuid(found.id.as_ref())
                    .filter(|id| batch.contains_key(id))
                    .ok_or_else(|| corrupt("chunk lookup"))?;
                batch.remove(&id);
            }
            short.extend(batch.values().copied());
        }
    }
}

/// Whether a chunk `reserved` wrote, published or not, is neither committed
/// nor ever can be as its key now stands, read after the chunk: its key has
/// no state, a fence reaches its generation, or its attempt holds neither
/// the key's claim nor its commit. An attempt claims its key before it
/// reserves a chunk, and loses the claim for good once another attempt
/// takes it or a commit releases it, as every claim lands only on the claim
/// sequence it read; so an attempt that holds neither never commits,
/// whatever generation the key holds: a stopped put of 9 whose claim a put
/// of 8 took and committed is abandoned, published chunks and all. A fence
/// never falls. The chunks of the attempt that holds the claim are not
/// abandoned, though its writer may have stopped for good: they stay until
/// another put takes the claim or a fence reaches their generation.
pub(super) fn abandoned(state: Option<&KeyState>, reserved: Publication) -> bool {
    let Some(state) = state else {
        return true;
    };
    if reserved.generation <= state.fence {
        return true;
    }
    let claimed = state.active == Some(reserved.attempt);
    let committed = state
        .publication()
        .is_some_and(|publication| publication == reserved);
    !(claimed || committed)
}

/// The operations that withdraw `publication`, one short of a chunk, from
/// `entity`'s state, in order: the state cleared and fenced at the
/// publication's generation in one update, only where it still holds that
/// generation and attempt under a lower fence, so a newer publication, or
/// a delete's fence, is left as it is; then the metadata of the cleared
/// publication dropped from an absent state. A put lands only above both
/// the key's generation and its fence, so the fence keeps the floor the
/// publication held: no put of its generation or an older one lands any
/// more, and no chunk of one is committed again. The claim stays, so an
/// attempt under way at a newer generation keeps it.
fn withdraw_operations(
    entity: Uuid,
    publication: Publication,
) -> Result<Vec<PointsUpdateOperation>, StorageError> {
    let generation = Stamp::new(publication.generation, "committed generation")?;
    let mut withdrawn = absent();
    withdrawn.insert(DELETE_FENCE.to_owned(), Value::from(generation.get()));
    Ok(vec![
        set_payload(
            withdrawn,
            state_of(
                entity,
                [
                    exactly(GENERATION, generation),
                    Condition::matches(COMMITTED_ATTEMPT, publication.attempt.to_string()),
                    below(DELETE_FENCE, generation),
                ],
            ),
        ),
        delete_payload(
            &PUBLICATION_FIELDS,
            state_of(entity, [Condition::matches(PRESENT, false)]),
        ),
    ])
}

/// `page` merged into `found`, both in key order, keeping the first `keep`:
/// `found` never holds more than one page beside what it keeps.
pub(super) fn merge_into(found: &mut Vec<VectorEntry>, page: Vec<VectorEntry>, keep: usize) {
    found.extend(page);
    found.sort_by(|a, b| a.key.order().cmp(&b.key.order()));
    found.truncate(keep);
}

/// The first `limit` of the spaces' entries in key order
/// (`Proxiima.Search.vectorEntryKeys`), and whether any is left.
pub(super) fn merged_page(mut found: Vec<VectorEntry>, limit: usize) -> VectorEntryPage {
    found.sort_by(|a, b| a.key.order().cmp(&b.key.order()));
    let has_more = found.len() > limit;
    found.truncate(limit);
    VectorEntryPage::new(found, has_more)
}
