//! [`QdrantVectorIndex`]: the [`VectorIndex`] port over Qdrant.
//!
//! Every write is a sequence of requests, each of which Qdrant applies to a
//! point atomically and checks itself, so any interleaving of writers in any
//! number of processes ends where the ledger's rules end:
//!
//! - A put of generation `G` (`Proxiima.Search.putLands`) runs as an attempt
//!   with an id of its own. It claims the key for that attempt where the
//!   key's committed generation and fence are both lower, whichever attempt
//!   held the claim before, so a claim a stopped writer left never blocks a
//!   later put, and only where the key's claim sequence still holds what the
//!   put read before it claimed: each claim raises it, so a copy of a claim
//!   request Qdrant runs late, as one the client sent again, lands nowhere,
//!   and an attempt never takes back a claim it lost. It then reserves its
//!   chunks without vectors (`InsertOnly`) under ids no other attempt
//!   shares; reads the key back, stopping where its attempt no longer holds
//!   the claim; attaches the vectors with `UpdateOnly` to its own attempt's
//!   reserved chunks only, so a delete or another attempt that removed them
//!   leaves no vector behind; publishes them; and commits `G` with its
//!   attempt only where the key's `active_attempt` is still that attempt,
//!   under the fence. The read is no lock: an attempt can lose its claim
//!   after it and still attach its vectors to its own reservations that
//!   remain, which its failed commit drops, or `entries` once its writer
//!   stopped there. The commit's condition is what keeps an attempt that
//!   lost its claim from ever becoming visible. The committed publication
//!   and its chunks stay as they are until then, and only after the commit
//!   are the older chunks and every other attempt's chunks of `G` dropped. A
//!   put that a newer generation or a fence covers drops every chunk of its
//!   key up to `G`, a reservation an attempt that lost made included; one
//!   whose generation another attempt committed drops the chunks that
//!   publication leaves; both succeed. One whose claim another writer took
//!   before it committed drops its own chunks and fails as retryable, never
//!   silently. A retry is a new attempt. A reservation holds no metadata
//!   until its vector is attached.
//! - A delete (`Proxiima.Search.deleteRemoves`) inserts any missing state
//!   point, raises the fence, clears a covered publication and its
//!   metadata, and drops the chunks under the fence. A put above the fence
//!   keeps its claim. Qdrant applies a batch's operations one by one, so a
//!   delete can stop after it raised the fence and before it cleared the
//!   publication: every reader takes a state whose fence reaches its
//!   generation as absent, whatever it still holds, no metadata update
//!   lands on it, and a retried delete or a newer put finishes it.
//! - An owner or head update (`Proxiima.Search.metadataLands`) lands on the
//!   state of a present key at the exact generation and marks it unsynced;
//!   the chunks then copy what the state holds, and the mark is cleared
//!   where the state still holds what was copied.
//! - `entries` checks each collection it lists as a write does, then drops a
//!   bounded number of its chunks, published or not, reading on from where
//!   the last call stopped: those of an attempt another put displaced or a
//!   fence reached, which can commit no more. The chunks of the attempt
//!   that holds its key's claim stay, as that attempt may still commit: a
//!   writer that stopped for good while it held the claim leaves them until
//!   another put of the key takes the claim or a delete fences the
//!   generation. A store sends one or the other for the put that failed,
//!   as its index debt is paid. It lists a key only while every chunk of
//!   its committed publication is there; one short of a chunk, which no
//!   search ranks, is withdrawn where the key's state still holds it, its
//!   fence and claim kept, so the store's sweep has it embedded again.
//!
//! Every point request goes through [`Points`]: each update is sent once,
//! as the client's own calls send a failed request again and a copy Qdrant
//! applies late would run out of turn, and each reply is decoded up to
//! [`MAX_RESPONSE_BYTES`]. A failed update is unavailable, and the store's
//! retry is a new attempt.
//!
//! Every write asks for strong ordering, and goes only into a collection
//! listed under the space's name, never one an alias of that name points
//! to, whose every shard is one active replica on the server that answered;
//! a search reads only such a collection too. Each operation on a space
//! checks that once, before its first request: a preflight, not a lock.
//!
//! A search finds candidates through Qdrant's quantized HNSW graph, but
//! admits each memory by its state and scores it exactly: a key counts only
//! while its state is present and matches the filter, and is then scored
//! against every chunk of its committed publication, read whole, as many as
//! its state counts, by the components each was put with: its best chunk's
//! cosine, summed here in `f64` as the reference sums it, never in Qdrant's
//! `f32`, where cancelling terms can hide a small positive one, and never
//! from components scaled to unit length, whose rounding can lift an exact
//! zero above it; so is an unsynced key whatever its
//! chunks' metadata, and a key the filter admits that no chunk ranked
//! before it is listed at zero. Which memories the search reads is the
//! graph's shortlist, approximate as the graph is, read on past every short
//! answer until one comes back empty or `window` memories read outscore
//! the weakest of an answer that held every group asked for, both exactly
//! and in the score the graph shortlisted them at, so memories the graph
//! ties at that weakest score are all read, up to a cap past which the
//! search fails; the score, order and cutoff among the memories read are
//! exact.
//! Where fewer than `window` of them score above
//! zero, the search scores every memory the filter admits exactly before it
//! lists one at zero, and the page is exact over all of them. A key whose
//! committed publication changed before it was read whole is read again and
//! scored by the one it now holds; one never scores by part of its chunks,
//! or zero for want of them.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::ops::{ControlFlow, Range};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use prost::Message;
use proxiima_core::storage_ports::{
    CandidateBound, VectorCandidate, VectorCandidateFilter, VectorCandidatePage, VectorEntry,
    VectorEntryPage, VectorIndex, VectorKey, VectorMetadataTarget, VectorPut, VectorPutBatchError,
};
use proxiima_core::verbs::query::SupersessionStatus;
use proxiima_core::{
    EmbeddableEntityRef, EmbeddingDim, EmbeddingSpace, MemoryId, OwnerId, SpaceVector, StorageError,
};
use qdrant_client::Qdrant;
use qdrant_client::qdrant::points_update_operation::{
    DeletePayload, DeletePoints, Operation, PointStructList, SetPayload,
};
use qdrant_client::qdrant::with_vectors_selector::SelectorOptions;
use qdrant_client::qdrant::{
    CollectionClusterInfoResponse, CollectionInfo, Condition, Filter, GetPointsBuilder, PointId,
    PointStruct, PointsUpdateOperation, QuantizationSearchParamsBuilder, QueryPointGroupsBuilder,
    Range as Bounds, RetrievedPoint, ScrollPointsBuilder, SearchParamsBuilder,
    UpdateBatchPointsBuilder, UpdateMode, Value, VectorsSelector,
};
use uuid::Uuid;

use crate::cosine::{cosine, normalize_for_cosine};
use crate::error::{is_not_found, unavailable};
use crate::layout::{
    ACTIVE_ATTEMPT, ATTEMPT_ID, CHUNK_COUNT, CHUNK_KIND, CHUNK_VECTOR, CLAIM_SEQ,
    COMMITTED_ATTEMPT, CollectionPrefix, DELETE_FENCE, DIM, ENTITY_ID, GENERATION, HAS_VECTOR,
    HEAD_REVISION, IS_HEAD, IS_MEMORY, KIND, METADATA_SYNC_PENDING, MODEL_ID, OWNER_ID,
    OWNER_REVISION, PRESENT, PUBLISHED, RAW_VECTOR, STATE_KIND, Stamp, VERSION, chunk_point_id,
    collection_dim, space_collection, store_prefix,
};
use crate::locks::KeyLocks;
use crate::points::{MAX_RESPONSE_BYTES, Points};
use crate::replies::{self, Committed, Eligible, Hit, KeyState, Publication, Shortlisted, corrupt};
use crate::{DeploymentMode, QdrantConfigError, QdrantVectorIndexConfig, schema};

/// How many quantized candidates a search scores per wanted hit before it
/// rescores them with the stored `f32` vectors.
const OVERSAMPLING: f64 = 2.0;
/// What one request to Qdrant encodes to at most: inside the vector index
/// request budget and Qdrant's own request limit of 32 MiB.
const MAX_REQUEST_BYTES: usize = 24 << 20;
const _: () = assert!(MAX_REQUEST_BYTES <= proxiima_core::ledger!(Proxiima.Search.vectorBodyBytes));
/// What a request costs beside its operations: the collection name, its
/// flags and framing.
const REQUEST_FRAME_BYTES: usize = 1024;
/// Chunk components one entry holds at most (8 MiB of `f32`).
const MAX_UPSERT_COMPONENTS: usize = 1 << 21;
/// The most chunks those components make: chunks of the narrowest width,
/// and so the most chunks any publication has.
pub(crate) const MAX_CHUNKS_PER_REQUEST: usize =
    MAX_UPSERT_COMPONENTS / EmbeddingDim::ALL[0].width();
/// What a chunk point costs on the wire beside its components, at most: its
/// id, payload and framing.
const CHUNK_OVERHEAD_BYTES: usize = 512;
// The vectors of the largest entry fit one request: each chunk carries its
// components twice, as the graph searches them and as they were put.
const _: () = assert!(
    2 * MAX_UPSERT_COMPONENTS * size_of::<f32>() + MAX_CHUNKS_PER_REQUEST * CHUNK_OVERHEAD_BYTES
        <= MAX_REQUEST_BYTES - REQUEST_FRAME_BYTES
);
/// What a search's own filter encodes to at most: the rest of a request is
/// the query and the memories it has already resolved.
const MAX_FILTER_BYTES: usize = MAX_REQUEST_BYTES / 2;
/// Keys one put slice lands together: its state requests stay small.
const MAX_SLICE_ENTRIES: usize = 256;
/// Operations one batch update carries at most.
const MAX_OPS_PER_BATCH: usize = 256;
/// Ids one point lookup asks for at most.
const MAX_IDS_PER_GET: usize = 512;
/// Ids one filter condition names at most.
const MAX_IDS_PER_FILTER: usize = 512;
/// The widest search window: the store's semantic scan cap.
const MAX_NEAREST_WINDOW: u32 = proxiima_core::ledger!(Proxiima.Search.semanticScanCap);
/// The most groups a search reads to rank every memory tied at the cutoff,
/// and the most unsynced keys it scores apart.
const MAX_TIE_GROUPS: u64 = 1 << 15;
/// Points one scroll page reads at most.
const SCROLL_PAGE: u32 = 1000;
/// What one page of points is sized to stay under, by estimate.
const MAX_REPLY_BYTES: usize = 4 << 20;
// A page the estimates size is decoded with room to spare: a point reply
// past the decoder's limit is refused.
const _: () = assert!(2 * MAX_REPLY_BYTES <= MAX_RESPONSE_BYTES);
/// The longest model id a put stores, in bytes: every state point holds
/// its key's.
const MAX_MODEL_ID_BYTES: usize = 1024;
/// What a state point costs in a reply beside its model id, at most.
const STATE_OVERHEAD_BYTES: usize = 1024;
// A page of state points fits a reply.
const _: () =
    assert!(SCROLL_PAGE as usize * (MAX_MODEL_ID_BYTES + STATE_OVERHEAD_BYTES) <= MAX_REPLY_BYTES);
/// The most state points a search's zero band reads: past them the search
/// fails rather than hold its caller.
const MAX_ZERO_BAND_SCANNED: usize = 32_768;
/// How often a search scores a memory again, or `entries` checks a key
/// again, whose committed publication changed under it before it gives up.
const MAX_RESCORES: usize = 3;
/// Chunks one `entries` call reads from a collection at most, and so drops
/// at most.
const MAX_SWEPT_CHUNKS: u32 = 64;
/// How often a put claims its key once more where another writer's claim
/// changed the state it read first.
const MAX_CLAIM_ROUNDS: usize = 3;

/// A store's [`VectorIndex`] in Qdrant.
///
/// Built without a network call; the server's version is checked before
/// the first write, and a space's collection is made on the first write to
/// it where the [`DeploymentMode`] says the index makes its collections,
/// and checked once per operation on the space, before its first request.
/// One index serves one store number, so several stores share a Qdrant
/// server under one prefix; the collections
/// of its store are its own, and are replaced under the same name only
/// while no writer runs. The collection layout is in the
/// [`layout`](crate::layout) module.
pub struct QdrantVectorIndex {
    /// Every request but a point request, whose reply the client decodes
    /// at any size, and which it may send again.
    client: Qdrant,
    /// Point requests, each sent once, each reply held to a size.
    points: Points,
    prefix: CollectionPrefix,
    store_number: u16,
    hnsw_ef: u64,
    /// What one request, and a search's zero band, may take.
    timeout: Duration,
    deployment: DeploymentMode,
    /// Whether the server answered a version this index can run against.
    server_checked: AtomicBool,
    locks: KeyLocks,
    /// Where the next reservation sweep of each collection reads on from;
    /// a collection swept to its end has no entry.
    sweeps: Mutex<HashMap<String, Uuid>>,
}

impl std::fmt::Debug for QdrantVectorIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QdrantVectorIndex")
            .field("prefix", &self.prefix)
            .field("store_number", &self.store_number)
            .field("hnsw_ef", &self.hnsw_ef)
            .finish_non_exhaustive()
    }
}

/// The points between the requests of a put slice, in order. A test pauses
/// or stops a put at one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Seam {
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
    /// The index of store `store_number` as `config` describes it.
    ///
    /// # Errors
    ///
    /// [`QdrantConfigError`] when the client cannot be built from the URL.
    pub fn new(
        config: &QdrantVectorIndexConfig,
        store_number: u16,
    ) -> Result<Self, QdrantConfigError> {
        let client = Qdrant::from_url(&config.url)
            .timeout(config.timeout)
            .connect_timeout(config.timeout)
            .api_key(config.api_key.clone())
            // The version check runs a blocking request and prints to stdout;
            // `check_server` checks the version itself.
            .skip_compatibility_check()
            .build()
            .map_err(|_| QdrantConfigError("the Qdrant client cannot be built".into()))?;
        let points = Points::new(&client.config)?;
        Ok(Self {
            client,
            points,
            prefix: config.collection_prefix.clone(),
            store_number,
            hnsw_ef: config.hnsw_ef,
            timeout: config.timeout,
            deployment: config.deployment,
            server_checked: AtomicBool::new(false),
            locks: KeyLocks::default(),
            sweeps: Mutex::default(),
        })
    }

    fn collection(&self, space: &EmbeddingSpace) -> String {
        space_collection(&self.prefix, self.store_number, space)
    }

    /// Refuse a server older than [`schema::MIN_SERVER`], once per index.
    async fn check_server(&self) -> Result<(), StorageError> {
        if self.server_checked.load(Ordering::Acquire) {
            return Ok(());
        }
        let reply = self
            .client
            .health_check()
            .await
            .map_err(|error| unavailable("version check", &error))?;
        schema::check_server(&reply.version)?;
        self.server_checked.store(true, Ordering::Release);
        Ok(())
    }

    /// Find `collection` made, or make it where the index makes its
    /// collections, checked as [`Self::verify_existing`] checks it, before a
    /// write into it. Racing makers are fine: a collection another process
    /// made counts once it passes the check.
    async fn ensure(&self, collection: &str, dim: EmbeddingDim) -> Result<(), StorageError> {
        if self.verify_existing(collection, dim).await? {
            return Ok(());
        }
        match self.deployment {
            DeploymentMode::Standalone => {}
            DeploymentMode::PreProvisioned => {
                return Err(StorageError::Unavailable(
                    "qdrant collection is not provisioned: the operator makes each one".into(),
                ));
            }
        }
        let made = self
            .client
            .create_collection(schema::create_request(collection, dim))
            .await;
        if self.verify_existing(collection, dim).await? {
            return Ok(());
        }
        Err(match made {
            Err(error) => unavailable("create collection", &error),
            Ok(_) => {
                StorageError::Unavailable("qdrant collection was dropped as it was made".into())
            }
        })
    }

    /// Check `collection` before a write into it: `false` when it is not
    /// there. It is read as [`Self::inspect`] reads it before anything is
    /// added; then the missing payload indexes are added and the whole
    /// collection is checked again. Every operation on a space reads the
    /// collection afresh, once before its first request, so one replaced
    /// since the last operation is refused too, as a defence:
    /// the collections under the store's prefix are this index's alone, and
    /// one is dropped and made again under its name only while no writer
    /// runs.
    async fn verify_existing(
        &self,
        collection: &str,
        dim: EmbeddingDim,
    ) -> Result<bool, StorageError> {
        let Some(info) = self.inspect(collection, dim).await? else {
            return Ok(false);
        };
        let missing = schema::missing_indexes(&info);
        if missing.is_empty() {
            return Ok(true);
        }
        for (field, kind) in missing {
            self.client
                .create_field_index(schema::index_request(collection, field, kind))
                .await
                .map_err(|error| unavailable("create payload index", &error))?;
        }
        let info = self.own_collection(collection).await?.ok_or_else(|| {
            StorageError::Unavailable("qdrant collection was dropped as it was checked".into())
        })?;
        schema::check_collection(&info, dim)?;
        Ok(true)
    }

    /// Read `collection` without changing it: `None` when it is not there.
    /// The server's version, then that the name is a collection of its own
    /// ([`Self::own_collection`]), the collection's vector, graph,
    /// quantization, strict mode, every payload index there
    /// ([`schema::check_existing`]) and where its shards are
    /// ([`schema::check_placement`]) are checked, and anything else is
    /// refused.
    async fn inspect(
        &self,
        collection: &str,
        dim: EmbeddingDim,
    ) -> Result<Option<CollectionInfo>, StorageError> {
        self.check_server().await?;
        let Some(info) = self.own_collection(collection).await? else {
            return Ok(None);
        };
        schema::check_existing(&info, dim)?;
        let Some(cluster) = self.cluster_info(collection).await? else {
            return Ok(None);
        };
        schema::check_placement(&cluster)?;
        Ok(Some(info))
    }

    async fn collection_info(
        &self,
        collection: &str,
    ) -> Result<Option<CollectionInfo>, StorageError> {
        replies::collection_info(self.client.collection_info(collection).await)
    }

    /// `collection`'s description where the name is a collection of its
    /// own; `None` when nothing is there. Qdrant resolves an alias in every
    /// request but the listing of collections, so a name that is an alias
    /// would read and write the collection it points to, another store's
    /// among them: it is refused. The collection is read before it is
    /// looked up in the listing, so one another writer makes meanwhile
    /// counts as there.
    async fn own_collection(
        &self,
        collection: &str,
    ) -> Result<Option<CollectionInfo>, StorageError> {
        let Some(info) = self.collection_info(collection).await? else {
            return Ok(None);
        };
        let listed = self
            .client
            .list_collections()
            .await
            .map_err(|error| unavailable("list collections", &error))?;
        if listed
            .collections
            .iter()
            .any(|listed| listed.name == collection)
        {
            Ok(Some(info))
        } else {
            Err(StorageError::Unavailable(
                "qdrant collection name is an alias of another collection".into(),
            ))
        }
    }

    async fn cluster_info(
        &self,
        collection: &str,
    ) -> Result<Option<CollectionClusterInfoResponse>, StorageError> {
        match self.client.collection_cluster_info(collection).await {
            Ok(cluster) => Ok(Some(cluster)),
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(unavailable("collection cluster info", &error)),
        }
    }

    /// Apply `operations` to `collection` in order, as few requests as fit
    /// [`MAX_OPS_PER_BATCH`] and [`MAX_REQUEST_BYTES`], each strongly
    /// ordered, and wait for each to complete. Each request is sent once
    /// ([`Points`]): a failed one may still be applied, wholly or in
    /// part, and the caller's retry starts over. Qdrant applies a request's
    /// operations one by one, not as one: a failure may leave the first of
    /// them applied.
    async fn update(
        &self,
        collection: &str,
        operation: &str,
        operations: Vec<PointsUpdateOperation>,
    ) -> Result<(), StorageError> {
        let mut operations = operations.into_iter().peekable();
        while operations.peek().is_some() {
            let mut batch = Vec::new();
            let mut bytes = REQUEST_FRAME_BYTES;
            while let Some(next) = operations.next_if(|next| {
                batch.is_empty()
                    || (batch.len() < MAX_OPS_PER_BATCH
                        && bytes + field_bytes(next) <= MAX_REQUEST_BYTES)
            }) {
                bytes += field_bytes(&next);
                batch.push(next);
            }
            let expected = batch.len();
            let request = UpdateBatchPointsBuilder::new(collection, batch)
                .wait(true)
                .ordering(schema::strong())
                .build();
            within_budget(&request)?;
            // Sent once: a copy the client sent again could land after a
            // write it raced.
            let response = self
                .points
                .update_batch(request)
                .await
                .map_err(|error| unavailable(operation, &error))?;
            replies::completed(&response, expected)?;
        }
        Ok(())
    }

    /// The state each of `entities` holds in `collection`; a key without a
    /// state point is absent.
    async fn states(
        &self,
        collection: &str,
        operation: &str,
        entities: impl IntoIterator<Item = Uuid>,
    ) -> Result<HashMap<Uuid, KeyState>, StorageError> {
        let entities: Vec<Uuid> = entities
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut states = HashMap::with_capacity(entities.len());
        for ids in entities.chunks(MAX_IDS_PER_GET) {
            let requested: BTreeSet<Uuid> = ids.iter().copied().collect();
            let request = GetPointsBuilder::new(
                collection,
                ids.iter().copied().map(point).collect::<Vec<_>>(),
            )
            .with_payload(true)
            .with_vectors(false)
            .build();
            within_budget(&request)?;
            let response = self
                .points
                .get(request)
                .await
                .map_err(|error| unavailable(operation, &error))?;
            states.extend(replies::key_states(&response.result, &requested)?);
        }
        Ok(states)
    }

    /// Where each of `puts` stands, read from its key's state.
    /// Store `entries` (`Proxiima.Search.putLands`), stopping wherever
    /// `seam` breaks. Each entry's index is recorded as dispatched right
    /// before the first request that carries it, so a failure names as
    /// unsent exactly the entries no request carried. A slice in which
    /// another writer took a put's claim before it committed ends the batch
    /// as retryable once the slice is settled.
    async fn put_batch_with<F, Fut>(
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
    async fn put_slice<F, Fut>(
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
    async fn set_metadata(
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

    /// Up to `limit` memories outside `excluded` whose best published chunk
    /// on the graph's quantized shortlist scores above zero, by that chunk;
    /// `None` when the space has no collection. The shortlist is
    /// approximate: a memory's stronger chunk may miss it while its weaker
    /// one made it, which [`Self::admit`] scores every chunk for, and a
    /// memory the graph does not reach misses it altogether. Qdrant may
    /// answer fewer groups than `limit` while more remain, as where its
    /// grouping runs out of rounds, so only an empty answer says none is
    /// left. No payload is asked for: the key's state names what ranks.
    async fn groups(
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
    /// collection. The chunks are read with those components, as many per
    /// page as fit [`MAX_REPLY_BYTES`]: a page may come after another
    /// writer dropped the chunks a key had left, so a key that was read
    /// short is never scored by the chunks read.
    async fn committed_scores(
        &self,
        search: &Search<'_>,
        keys: &[(Uuid, Committed)],
    ) -> Result<Option<HashMap<Uuid, f32>>, StorageError> {
        let width = search.space.dim().width();
        let max_chunks = MAX_UPSERT_COMPONENTS / width;
        let page = (MAX_REPLY_BYTES / (width * size_of::<f32>() + CHUNK_OVERHEAD_BYTES))
            .clamp(1, MAX_IDS_PER_GET);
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
            .with_payload(true)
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
    async fn admit(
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
    /// band was read: unless the query is zero, every memory is scored by
    /// its committed chunks as [`Self::exact_hits`] scores it, and the best
    /// `window` above zero are answered apart with their scores. The band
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
            if search.is_zero() {
                for (entity, committed) in unscored {
                    band.push(Hit {
                        entity,
                        score: 0.0,
                        publication: committed.publication,
                        graph_score: None,
                    });
                }
            } else {
                let order: Vec<Uuid> = unscored.iter().map(|(entity, _)| *entity).collect();
                let Some(mut hits) = self.exact_hits(search, unscored).await? else {
                    return Ok(None);
                };
                // In id order, as the page came: the zero band keeps the
                // largest ids.
                for entity in order {
                    if let Some(hit) = hits.remove(&entity) {
                        band.push(hit);
                    }
                }
            }
            match next {
                Some(next) => offset = Some(next),
                None => return Ok(Some(band)),
            }
        }
    }

    /// One page of the points `filter` matches from `offset`, each chunk's
    /// components as they were put too `with_raw`, checked as
    /// [`replies::scroll_page`] checks it, and the next offset; `None` when
    /// the collection is not there.
    async fn scroll(
        &self,
        collection: &str,
        filter: &Filter,
        limit: u32,
        offset: Option<Uuid>,
        with_raw: bool,
        operation: &str,
    ) -> Result<Option<(Vec<RetrievedPoint>, Option<Uuid>)>, StorageError> {
        let vectors = if with_raw {
            SelectorOptions::Include(VectorsSelector {
                names: vec![RAW_VECTOR.to_owned()],
            })
        } else {
            SelectorOptions::Enable(false)
        };
        let mut request = ScrollPointsBuilder::new(collection)
            .filter(filter.clone())
            .limit(limit)
            .with_payload(true)
            .with_vectors(vectors);
        if let Some(offset) = offset {
            request = request.offset(point(offset));
        }
        let request = request.build();
        within_budget(&request)?;
        let response = match self.points.scroll(request).await {
            Ok(response) => response,
            Err(error) if is_not_found(&error) => return Ok(None),
            Err(error) => return Err(unavailable(operation, &error)),
        };
        if response.result.len() > limit as usize {
            return Err(corrupt("scroll page size"));
        }
        let (_, next) =
            replies::scroll_page(&response.result, offset, response.next_page_offset.as_ref())?;
        Ok(Some((response.result, next)))
    }

    /// Rank the memories `filter` admits for `query`, running `pause` at
    /// each [`Pause`]: a test changes a key there.
    async fn nearest_with<F, Fut>(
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
    fn listed(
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
    /// finds its head without an entry and has it embedded again; the next
    /// sweep drops the chunks it left. A key whose publication changed
    /// before it was withdrawn is read again and listed by what it now
    /// holds, up to [`MAX_RESCORES`] times.
    async fn whole(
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

#[async_trait::async_trait]
impl VectorIndex for QdrantVectorIndex {
    fn validate_put_batch(&self, entries: &[VectorPut<'_>]) -> Result<(), StorageError> {
        prepare(entries).map(drop)
    }

    async fn put_batch(&self, entries: &[VectorPut<'_>]) -> Result<(), VectorPutBatchError> {
        self.put_batch_with(entries, |_| std::future::ready(ControlFlow::Continue(())))
            .await
    }

    async fn delete(&self, keys: &[VectorKey], fence: i64) -> Result<(), StorageError> {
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

    async fn set_owner(
        &self,
        targets: &[VectorMetadataTarget],
        owner: OwnerId,
        revision: i64,
    ) -> Result<(), StorageError> {
        self.set_metadata(targets, revision, Metadata::Owner(owner))
            .await
    }

    async fn set_head(
        &self,
        targets: &[VectorMetadataTarget],
        is_head: bool,
        revision: i64,
    ) -> Result<(), StorageError> {
        self.set_metadata(targets, revision, Metadata::Head(is_head))
            .await
    }

    async fn nearest(
        &self,
        filter: &VectorCandidateFilter,
        query: &SpaceVector,
        window: u32,
    ) -> Result<VectorCandidatePage, StorageError> {
        self.nearest_with(filter, query, window, |_| std::future::ready(()))
            .await
    }

    async fn entries(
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
}

/// One `nearest` call: where it searches, what it may rank and for what.
struct Search<'s> {
    collection: String,
    space: &'s EmbeddingSpace,
    eligible: Eligible,
    /// The chunk points that may rank a memory.
    chunks: Filter,
    /// The state points of the memories that may be ranked.
    states: Filter,
    /// The query, scaled to unit length, as the graph searches it.
    query: Vec<f32>,
    /// The query as it was given, as every memory is scored against it.
    exact: &'s [f32],
    window: usize,
}

impl Search<'_> {
    /// Whether the query is zero, which scores zero against every chunk.
    fn is_zero(&self) -> bool {
        self.query.iter().all(|value| *value == 0.0)
    }
}

/// The points of a search where a test changes a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pause {
    /// Once the positive band is read, before the zero band is.
    Bands,
    /// Each time the zero band read a page of states, before it scores it.
    Rescore,
}

/// What a search's zero band read, held to its work budget.
#[derive(Debug)]
struct ZeroBand {
    /// The largest ids of the memories scoring zero, ascending, each with
    /// its generation.
    zero: VecDeque<(Uuid, i64)>,
    needed: usize,
    /// Whether more memories scored zero.
    more: bool,
    /// The best memories the positive band did not read that score above
    /// zero: at most `2 * window`, ranked down to `window` as they come.
    late: Vec<Hit>,
    window: usize,
    /// Whether more memories than `late` holds scored above zero.
    more_late: bool,
    /// State points read so far.
    scanned: usize,
}

impl ZeroBand {
    fn new(needed: usize, window: usize) -> Self {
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
    fn read(&mut self, points: usize) -> Result<(), StorageError> {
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
    fn push(&mut self, hit: Hit) {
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

/// The comparable part of a space, to group work by it in a fixed order.
type SpaceOrder = (String, EmbeddingDim);

fn space_order(space: &EmbeddingSpace) -> SpaceOrder {
    (space.model_id().to_owned(), space.dim())
}

#[derive(Debug, Clone, Copy)]
enum Metadata {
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
    fn mark(self, entity: Uuid, generation: Stamp, revision: Stamp) -> PointsUpdateOperation {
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
fn abandoned(state: Option<&KeyState>, reserved: Publication) -> bool {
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
        (IS_MEMORY.to_owned(), Value::from(put.is_memory)),
        (
            CHUNK_COUNT.to_owned(),
            Value::from(i64::try_from(put.vectors.len()).unwrap_or(i64::MAX)),
        ),
        (METADATA_SYNC_PENDING.to_owned(), Value::from(false)),
    ]);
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
/// and updates to already-committed or fenced keys keep the `SetPayload` path.
fn commit_operations(
    holding: &[&PreparedPut<'_>],
    states: &HashMap<Uuid, KeyState>,
) -> Vec<PointsUpdateOperation> {
    type CommitKey = (i64, Uuid, Uuid, bool, i32, bool, usize);
    let mut fresh_groups: BTreeMap<(i64, Uuid), Vec<PointStruct>> = BTreeMap::new();
    let mut payload_groups: BTreeMap<CommitKey, (&PreparedPut<'_>, Vec<PointId>)> = BTreeMap::new();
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
            put.is_memory,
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
struct PreparedPut<'a> {
    index: usize,
    entity: Uuid,
    /// New for every call, so no two attempts share a chunk or a claim.
    attempt: Uuid,
    is_memory: bool,
    space: EmbeddingSpace,
    owner: OwnerId,
    version: i32,
    generation: Stamp,
    is_head: bool,
    vectors: &'a [SpaceVector],
    /// The most the put adds to any one request of its slice, in bytes.
    cost: usize,
}

impl PreparedPut<'_> {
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
    fn shell_payload(&self) -> HashMap<String, Value> {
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
    fn chunk_payload(&self) -> HashMap<String, Value> {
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
            (IS_MEMORY.to_owned(), Value::from(self.is_memory)),
        ]);
        payload
    }

    /// The key's claim, taken for the put's attempt from whichever attempt
    /// held it, where the key's committed generation and fence are both
    /// lower and its claim sequence still holds what `observed`, the state
    /// the put read, held; a key without a state point gets one first.
    /// Every claim raises the sequence, so a copy of this request Qdrant
    /// runs late, after any claim landed, changes nothing.
    fn claim(&self, observed: Option<&KeyState>) -> Vec<PointsUpdateOperation> {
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
    fn reserve(&self) -> PointsUpdateOperation {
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
    fn attach(&self) -> PointsUpdateOperation {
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
    fn publish(&self) -> PointsUpdateOperation {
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
        let mut payload = space_payload(&self.space);
        payload.extend([
            (PRESENT.to_owned(), Value::from(true)),
            (GENERATION.to_owned(), Value::from(self.generation.get())),
            (
                COMMITTED_ATTEMPT.to_owned(),
                Value::from(self.attempt.to_string()),
            ),
            (ACTIVE_ATTEMPT.to_owned(), Value::from("")),
            (
                OWNER_ID.to_owned(),
                Value::from(self.owner.into_inner().to_string()),
            ),
            (OWNER_REVISION.to_owned(), Value::from(0_i64)),
            (IS_HEAD.to_owned(), Value::from(self.is_head)),
            (HEAD_REVISION.to_owned(), Value::from(0_i64)),
            (VERSION.to_owned(), Value::from(i64::from(self.version))),
            (IS_MEMORY.to_owned(), Value::from(self.is_memory)),
            (
                CHUNK_COUNT.to_owned(),
                Value::from(i64::try_from(self.vectors.len()).unwrap_or(i64::MAX)),
            ),
            (METADATA_SYNC_PENDING.to_owned(), Value::from(false)),
        ]);
        set_payload(
            payload,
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
fn skeleton(entity: Uuid) -> PointStruct {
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

/// What a key's state holds once its publication is cleared: absent, its
/// claim and fence as they were.
fn absent() -> HashMap<String, Value> {
    HashMap::from([
        (PRESENT.to_owned(), Value::from(false)),
        (GENERATION.to_owned(), Value::from(0_i64)),
        (COMMITTED_ATTEMPT.to_owned(), Value::from("")),
        (METADATA_SYNC_PENDING.to_owned(), Value::from(false)),
    ])
}

/// The operations that withdraw `publication`, one short of a chunk, from
/// `entity`'s state, in order: the state cleared only where it still holds
/// that generation and attempt, so a newer publication, or a delete's
/// clearing, is left as it is; then the metadata of the cleared
/// publication dropped from an absent state. The fence and the claim stay,
/// so a put of the same generation lands again and an attempt under way
/// keeps its claim.
fn withdraw_operations(
    entity: Uuid,
    publication: Publication,
) -> Result<Vec<PointsUpdateOperation>, StorageError> {
    let generation = Stamp::new(publication.generation, "committed generation")?;
    Ok(vec![
        set_payload(
            absent(),
            state_of(
                entity,
                [
                    exactly(GENERATION, generation),
                    Condition::matches(COMMITTED_ATTEMPT, publication.attempt.to_string()),
                ],
            ),
        ),
        delete_payload(
            &PUBLICATION_FIELDS,
            state_of(entity, [Condition::matches(PRESENT, false)]),
        ),
    ])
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
fn prepare<'a>(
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
        let Some(first) = entry.vectors.first() else {
            return Err(StorageError::ConstraintViolation(
                "embedding must contain at least one chunk".into(),
            ));
        };
        let space = first.space().clone();
        if entry.vectors.iter().any(|vector| vector.space() != &space) {
            return Err(StorageError::ConstraintViolation(
                "embedding chunks must use one space".into(),
            ));
        }
        if space.model_id().len() > MAX_MODEL_ID_BYTES {
            return Err(StorageError::ConstraintViolation(format!(
                "a model id is at most {MAX_MODEL_ID_BYTES} bytes for the Qdrant index"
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
            is_memory: matches!(entry.entity, EmbeddableEntityRef::Memory { .. }),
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
fn slices(puts: &[PreparedPut<'_>]) -> Vec<Range<usize>> {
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
fn unsent(entries: usize, dispatched: &BTreeSet<usize>) -> Vec<usize> {
    (0..entries)
        .filter(|index| !dispatched.contains(index))
        .collect()
}

/// What `message` adds to a request as one of its fields.
fn field_bytes(message: &impl Message) -> usize {
    let length = message.encoded_len();
    1 + prost::length_delimiter_len(length) + length
}

/// Refuse a request larger than [`MAX_REQUEST_BYTES`] before it is sent.
fn within_budget(request: &impl Message) -> Result<(), StorageError> {
    if request.encoded_len() > MAX_REQUEST_BYTES {
        return Err(StorageError::ConstraintViolation(format!(
            "a request to the Qdrant index is at most {MAX_REQUEST_BYTES} bytes"
        )));
    }
    Ok(())
}

/// A cosine as a candidate's score: in `0..=1`.
fn clamped(score: f32) -> f32 {
    score.clamp(0.0, 1.0)
}

/// Hits by score as a candidate shows it, then memory id, both descending.
fn rank(hits: &mut [Hit]) {
    hits.sort_by(|a, b| {
        clamped(b.score)
            .total_cmp(&clamped(a.score))
            .then(b.entity.cmp(&a.entity))
    });
}

/// How the graph's answer for `limit` groups bounds the memories it has not
/// shortlisted yet.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PageFill {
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
    fn of(page: &[Shortlisted], limit: u64) -> Option<Self> {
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
fn next_band(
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
fn candidate_page(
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

/// `page` merged into `found`, both in key order, keeping the first `keep`:
/// `found` never holds more than one page beside what it keeps.
fn merge_into(found: &mut Vec<VectorEntry>, page: Vec<VectorEntry>, keep: usize) {
    found.extend(page);
    found.sort_by(|a, b| a.key.order().cmp(&b.key.order()));
    found.truncate(keep);
}

/// The first `limit` of the spaces' entries in key order
/// (`Proxiima.Search.vectorEntryKeys`), and whether any is left.
fn merged_page(mut found: Vec<VectorEntry>, limit: usize) -> VectorEntryPage {
    found.sort_by(|a, b| a.key.order().cmp(&b.key.order()));
    let has_more = found.len() > limit;
    found.truncate(limit);
    VectorEntryPage::new(found, has_more)
}

/// The memories a search may rank, as a filter on state or chunk points.
fn candidate_filter(filter: &VectorCandidateFilter, kind: &str) -> Filter {
    let mut must = vec![is_kind(kind), Condition::matches(IS_MEMORY, true)];
    if kind == CHUNK_KIND {
        must.push(Condition::matches(PUBLISHED, true));
    } else {
        must.push(Condition::matches(PRESENT, true));
    }
    match filter.supersession {
        SupersessionStatus::HeadsOnly => must.push(Condition::matches(IS_HEAD, true)),
        SupersessionStatus::IncludeSuperseded => {}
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

fn space_payload(space: &EmbeddingSpace) -> HashMap<String, Value> {
    HashMap::from([
        (MODEL_ID.to_owned(), Value::from(space.model_id())),
        (
            DIM.to_owned(),
            Value::from(i64::try_from(space.dim().width()).unwrap_or(i64::MAX)),
        ),
    ])
}

/// The state point of `entity`, narrowed by `conditions`.
fn state_of(entity: Uuid, conditions: impl IntoIterator<Item = Condition>) -> Filter {
    Filter::must(
        [Condition::has_id([point(entity)]), is_kind(STATE_KIND)]
            .into_iter()
            .chain(conditions),
    )
}

fn point(id: Uuid) -> PointId {
    PointId::from(id.to_string())
}

fn is_kind(kind: &str) -> Condition {
    Condition::matches(KIND, kind.to_owned())
}

fn entity_in(entities: &[Uuid]) -> Condition {
    Condition::matches(
        ENTITY_ID,
        entities.iter().map(Uuid::to_string).collect::<Vec<_>>(),
    )
}

/// `field` equal to `stamp`.
fn exactly(field: &str, stamp: Stamp) -> Condition {
    Condition::matches(field, stamp.get())
}

/// `field` strictly below `stamp`.
fn below(field: &str, stamp: Stamp) -> Condition {
    Condition::range(
        field,
        Bounds {
            lt: Some(stamp.bound()),
            ..Bounds::default()
        },
    )
}

/// `field` at most `stamp`.
fn at_most(field: &str, stamp: Stamp) -> Condition {
    Condition::range(
        field,
        Bounds {
            lte: Some(stamp.bound()),
            ..Bounds::default()
        },
    )
}

/// Insert `points` where no point has their id; leave existing ones whole.
fn insert_only(points: Vec<PointStruct>) -> PointsUpdateOperation {
    PointsUpdateOperation {
        operation: Some(Operation::Upsert(PointStructList {
            points,
            update_mode: Some(UpdateMode::InsertOnly as i32),
            ..PointStructList::default()
        })),
    }
}

fn set_payload(payload: HashMap<String, Value>, filter: Filter) -> PointsUpdateOperation {
    PointsUpdateOperation {
        operation: Some(Operation::SetPayload(SetPayload {
            payload,
            points_selector: Some(filter.into()),
            ..SetPayload::default()
        })),
    }
}

/// The fields a committed publication sets on its key's state beside its
/// generation and attempt; a delete that clears the publication drops them.
const PUBLICATION_FIELDS: [&str; 9] = [
    OWNER_ID,
    OWNER_REVISION,
    IS_HEAD,
    HEAD_REVISION,
    VERSION,
    IS_MEMORY,
    MODEL_ID,
    DIM,
    CHUNK_COUNT,
];

fn delete_payload(keys: &[&str], filter: Filter) -> PointsUpdateOperation {
    PointsUpdateOperation {
        operation: Some(Operation::DeletePayload(DeletePayload {
            keys: keys.iter().map(|&key| key.to_owned()).collect(),
            points_selector: Some(filter.into()),
            ..DeletePayload::default()
        })),
    }
}

fn delete_points(filter: Filter) -> PointsUpdateOperation {
    PointsUpdateOperation {
        operation: Some(Operation::DeletePoints(DeletePoints {
            points: Some(filter.into()),
            ..DeletePoints::default()
        })),
    }
}

#[cfg(test)]
#[path = "index_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "protocol_tests.rs"]
mod protocol_tests;
