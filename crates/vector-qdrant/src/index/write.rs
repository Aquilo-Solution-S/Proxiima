//! The writes: a put's requests one by one, a delete, and an owner or head
//! update, each as the [index](super) describes it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::ops::{ControlFlow, Range};

use proxiima_core::storage_ports::{
    VectorKey, VectorMetadataTarget, VectorPut, VectorPutBatchError,
};
use proxiima_core::{
    EmbeddableEntityRef, EmbeddingDim, EmbeddingSpace, MemoryKind, OwnerId, SchemaId, SpaceVector,
    StorageError,
};
use qdrant_client::qdrant::points_update_operation::{Operation, PointStructList};
use qdrant_client::qdrant::{
    Condition, Filter, PointId, PointStruct, PointsUpdateOperation, UpdateMode, Value,
};
use uuid::Uuid;

use super::{
    MAX_CLAIM_ROUNDS, MAX_IDS_PER_FILTER, MAX_IDS_PER_GET, MAX_MODEL_ID_BYTES, MAX_REQUEST_BYTES,
    MAX_SCHEMA_ID_BYTES, MAX_SLICE_ENTRIES, MAX_UPSERT_COMPONENTS, PUBLICATION_FIELDS,
    QdrantVectorIndex, REQUEST_FRAME_BYTES, absent, at_most, below, delete_payload, delete_points,
    entity_in, exactly, field_bytes, insert_only, is_kind, point, set_payload, state_of,
};
use crate::cosine::normalize_for_cosine;
use crate::layout::{
    ACTIVE_ATTEMPT, ATTEMPT_ID, CHUNK_COUNT, CHUNK_KIND, CHUNK_VECTOR, CLAIM_SEQ,
    COMMITTED_ATTEMPT, DELETE_FENCE, DIM, ENTITY_ID, GENERATION, HAS_VECTOR, HEAD_REVISION,
    IS_HEAD, IS_MEMORY, KIND, MEMORY_KIND, METADATA_SYNC_PENDING, MODEL_ID, OWNER_ID,
    OWNER_REVISION, PRESENT, PUBLISHED, RAW_VECTOR, SCHEMA_ID, STATE_KIND, Stamp, VERSION,
    chunk_point_id, memory_kind_text,
};
use crate::replies::{KeyState, Publication};

/// The points between the requests of a put slice, in order. A test pauses
/// or stops a put at one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Seam {
    /// After the first read, before the claim.
    Claim,
    /// After the claim was read back, before the chunks are reserved.
    Reserve,
    /// After the reservation, before the key is read again.
    Barrier,
    /// After that read, before the vectors are attached.
    Attach,
    /// After the key was read once more, before the chunks are published.
    Publish,
    /// After the publication, before the commit.
    Commit,
    /// After the commit, before the chunks the put leaves are dropped.
    Collect,
}

impl QdrantVectorIndex {
    /// Store `entries` (`Proxiima.Search.putLands`), stopping wherever
    /// `seam` breaks. Each entry's index is recorded as dispatched right
    /// before the first request that carries it, so a failure names as
    /// unsent exactly the entries no request carried. A slice in which
    /// another writer took a put's claim before it committed ends the batch
    /// as retryable once the slice is settled.
    pub(super) async fn put_batch_with<F, Fut>(
        &self,
        entries: &[VectorPut<'_>],
        mut seam: F,
    ) -> Result<(), VectorPutBatchError>
    where
        F: FnMut(Seam) -> Fut,
        Fut: Future<Output = ControlFlow<()>>,
    {
        let spaces = prepare(entries).map_err(|error| {
            VectorPutBatchError::with_unsent(error, (0..entries.len()).collect())
        })?;
        let _turns = self
            .locks
            .lock(
                spaces
                    .values()
                    .flat_map(|(_, puts)| puts)
                    .map(|put| put.entity),
            )
            .await;
        let mut dispatched = BTreeSet::new();
        for (space, puts) in spaces.values() {
            let collection = self.collection(space);
            let landed = async {
                // One preflight for the space's slices: a shard moved
                // after it goes unseen, so writers stop before one moves.
                self.ensure(&collection, space.dim()).await?;
                for range in slices(puts) {
                    self.put_slice(&collection, &puts[range], &mut dispatched, &mut seam)
                        .await?;
                }
                Ok(())
            }
            .await;
            if let Err(error) = landed {
                return Err(VectorPutBatchError::with_unsent(
                    error,
                    unsent(entries.len(), &dispatched),
                ));
            }
        }
        Ok(())
    }

    /// Land one slice of a space's puts, request by request as the module
    /// describes, every put of the slice in the same requests.
    pub(super) async fn put_slice<F, Fut>(
        &self,
        collection: &str,
        puts: &[PreparedPut<'_>],
        dispatched: &mut BTreeSet<usize>,
        seam: &mut F,
    ) -> Result<(), StorageError>
    where
        F: FnMut(Seam) -> Fut,
        Fut: Future<Output = ControlFlow<()>>,
    {
        macro_rules! pause {
            ($at:expr) => {
                if seam($at).await.is_break() {
                    return Ok(());
                }
            };
        }
        let states = self
            .states(collection, "put", puts.iter().map(|put| put.entity))
            .await?;
        let mut slice = Slice::default();
        for put in puts {
            match standing(states.get(&put.entity), put.generation, put.attempt) {
                // Covered, or committed already: only the chunks it leaves
                // are dropped, once the slice is collected.
                Standing::Covered | Standing::Landed(_) => slice.left.push(put),
                Standing::Open | Standing::Claimed => slice.holding.push(put),
            }
        }
        pause!(Seam::Claim);
        if !slice.holding.is_empty() {
            dispatched.extend(slice.holding.iter().map(|put| put.index));
            self.claim(collection, &mut slice, states).await?;
        }
        pause!(Seam::Reserve);
        self.update(collection, "put", reserve_operations(&slice.holding))
            .await?;
        pause!(Seam::Barrier);
        let _ = self.reread(collection, &mut slice).await?;
        pause!(Seam::Attach);
        self.update(collection, "put", attach_operations(&slice.holding))
            .await?;
        let commit_states = self.reread(collection, &mut slice).await?;
        pause!(Seam::Publish);
        self.update(collection, "put", publish_operations(&slice.holding))
            .await?;
        pause!(Seam::Commit);
        self.update(
            collection,
            "put",
            commit_operations(&slice.holding, &commit_states),
        )
        .await?;
        pause!(Seam::Collect);
        self.collect(collection, slice, dispatched).await
    }

    /// Claim the keys of the slice's puts, each for its attempt, from the
    /// state the put last read ([`claim_operations`]). A put whose claim
    /// did not land because another writer changed the state first reads it
    /// again and claims once more, up to [`MAX_CLAIM_ROUNDS`] times: none has
    /// reserved a chunk yet, so none takes back a claim it left chunks
    /// under. A put whose key's state passed it meanwhile stops there.
    async fn claim(
        &self,
        collection: &str,
        slice: &mut Slice<'_, '_>,
        mut states: HashMap<Uuid, KeyState>,
    ) -> Result<(), StorageError> {
        let mut open = std::mem::take(&mut slice.holding);
        for _ in 0..MAX_CLAIM_ROUNDS {
            if open.is_empty() {
                break;
            }
            let claims = claim_operations(&open, &states);
            self.update(collection, "put", claims).await?;
            states = self
                .states(collection, "put", open.iter().map(|put| put.entity))
                .await?;
            for put in std::mem::take(&mut open) {
                match standing(states.get(&put.entity), put.generation, put.attempt) {
                    Standing::Claimed => slice.holding.push(put),
                    Standing::Open => open.push(put),
                    Standing::Covered | Standing::Landed(_) => slice.left.push(put),
                }
            }
        }
        slice.left.extend(open);
        Ok(())
    }

    /// Read the keys of the puts still holding their claim: a put whose
    /// attempt no longer holds it stops there, and its key is read once
    /// more when the slice is collected. The read is no lock: a put can
    /// lose its claim right after it, and only its commit refuses it then.
    async fn reread(
        &self,
        collection: &str,
        slice: &mut Slice<'_, '_>,
    ) -> Result<HashMap<Uuid, KeyState>, StorageError> {
        if slice.holding.is_empty() {
            return Ok(HashMap::new());
        }
        let states = self
            .states(
                collection,
                "put",
                slice.holding.iter().map(|put| put.entity),
            )
            .await?;
        for put in std::mem::take(&mut slice.holding) {
            match standing(states.get(&put.entity), put.generation, put.attempt) {
                Standing::Claimed => slice.holding.push(put),
                Standing::Open | Standing::Landed(_) | Standing::Covered => slice.left.push(put),
            }
        }
        Ok(states)
    }

    /// Drop the chunks the slice's puts leave, as each key now stands:
    /// those of the older generations and of every other attempt once a
    /// put's generation is committed, every one up to it once it is
    /// covered, else the put's own. A put whose key
    /// neither committed its generation nor moved past it lost its claim to
    /// another writer, and the slice fails as retryable.
    async fn collect(
        &self,
        collection: &str,
        slice: Slice<'_, '_>,
        dispatched: &mut BTreeSet<usize>,
    ) -> Result<(), StorageError> {
        let puts: Vec<&PreparedPut<'_>> = slice.left.into_iter().chain(slice.holding).collect();
        if puts.is_empty() {
            return Ok(());
        }
        let states = self
            .states(collection, "put", puts.iter().map(|put| put.entity))
            .await?;
        let standings: Vec<Standing> = puts
            .iter()
            .map(|put| standing(states.get(&put.entity), put.generation, put.attempt))
            .collect();
        let contended = standings
            .iter()
            .any(|standing| matches!(standing, Standing::Open | Standing::Claimed));
        let drops = collect_operations(&puts, &standings, &states);
        dispatched.extend(puts.iter().map(|put| put.index));
        self.update(collection, "put", drops).await?;
        if contended {
            return Err(StorageError::Retryable(
                "concurrent vector index write superseded active claim".into(),
            ));
        }
        Ok(())
    }

    /// Fence and clear one space's keys (`Proxiima.Search.deleteRemoves`),
    /// each batch of keys in one request.
    async fn delete_space(
        &self,
        space: &EmbeddingSpace,
        entities: &BTreeSet<Uuid>,
        fence: Stamp,
    ) -> Result<(), StorageError> {
        let collection = self.collection(space);
        self.ensure(&collection, space.dim()).await?;
        let entities: Vec<Uuid> = entities.iter().copied().collect();
        for ids in entities.chunks(MAX_IDS_PER_FILTER) {
            self.update(&collection, "delete", delete_operations(ids, fence))
                .await?;
        }
        Ok(())
    }

    /// Set one metadata field (`Proxiima.Search.metadataLands`): on the
    /// state point of each present key at the target's generation whose
    /// field revision is older, marking it unsynced; then on that
    /// publication's chunks from what the state holds, both fields; then
    /// clear the mark where the state still holds what was copied. A retry
    /// finishes what a failed call left between the steps.
    pub(super) async fn set_metadata(
        &self,
        targets: &[VectorMetadataTarget],
        revision: i64,
        field: Metadata,
    ) -> Result<(), StorageError> {
        let revision = Stamp::new(revision, "metadata revision")?;
        let mut spaces: BTreeMap<SpaceOrder, (EmbeddingSpace, Vec<(Uuid, Stamp)>)> =
            BTreeMap::new();
        for target in targets {
            let generation = Stamp::new(target.generation, "metadata target generation")?;
            spaces
                .entry(space_order(&target.key.space))
                .or_insert_with(|| (target.key.space.clone(), Vec::new()))
                .1
                .push((target.key.entity_id, generation));
        }
        let _turns = self
            .locks
            .lock(targets.iter().map(|target| target.key.entity_id))
            .await;
        for (space, targets) in spaces.values() {
            let collection = self.collection(space);
            // Metadata makes no collection: nothing was stored in this space.
            if !self.verify_existing(&collection, space.dim()).await? {
                continue;
            }
            for targets in targets.chunks(MAX_IDS_PER_GET) {
                let marks = targets
                    .iter()
                    .map(|&(entity, generation)| field.mark(entity, generation, revision))
                    .collect();
                self.update(&collection, "metadata", marks).await?;
                let states = self
                    .states(
                        &collection,
                        "metadata",
                        targets.iter().map(|(entity, _)| *entity),
                    )
                    .await?;
                let syncs = targets
                    .iter()
                    .filter_map(|(entity, generation)| {
                        let state = states.get(entity)?;
                        let publication = state.publication()?;
                        (state.unsynced && publication.generation == generation.get())
                            .then(|| sync(*entity, state, publication))
                    })
                    .flatten()
                    .collect();
                self.update(&collection, "metadata", syncs).await?;
            }
        }
        Ok(())
    }

    /// Fence and clear `keys` at `fence`, space by space
    /// (`Proxiima.Search.deleteRemoves`).
    pub(super) async fn delete_keys(
        &self,
        keys: &[VectorKey],
        fence: i64,
    ) -> Result<(), StorageError> {
        let fence = Stamp::new(fence, "delete fence")?;
        let mut spaces: BTreeMap<SpaceOrder, (EmbeddingSpace, BTreeSet<Uuid>)> = BTreeMap::new();
        for key in keys {
            spaces
                .entry(space_order(&key.space))
                .or_insert_with(|| (key.space.clone(), BTreeSet::new()))
                .1
                .insert(key.entity_id);
        }
        let _turns = self.locks.lock(keys.iter().map(|key| key.entity_id)).await;
        for (space, entities) in spaces.values() {
            self.delete_space(space, entities, fence).await?;
        }
        Ok(())
    }
}

/// The comparable part of a space, to group work by it in a fixed order.
type SpaceOrder = (String, EmbeddingDim);

fn space_order(space: &EmbeddingSpace) -> SpaceOrder {
    (space.model_id().to_owned(), space.dim())
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Metadata {
    Owner(OwnerId),
    Head(bool),
}

impl Metadata {
    fn revision_key(self) -> &'static str {
        match self {
            Self::Owner(_) => OWNER_REVISION,
            Self::Head(_) => HEAD_REVISION,
        }
    }

    /// The field's value and its revision as a payload.
    fn payload(self, revision: Stamp) -> HashMap<String, Value> {
        let (key, value) = match self {
            Self::Owner(owner) => (OWNER_ID, Value::from(owner.into_inner().to_string())),
            Self::Head(is_head) => (IS_HEAD, Value::from(is_head)),
        };
        HashMap::from([
            (key.to_owned(), value),
            (self.revision_key().to_owned(), Value::from(revision.get())),
        ])
    }

    /// The field set on the state of `entity` where it is present at
    /// `generation`, above its fence, under an older revision, marked
    /// unsynced. A state a delete fenced at its generation but did not
    /// clear yet is absent and takes no update.
    pub(super) fn mark(
        self,
        entity: Uuid,
        generation: Stamp,
        revision: Stamp,
    ) -> PointsUpdateOperation {
        let mut payload = self.payload(revision);
        payload.insert(METADATA_SYNC_PENDING.to_owned(), Value::from(true));
        set_payload(
            payload,
            state_of(
                entity,
                [
                    Condition::matches(PRESENT, true),
                    exactly(GENERATION, generation),
                    below(DELETE_FENCE, generation),
                    below(self.revision_key(), revision),
                ],
            ),
        )
    }
}

/// The chunks of `entity`'s committed `publication` copying both fields of
/// what `state` holds where they hold an older revision, then the state's
/// mark cleared where it still holds what was copied.
fn sync(entity: Uuid, state: &KeyState, publication: Publication) -> Vec<PointsUpdateOperation> {
    let Some(landed) = &state.landed else {
        return Vec::new();
    };
    let generation = || Condition::matches(GENERATION, publication.generation);
    let mut operations = Vec::with_capacity(3);
    for (held, revision) in [
        (
            Metadata::Owner(OwnerId::new(landed.owner)),
            landed.owner_revision,
        ),
        (Metadata::Head(landed.is_head), landed.head_revision),
    ] {
        // Revision 0 is the commit's own: its chunks hold it already.
        if let Ok(revision) = Stamp::new(revision, "held revision") {
            operations.push(set_payload(
                held.payload(revision),
                Filter::must([
                    is_kind(CHUNK_KIND),
                    Condition::matches(ENTITY_ID, entity.to_string()),
                    generation(),
                    Condition::matches(ATTEMPT_ID, publication.attempt.to_string()),
                    below(held.revision_key(), revision),
                ]),
            ));
        }
    }
    operations.push(set_payload(
        HashMap::from([(METADATA_SYNC_PENDING.to_owned(), Value::from(false))]),
        state_of(
            entity,
            [
                Condition::matches(PRESENT, true),
                generation(),
                Condition::matches(OWNER_REVISION, landed.owner_revision),
                Condition::matches(HEAD_REVISION, landed.head_revision),
            ],
        ),
    ));
    operations
}

/// Where a put stands against its key's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// The put's attempt holds no claim: none is held, or another
    /// attempt's is.
    Open,
    /// The put's attempt holds the key's claim.
    Claimed,
    /// The put's generation is committed, by the attempt named.
    Landed(Uuid),
    /// A newer generation or a fence covers the put.
    Covered,
}

fn standing(state: Option<&KeyState>, generation: Stamp, attempt: Uuid) -> Standing {
    let Some(state) = state else {
        return Standing::Open;
    };
    let generation = generation.get();
    if state.fence >= generation || state.generation > generation {
        return Standing::Covered;
    }
    match state.publication() {
        Some(publication) if publication.generation == generation => {
            Standing::Landed(publication.attempt)
        }
        _ if state.active == Some(attempt) => Standing::Claimed,
        _ => Standing::Open,
    }
}

/// A slice's puts: those still holding, or about to take, their key's
/// claim, and those whose keys are read once more when it is collected.
#[derive(Debug, Default)]
struct Slice<'p, 'a> {
    holding: Vec<&'p PreparedPut<'a>>,
    left: Vec<&'p PreparedPut<'a>>,
}

/// Coalesced claim operations for `open`: one `InsertOnly` for every absent
/// state skeleton, one `SetPayload` per attempt across all freshly-skeletonized
/// keys (`claim_seq == 0 && generation == 0 && delete_fence == 0`, which
/// strictly implies below every `Stamp >= 1` and retries on the general path if
/// any concurrent writer raced), and one `SetPayload` per `(observed_claim_seq,
/// generation, attempt)` group for already-present keys.
fn claim_operations(
    open: &[&PreparedPut<'_>],
    states: &HashMap<Uuid, KeyState>,
) -> Vec<PointsUpdateOperation> {
    let mut ops = Vec::new();
    let skeletons: Vec<PointStruct> = open
        .iter()
        .filter(|put| !states.contains_key(&put.entity))
        .map(|put| skeleton(put.entity))
        .collect();
    if !skeletons.is_empty() {
        ops.push(insert_only(skeletons));
    }
    let mut fresh_groups: BTreeMap<Uuid, Vec<PointId>> = BTreeMap::new();
    let mut existing_groups: BTreeMap<(i64, i64, Uuid), (Stamp, Vec<PointId>)> = BTreeMap::new();
    for put in open {
        if let Some(state) = states.get(&put.entity) {
            existing_groups
                .entry((state.claim_seq, put.generation.get(), put.attempt))
                .or_insert_with(|| (put.generation, Vec::new()))
                .1
                .push(point(put.entity));
        } else {
            fresh_groups
                .entry(put.attempt)
                .or_default()
                .push(point(put.entity));
        }
    }
    for (attempt, ids) in fresh_groups {
        for chunk in ids.chunks(MAX_IDS_PER_FILTER) {
            ops.push(set_payload(
                HashMap::from([
                    (CLAIM_SEQ.to_owned(), Value::from(1_i64)),
                    (ACTIVE_ATTEMPT.to_owned(), Value::from(attempt.to_string())),
                ]),
                Filter::must([
                    Condition::has_id(chunk.iter().cloned()),
                    is_kind(STATE_KIND),
                    Condition::matches(CLAIM_SEQ, 0_i64),
                    Condition::matches(GENERATION, 0_i64),
                    Condition::matches(DELETE_FENCE, 0_i64),
                ]),
            ));
        }
    }
    for ((claims, _, attempt), (generation, ids)) in existing_groups {
        for chunk in ids.chunks(MAX_IDS_PER_FILTER) {
            ops.push(set_payload(
                HashMap::from([
                    (CLAIM_SEQ.to_owned(), Value::from(claims + 1)),
                    (ACTIVE_ATTEMPT.to_owned(), Value::from(attempt.to_string())),
                ]),
                Filter::must([
                    Condition::has_id(chunk.iter().cloned()),
                    is_kind(STATE_KIND),
                    Condition::matches(CLAIM_SEQ, claims),
                    below(GENERATION, generation),
                    below(DELETE_FENCE, generation),
                ]),
            ));
        }
    }
    ops
}

/// Coalesced chunk-shell reservations for `holding`: one `InsertOnly` across
/// the slice's chunks.
fn reserve_operations(holding: &[&PreparedPut<'_>]) -> Vec<PointsUpdateOperation> {
    let points: Vec<PointStruct> = holding
        .iter()
        .flat_map(|put| {
            (0..put.vectors.len()).map(|ordinal| {
                PointStruct::new(
                    put.chunk_id(ordinal),
                    HashMap::<String, Vec<f32>>::new(),
                    put.shell_payload(),
                )
            })
        })
        .collect();
    if points.is_empty() {
        Vec::new()
    } else {
        vec![insert_only(points)]
    }
}

/// Coalesced vector attachments for `holding`: one `UpdateOnly` upsert per
/// attempt, gated on `kind == chunk`, `attempt_id == attempt`, `has_vector ==
/// false`. Because every chunk's point id is deterministic in `(entity,
/// generation, attempt, ordinal)` and created only by `reserve`, `UpdateOnly`
/// targets strictly those reserved shells.
fn attach_operations(holding: &[&PreparedPut<'_>]) -> Vec<PointsUpdateOperation> {
    let mut groups: BTreeMap<Uuid, Vec<PointStruct>> = BTreeMap::new();
    for put in holding {
        let entry = groups.entry(put.attempt).or_default();
        for (ordinal, vector) in put.vectors.iter().enumerate() {
            entry.push(PointStruct::new(
                put.chunk_id(ordinal),
                HashMap::from([
                    (
                        CHUNK_VECTOR.to_owned(),
                        normalize_for_cosine(vector.values()),
                    ),
                    (RAW_VECTOR.to_owned(), vector.values().to_vec()),
                ]),
                put.chunk_payload(),
            ));
        }
    }
    groups
        .into_iter()
        .map(|(attempt, points)| PointsUpdateOperation {
            operation: Some(Operation::Upsert(PointStructList {
                points,
                update_mode: Some(UpdateMode::UpdateOnly as i32),
                update_filter: Some(Filter::must([
                    is_kind(CHUNK_KIND),
                    Condition::matches(ATTEMPT_ID, attempt.to_string()),
                    Condition::matches(HAS_VECTOR, false),
                ])),
                ..PointStructList::default()
            })),
        })
        .collect()
}

/// Coalesced chunk publications for `holding`: one `SetPayload` per attempt
/// (chunked to [`MAX_IDS_PER_FILTER`] chunk ids).
fn publish_operations(holding: &[&PreparedPut<'_>]) -> Vec<PointsUpdateOperation> {
    let mut groups: BTreeMap<Uuid, Vec<PointId>> = BTreeMap::new();
    for put in holding {
        let entry = groups.entry(put.attempt).or_default();
        for ordinal in 0..put.vectors.len() {
            entry.push(put.chunk_id(ordinal));
        }
    }
    let mut ops = Vec::new();
    for (attempt, ids) in groups {
        for chunk in ids.chunks(MAX_IDS_PER_FILTER) {
            ops.push(set_payload(
                HashMap::from([(PUBLISHED.to_owned(), Value::from(true))]),
                Filter::must([
                    Condition::has_id(chunk.iter().cloned()),
                    is_kind(CHUNK_KIND),
                    Condition::matches(ATTEMPT_ID, attempt.to_string()),
                    Condition::matches(HAS_VECTOR, true),
                    Condition::matches(PUBLISHED, false),
                ]),
            ));
        }
    }
    ops
}

/// The publication fields written onto a key's state point when `put` commits.
fn committed_publication_payload(put: &PreparedPut<'_>) -> HashMap<String, Value> {
    let mut payload = space_payload(&put.space);
    payload.extend([
        (PRESENT.to_owned(), Value::from(true)),
        (GENERATION.to_owned(), Value::from(put.generation.get())),
        (
            COMMITTED_ATTEMPT.to_owned(),
            Value::from(put.attempt.to_string()),
        ),
        (ACTIVE_ATTEMPT.to_owned(), Value::from("")),
        (
            OWNER_ID.to_owned(),
            Value::from(put.owner.into_inner().to_string()),
        ),
        (OWNER_REVISION.to_owned(), Value::from(0_i64)),
        (IS_HEAD.to_owned(), Value::from(put.is_head)),
        (HEAD_REVISION.to_owned(), Value::from(0_i64)),
        (VERSION.to_owned(), Value::from(i64::from(put.version))),
        (IS_MEMORY.to_owned(), Value::from(put.is_memory())),
        (
            CHUNK_COUNT.to_owned(),
            Value::from(i64::try_from(put.vectors.len()).unwrap_or(i64::MAX)),
        ),
        (METADATA_SYNC_PENDING.to_owned(), Value::from(false)),
    ]);
    payload.extend(put.state_class_payload());
    payload
}

/// Coalesced state commits for `holding`.
///
/// For a multi-key slice of previously-uncommitted, unfenced keys
/// (`generation == 0 && delete_fence == 0`), emits one `UpdateOnly` upsert per
/// `(claim_seq, attempt)` group carrying each key's own committed state point,
/// gated on `kind == state`, `active_attempt == attempt`, `claim_seq`,
/// `generation == 0`, and `delete_fence == 0`. Any concurrent claim, commit, or
/// delete fails the filter and surfaces cleanly at `collect`. Single-key slices
/// and updates to already-committed or fenced keys keep the `SetPayload` path,
/// which merges metadata into the existing state. Setting omitted fields to null in
/// the same operation as the generation prevents a partial write from retaining an
/// old label.
pub(super) fn commit_operations(
    holding: &[&PreparedPut<'_>],
    states: &HashMap<Uuid, KeyState>,
) -> Vec<PointsUpdateOperation> {
    type CommitKey<'p> = (
        i64,
        Uuid,
        Uuid,
        bool,
        i32,
        Option<&'static str>,
        Option<&'p str>,
        usize,
    );
    let mut fresh_groups: BTreeMap<(i64, Uuid), Vec<PointStruct>> = BTreeMap::new();
    let mut payload_groups: BTreeMap<CommitKey<'_>, (&PreparedPut<'_>, Vec<PointId>)> =
        BTreeMap::new();
    let batch_fresh = holding.len() > 1;
    for put in holding {
        if batch_fresh
            && let Some(state) = states.get(&put.entity)
            && state.generation == 0
            && state.fence == 0
        {
            let mut payload = committed_publication_payload(put);
            payload.extend([
                (KIND.to_owned(), Value::from(STATE_KIND)),
                (ENTITY_ID.to_owned(), Value::from(put.entity.to_string())),
                (CLAIM_SEQ.to_owned(), Value::from(state.claim_seq)),
                (DELETE_FENCE.to_owned(), Value::from(0_i64)),
            ]);
            fresh_groups
                .entry((state.claim_seq, put.attempt))
                .or_default()
                .push(PointStruct::new(
                    point(put.entity),
                    HashMap::<String, Vec<f32>>::new(),
                    payload,
                ));
            continue;
        }
        let key = (
            put.generation.get(),
            put.attempt,
            put.owner.into_inner(),
            put.is_head,
            put.version,
            put.kind.map(memory_kind_text),
            put.schema.as_ref().map(SchemaId::as_str),
            put.vectors.len(),
        );
        payload_groups
            .entry(key)
            .or_insert_with(|| (put, Vec::new()))
            .1
            .push(point(put.entity));
    }
    let mut ops = Vec::new();
    for ((claim_seq, attempt), points) in fresh_groups {
        for chunk in points.chunks(MAX_IDS_PER_FILTER) {
            ops.push(PointsUpdateOperation {
                operation: Some(Operation::Upsert(PointStructList {
                    points: chunk.to_vec(),
                    update_mode: Some(UpdateMode::UpdateOnly as i32),
                    update_filter: Some(Filter::must([
                        is_kind(STATE_KIND),
                        Condition::matches(ACTIVE_ATTEMPT, attempt.to_string()),
                        Condition::matches(CLAIM_SEQ, claim_seq),
                        Condition::matches(GENERATION, 0_i64),
                        Condition::matches(DELETE_FENCE, 0_i64),
                    ])),
                    ..PointStructList::default()
                })),
            });
        }
    }
    for (_, (sample, ids)) in payload_groups {
        let payload = committed_publication_payload(sample);
        for chunk in ids.chunks(MAX_IDS_PER_FILTER) {
            ops.push(set_payload(
                payload.clone(),
                Filter::must([
                    Condition::has_id(chunk.iter().cloned()),
                    is_kind(STATE_KIND),
                    Condition::matches(ACTIVE_ATTEMPT, sample.attempt.to_string()),
                    below(GENERATION, sample.generation),
                    below(DELETE_FENCE, sample.generation),
                ]),
            ));
        }
    }
    ops
}

/// Coalesced chunk collection for `puts` after their slice settles.
///
/// A key that landed on its very first claim (`claim_seq == 1` and committed at
/// this put's own attempt) has never been claimed by any other attempt, so no
/// obsolete chunks can exist and no `DeletePoints` operation is needed. Every
/// other standing groups obsolete chunk deletions by `(generation, attempt)`.
fn collect_operations(
    puts: &[&PreparedPut<'_>],
    standings: &[Standing],
    states: &HashMap<Uuid, KeyState>,
) -> Vec<PointsUpdateOperation> {
    let mut landed: BTreeMap<(i64, Uuid), (Stamp, Vec<Uuid>)> = BTreeMap::new();
    let mut covered: BTreeMap<i64, (Stamp, Vec<Uuid>)> = BTreeMap::new();
    let mut abandoned: BTreeMap<(i64, Uuid), (Stamp, Vec<Uuid>)> = BTreeMap::new();
    for (put, standing) in puts.iter().zip(standings.iter().copied()) {
        match standing {
            Standing::Landed(committed) => {
                if committed == put.attempt
                    && states
                        .get(&put.entity)
                        .is_some_and(|state| state.claim_seq == 1)
                {
                    continue;
                }
                landed
                    .entry((put.generation.get(), committed))
                    .or_insert_with(|| (put.generation, Vec::new()))
                    .1
                    .push(put.entity);
            }
            Standing::Covered => {
                covered
                    .entry(put.generation.get())
                    .or_insert_with(|| (put.generation, Vec::new()))
                    .1
                    .push(put.entity);
            }
            Standing::Open | Standing::Claimed => {
                abandoned
                    .entry((put.generation.get(), put.attempt))
                    .or_insert_with(|| (put.generation, Vec::new()))
                    .1
                    .push(put.entity);
            }
        }
    }
    let mut ops = Vec::new();
    for ((_, committed), (generation, entities)) in landed {
        for chunk in entities.chunks(MAX_IDS_PER_FILTER) {
            let mut filter = Filter::must([
                is_kind(CHUNK_KIND),
                entity_in(chunk),
                at_most(GENERATION, generation),
            ]);
            filter
                .must_not
                .push(Condition::matches(ATTEMPT_ID, committed.to_string()));
            ops.push(delete_points(filter));
        }
    }
    for (_, (generation, entities)) in covered {
        for chunk in entities.chunks(MAX_IDS_PER_FILTER) {
            ops.push(delete_points(Filter::must([
                is_kind(CHUNK_KIND),
                entity_in(chunk),
                at_most(GENERATION, generation),
            ])));
        }
    }
    for ((_, attempt), (generation, entities)) in abandoned {
        for chunk in entities.chunks(MAX_IDS_PER_FILTER) {
            ops.push(delete_points(Filter::must([
                is_kind(CHUNK_KIND),
                entity_in(chunk),
                exactly(GENERATION, generation),
                Condition::matches(ATTEMPT_ID, attempt.to_string()),
            ])));
        }
    }
    ops
}

/// One key's put, checked, the batch index it is sent as and the id of its
/// attempt. An older put of the same key in the batch is folded into it and
/// never sent.
#[derive(Debug)]
pub(super) struct PreparedPut<'a> {
    pub(super) index: usize,
    pub(super) entity: Uuid,
    /// New for every call, so no two attempts share a chunk or a claim.
    pub(super) attempt: Uuid,
    /// Memory kind, absent for Goals.
    pub(super) kind: Option<MemoryKind>,
    /// Schema ID supplied by the publisher, if known.
    pub(super) schema: Option<SchemaId>,
    pub(super) space: EmbeddingSpace,
    owner: OwnerId,
    version: i32,
    pub(super) generation: Stamp,
    is_head: bool,
    pub(super) vectors: &'a [SpaceVector],
    /// The most the put adds to any one request of its slice, in bytes.
    pub(super) cost: usize,
}

impl PreparedPut<'_> {
    pub(super) fn is_memory(&self) -> bool {
        self.kind.is_some()
    }

    /// The memory labels used to narrow a vector search.
    fn class(&self) -> [(&'static str, Option<Value>); 2] {
        [
            (
                MEMORY_KIND,
                self.kind.map(|kind| Value::from(memory_kind_text(kind))),
            ),
            (
                SCHEMA_ID,
                self.schema
                    .as_ref()
                    .map(|schema| Value::from(schema.as_str())),
            ),
        ]
    }

    /// New chunks only need the labels supplied by the publisher.
    fn chunk_class_payload(&self) -> HashMap<String, Value> {
        self.class()
            .into_iter()
            .filter_map(|(field, value)| Some((field.to_owned(), value?)))
            .collect()
    }

    /// Always replace both labels on the state point. An omitted label would leave
    /// the previous generation's value in a merged payload.
    pub(super) fn state_class_payload(&self) -> HashMap<String, Value> {
        self.class()
            .into_iter()
            .map(|(field, value)| (field.to_owned(), value.unwrap_or_else(null)))
            .collect()
    }

    /// The chunks of the put's key whose generation `generations` matches,
    /// narrowed by `rest`.
    fn chunks(&self, generations: Condition, rest: impl IntoIterator<Item = Condition>) -> Filter {
        Filter::must(
            [
                is_kind(CHUNK_KIND),
                Condition::matches(ENTITY_ID, self.entity.to_string()),
                generations,
            ]
            .into_iter()
            .chain(rest),
        )
    }

    /// The put's own chunks, narrowed by `rest`.
    fn own_chunks(&self, rest: impl IntoIterator<Item = Condition>) -> Filter {
        self.chunks(
            exactly(GENERATION, self.generation),
            [Condition::matches(ATTEMPT_ID, self.attempt.to_string())]
                .into_iter()
                .chain(rest),
        )
    }

    fn chunk_id(&self, ordinal: usize) -> PointId {
        point(chunk_point_id(
            self.entity,
            self.generation,
            self.attempt,
            ordinal,
        ))
    }

    /// A reserved chunk's payload: whose attempt it is, and nothing of the
    /// memory, which only a chunk holding its vector carries.
    pub(super) fn shell_payload(&self) -> HashMap<String, Value> {
        HashMap::from([
            (KIND.to_owned(), Value::from(CHUNK_KIND)),
            (ENTITY_ID.to_owned(), Value::from(self.entity.to_string())),
            (GENERATION.to_owned(), Value::from(self.generation.get())),
            (ATTEMPT_ID.to_owned(), Value::from(self.attempt.to_string())),
            (PUBLISHED.to_owned(), Value::from(false)),
            (HAS_VECTOR.to_owned(), Value::from(false)),
        ])
    }

    /// A chunk's payload once its vector is attached: unpublished, with the
    /// metadata a commit sets.
    pub(super) fn chunk_payload(&self) -> HashMap<String, Value> {
        let mut payload = self.shell_payload();
        payload.extend([
            (HAS_VECTOR.to_owned(), Value::from(true)),
            (
                OWNER_ID.to_owned(),
                Value::from(self.owner.into_inner().to_string()),
            ),
            (OWNER_REVISION.to_owned(), Value::from(0_i64)),
            (IS_HEAD.to_owned(), Value::from(self.is_head)),
            (HEAD_REVISION.to_owned(), Value::from(0_i64)),
            (IS_MEMORY.to_owned(), Value::from(self.is_memory())),
        ]);
        payload.extend(self.chunk_class_payload());
        payload
    }

    /// The key's claim, taken for the put's attempt from whichever attempt
    /// held it, where the key's committed generation and fence are both
    /// lower and its claim sequence still holds what `observed`, the state
    /// the put read, held; a key without a state point gets one first.
    /// Every claim raises the sequence, so a copy of this request Qdrant
    /// runs late, after any claim landed, changes nothing.
    pub(super) fn claim(&self, observed: Option<&KeyState>) -> Vec<PointsUpdateOperation> {
        let claims = observed.map_or(0, |state| state.claim_seq);
        let take = set_payload(
            HashMap::from([
                (CLAIM_SEQ.to_owned(), Value::from(claims + 1)),
                (
                    ACTIVE_ATTEMPT.to_owned(),
                    Value::from(self.attempt.to_string()),
                ),
            ]),
            state_of(
                self.entity,
                [
                    Condition::matches(CLAIM_SEQ, claims),
                    below(GENERATION, self.generation),
                    below(DELETE_FENCE, self.generation),
                ],
            ),
        );
        match observed {
            Some(_) => vec![take],
            None => vec![insert_only(vec![skeleton(self.entity)]), take],
        }
    }

    /// The put's chunks without vectors. `InsertOnly` makes only points no
    /// request made before: a reservation never overwrites a chunk.
    pub(super) fn reserve(&self) -> PointsUpdateOperation {
        insert_only(
            (0..self.vectors.len())
                .map(|ordinal| {
                    PointStruct::new(
                        self.chunk_id(ordinal),
                        HashMap::<String, Vec<f32>>::new(),
                        self.shell_payload(),
                    )
                })
                .collect(),
        )
    }

    /// The put's vectors onto its attempt's reserved chunks that hold none
    /// yet, each as the graph searches it, scaled to unit length, and as it
    /// was put, which a search scores. `UpdateOnly` makes no point: where a
    /// delete or another attempt's commit dropped the chunks, nothing is
    /// stored.
    pub(super) fn attach(&self) -> PointsUpdateOperation {
        let points = self
            .vectors
            .iter()
            .enumerate()
            .map(|(ordinal, vector)| {
                PointStruct::new(
                    self.chunk_id(ordinal),
                    HashMap::from([
                        (
                            CHUNK_VECTOR.to_owned(),
                            normalize_for_cosine(vector.values()),
                        ),
                        (RAW_VECTOR.to_owned(), vector.values().to_vec()),
                    ]),
                    self.chunk_payload(),
                )
            })
            .collect();
        PointsUpdateOperation {
            operation: Some(Operation::Upsert(PointStructList {
                points,
                update_mode: Some(UpdateMode::UpdateOnly as i32),
                update_filter: Some(self.own_chunks([Condition::matches(HAS_VECTOR, false)])),
                ..PointStructList::default()
            })),
        }
    }

    /// The put's chunks that hold their vector, published.
    pub(super) fn publish(&self) -> PointsUpdateOperation {
        set_payload(
            HashMap::from([(PUBLISHED.to_owned(), Value::from(true))]),
            self.own_chunks([
                Condition::matches(HAS_VECTOR, true),
                Condition::matches(PUBLISHED, false),
            ]),
        )
    }

    /// The key committed at the put's generation and attempt, its claim
    /// released, where the put's attempt still holds the claim above the
    /// key's committed generation and fence. Revisions restart with the
    /// generation.
    fn commit(&self) -> PointsUpdateOperation {
        set_payload(
            committed_publication_payload(self),
            state_of(
                self.entity,
                [
                    Condition::matches(ACTIVE_ATTEMPT, self.attempt.to_string()),
                    below(GENERATION, self.generation),
                    below(DELETE_FENCE, self.generation),
                ],
            ),
        )
    }

    /// The chunks the put leaves as its key stands at the end: once its
    /// generation is committed, those of older generations and of every
    /// attempt but the committed one; once a newer generation or a fence
    /// covers it, every one up to its generation, as no attempt there can
    /// commit any more and covering never ends; else its own.
    fn collect(&self, standing: Standing) -> PointsUpdateOperation {
        match standing {
            Standing::Landed(committed) => {
                let mut left = self.chunks(at_most(GENERATION, self.generation), []);
                left.must_not
                    .push(Condition::matches(ATTEMPT_ID, committed.to_string()));
                delete_points(left)
            }
            Standing::Covered => {
                delete_points(self.chunks(at_most(GENERATION, self.generation), []))
            }
            Standing::Open | Standing::Claimed => delete_points(self.own_chunks([])),
        }
    }

    /// The most bytes the put adds to one request of its slice.
    fn request_cost(&self) -> usize {
        [
            self.claim(None).iter().map(field_bytes).sum(),
            field_bytes(&self.reserve()),
            field_bytes(&self.attach()),
            field_bytes(&self.publish()),
            field_bytes(&self.commit()),
            [Standing::Landed(self.attempt), Standing::Covered]
                .into_iter()
                .map(|standing| field_bytes(&self.collect(standing)))
                .max()
                .unwrap_or(0),
        ]
        .into_iter()
        .max()
        .unwrap_or(0)
    }
}

/// A key's state point before any write claims it: absent, unclaimed, no
/// claim ever taken, unfenced, without the metadata a commit sets; an
/// attempt field without an attempt holds empty text.
pub(super) fn skeleton(entity: Uuid) -> PointStruct {
    let payload = HashMap::from([
        (KIND.to_owned(), Value::from(STATE_KIND)),
        (ENTITY_ID.to_owned(), Value::from(entity.to_string())),
        (PRESENT.to_owned(), Value::from(false)),
        (GENERATION.to_owned(), Value::from(0_i64)),
        (ACTIVE_ATTEMPT.to_owned(), Value::from("")),
        (COMMITTED_ATTEMPT.to_owned(), Value::from("")),
        (CLAIM_SEQ.to_owned(), Value::from(0_i64)),
        (DELETE_FENCE.to_owned(), Value::from(0_i64)),
        (METADATA_SYNC_PENDING.to_owned(), Value::from(false)),
    ]);
    PointStruct::new(point(entity), HashMap::<String, Vec<f32>>::new(), payload)
}

/// The operations of one delete of `ids` at `fence`, in order: the missing
/// state points, the fence raised, a covered publication and its metadata
/// cleared, the chunks under the fence dropped. Qdrant applies them one by
/// one: a delete stopped after the fence leaves a state every reader takes
/// as absent, and a retry finishes it.
fn delete_operations(ids: &[Uuid], fence: Stamp) -> Vec<PointsUpdateOperation> {
    let states = |covered: Condition| {
        Filter::must([
            Condition::has_id(ids.iter().copied().map(point)),
            is_kind(STATE_KIND),
            covered,
        ])
    };
    vec![
        insert_only(ids.iter().map(|entity| skeleton(*entity)).collect()),
        set_payload(
            HashMap::from([(DELETE_FENCE.to_owned(), Value::from(fence.get()))]),
            states(below(DELETE_FENCE, fence)),
        ),
        set_payload(absent(), states(at_most(GENERATION, fence))),
        // The cleared publication's metadata goes with it.
        delete_payload(&PUBLICATION_FIELDS, states(at_most(GENERATION, fence))),
        delete_points(Filter::must([
            is_kind(CHUNK_KIND),
            entity_in(ids),
            at_most(GENERATION, fence),
        ])),
    ]
}

/// Check every entry of a batch, fold puts of one key into the newest, and
/// group the keys by space.
pub(super) fn prepare<'a>(
    entries: &[VectorPut<'a>],
) -> Result<BTreeMap<SpaceOrder, (EmbeddingSpace, Vec<PreparedPut<'a>>)>, StorageError> {
    // One fresh attempt id per `put_batch`: every key in a space is distinct
    // (`BTreeMap<(SpaceOrder, Uuid), _>`), and chunk ids hash `(entity,
    // generation, attempt, ordinal)`, so sharing the attempt id across
    // distinct entities lets Qdrant coalesce each phase of a slice into one
    // batch operation without ever sharing a chunk or state point.
    let batch_attempt = Uuid::new_v4();
    let mut keys: BTreeMap<(SpaceOrder, Uuid), PreparedPut<'a>> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let generation = Stamp::new(entry.generation, "embedding generation")?;
        let space = entry.checked_space()?.clone();
        if space.model_id().len() > MAX_MODEL_ID_BYTES {
            return Err(StorageError::ConstraintViolation(format!(
                "a model id is at most {MAX_MODEL_ID_BYTES} bytes for the Qdrant index"
            )));
        }
        if entry
            .schema_id
            .as_ref()
            .is_some_and(|schema| schema.as_str().len() > MAX_SCHEMA_ID_BYTES)
        {
            return Err(StorageError::ConstraintViolation(format!(
                "a schema id is at most {MAX_SCHEMA_ID_BYTES} bytes for the Qdrant index"
            )));
        }
        if entry
            .vectors
            .iter()
            .any(|vector| vector.values().iter().any(|value| !value.is_finite()))
        {
            return Err(StorageError::ConstraintViolation(
                "embedding chunks must contain finite values".into(),
            ));
        }
        if entry.vectors.len() * space.dim().width() > MAX_UPSERT_COMPONENTS {
            return Err(StorageError::ConstraintViolation(format!(
                "an embedding holds at most {MAX_UPSERT_COMPONENTS} components for the Qdrant index"
            )));
        }
        let mut put = PreparedPut {
            index,
            entity: entry.entity.entity_id(),
            attempt: batch_attempt,
            kind: match entry.entity {
                EmbeddableEntityRef::Memory { kind, .. } => Some(kind),
                EmbeddableEntityRef::Goal(_) => None,
            },
            schema: entry.schema_id.clone(),
            space,
            owner: entry.owner,
            version: entry.version,
            generation,
            is_head: entry.is_head,
            vectors: entry.vectors,
            cost: 0,
        };
        put.cost = put.request_cost();
        if put.cost > MAX_REQUEST_BYTES - REQUEST_FRAME_BYTES {
            return Err(StorageError::ConstraintViolation(format!(
                "an embedding's requests to the Qdrant index are at most {MAX_REQUEST_BYTES} bytes"
            )));
        }
        // A lower generation of the same key could never land after the
        // higher one, so the batch sends the newest put of each key.
        match keys.entry((space_order(&put.space), put.entity)) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(put);
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                if put.generation > slot.get().generation {
                    slot.insert(put);
                }
            }
        }
    }
    let mut spaces: BTreeMap<SpaceOrder, (EmbeddingSpace, Vec<PreparedPut<'a>>)> = BTreeMap::new();
    for ((order, _), put) in keys {
        spaces
            .entry(order)
            .or_insert_with(|| (put.space.clone(), Vec::new()))
            .1
            .push(put);
    }
    Ok(spaces)
}

/// A space's puts cut into slices of at most [`MAX_SLICE_ENTRIES`] keys
/// whose costs fit one request together. Every put fits a slice alone, as
/// [`prepare`] checked.
pub(super) fn slices(puts: &[PreparedPut<'_>]) -> Vec<Range<usize>> {
    let budget = MAX_REQUEST_BYTES - REQUEST_FRAME_BYTES;
    let mut slices = Vec::new();
    let mut start = 0;
    while start < puts.len() {
        let (mut end, mut bytes) = (start, 0);
        while end < puts.len()
            && (end == start
                || (end - start < MAX_SLICE_ENTRIES && bytes + puts[end].cost <= budget))
        {
            bytes += puts[end].cost;
            end += 1;
        }
        slices.push(start..end);
        start = end;
    }
    slices
}

/// The batch indices no request carried: every index outside `dispatched`,
/// which holds the index each sent put was given.
pub(super) fn unsent(entries: usize, dispatched: &BTreeSet<usize>) -> Vec<usize> {
    (0..entries)
        .filter(|index| !dispatched.contains(index))
        .collect()
}

/// Qdrant 1.20.2 clears a field set to null in a merge and stores null on upsert.
/// Its `is_empty` condition matches both.
fn null() -> Value {
    Value {
        kind: Some(qdrant_client::qdrant::value::Kind::NullValue(0)),
    }
}

fn space_payload(space: &EmbeddingSpace) -> HashMap<String, Value> {
    HashMap::from([
        (MODEL_ID.to_owned(), Value::from(space.model_id())),
        (
            DIM.to_owned(),
            Value::from(i64::try_from(space.dim().width()).unwrap_or(i64::MAX)),
        ),
    ])
}
