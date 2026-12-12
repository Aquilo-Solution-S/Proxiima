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
//!   search ranks, is withdrawn where the key's state still holds it, and
//!   the key fenced at that generation as a delete fences it: no put of it
//!   or of an older one lands any more, the claim stays, and the store's
//!   sweep has the key embedded again at a newer generation.
//!
//! The writes are in [`write`](mod@write), the search in [`search`] and
//! the listing in [`entries`]; this module holds what they share: the
//! index, its preflight and its requests.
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
//! Qdrant restricts both the graph shortlist and state reads before applying the
//! window. Older points missing a schema or kind pass that restriction until they
//! are embedded again (`Proxiima.Search.vectorSchemaEligible`). The index
//! checks the current state and scores each admitted memory exactly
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

mod entries;
mod search;
mod write;

use std::collections::{BTreeSet, HashMap};
use std::ops::ControlFlow;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use prost::Message;
use proxiima_core::storage_ports::{
    VectorCandidateFilter, VectorCandidatePage, VectorEntryPage, VectorIndex, VectorKey,
    VectorMetadataTarget, VectorPut, VectorPutBatchError,
};
use proxiima_core::{EmbeddingDim, EmbeddingSpace, OwnerId, SpaceVector, StorageError};
use qdrant_client::Qdrant;
use qdrant_client::qdrant::points_update_operation::{
    DeletePayload, DeletePoints, Operation, PointStructList, SetPayload,
};
use qdrant_client::qdrant::with_vectors_selector::SelectorOptions;
use qdrant_client::qdrant::{
    CollectionClusterInfoResponse, CollectionInfo, Condition, Filter, GetPointsBuilder, PointId,
    PointStruct, PointsUpdateOperation, Range as Bounds, RetrievedPoint, ScrollPointsBuilder,
    UpdateBatchPointsBuilder, UpdateMode, Value, VectorsSelector,
};
use uuid::Uuid;

use crate::error::{is_not_found, unavailable};
use crate::layout::{
    CHUNK_COUNT, COMMITTED_ATTEMPT, CollectionPrefix, DIM, ENTITY_ID, GENERATION, HEAD_REVISION,
    IS_HEAD, IS_MEMORY, KIND, MEMORY_KIND, METADATA_SYNC_PENDING, MODEL_ID, OWNER_ID,
    OWNER_REVISION, PRESENT, RAW_VECTOR, SCHEMA_ID, STATE_KIND, Stamp, VERSION, space_collection,
};
use crate::locks::KeyLocks;
use crate::points::{MAX_RESPONSE_BYTES, Points};
use crate::replies::{self, KeyState, corrupt};
use crate::{DeploymentMode, QdrantConfigError, QdrantVectorIndexConfig, schema};
use write::{Metadata, prepare};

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
/// Ids one point lookup asks for at most; a search's read of chunk vectors
/// is paged by [`MAX_REPLY_BYTES`] alone.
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
/// Maximum bytes in a schema ID stored on each state and chunk point.
const MAX_SCHEMA_ID_BYTES: usize = 1024;
/// Maximum reply overhead per state point beyond model and schema IDs.
const STATE_OVERHEAD_BYTES: usize = 1024;
// A page of state points fits a reply.
const _: () = assert!(
    SCROLL_PAGE as usize * (MAX_MODEL_ID_BYTES + MAX_SCHEMA_ID_BYTES + STATE_OVERHEAD_BYTES)
        <= MAX_REPLY_BYTES
);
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
    /// refused. Once the collection was read, its placement is read while it
    /// is looked up in the listing: a refusal of the collection answers at
    /// once and drops the placement read, whose own error waits for the
    /// collection's checks.
    async fn inspect(
        &self,
        collection: &str,
        dim: EmbeddingDim,
    ) -> Result<Option<CollectionInfo>, StorageError> {
        self.check_server().await?;
        let Some(info) = self.collection_info(collection).await? else {
            return Ok(None);
        };
        let cluster = {
            let checked = async {
                self.check_listed(collection).await?;
                schema::check_existing(&info, dim)
            };
            let placement = self.cluster_info(collection);
            tokio::pin!(checked, placement);
            tokio::select! {
                biased;
                checked = &mut checked => {
                    checked?;
                    placement.await?
                }
                cluster = &mut placement => {
                    checked.await?;
                    cluster?
                }
            }
        };
        let Some(cluster) = cluster else {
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
    /// own ([`Self::check_listed`]); `None` when nothing is there.
    async fn own_collection(
        &self,
        collection: &str,
    ) -> Result<Option<CollectionInfo>, StorageError> {
        let Some(info) = self.collection_info(collection).await? else {
            return Ok(None);
        };
        self.check_listed(collection).await?;
        Ok(Some(info))
    }

    /// Refuse `collection` unless the listing of collections names it.
    /// Qdrant resolves an alias in every request but that listing, so a name
    /// that is an alias would read and write the collection it points to,
    /// another store's among them. It is looked up after the collection was
    /// read, so one another writer makes meanwhile counts as there.
    async fn check_listed(&self, collection: &str) -> Result<(), StorageError> {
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
            Ok(())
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
        self.delete_keys(keys, fence).await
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
        self.entry_page(after, limit).await
    }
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
const PUBLICATION_FIELDS: [&str; 11] = [
    OWNER_ID,
    OWNER_REVISION,
    IS_HEAD,
    HEAD_REVISION,
    VERSION,
    IS_MEMORY,
    MODEL_ID,
    DIM,
    CHUNK_COUNT,
    MEMORY_KIND,
    SCHEMA_ID,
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
mod protocol_tests;
