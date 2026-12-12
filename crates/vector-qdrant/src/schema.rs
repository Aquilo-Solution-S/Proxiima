//! What a space collection is, and the Qdrant server it needs.
//!
//! A collection is made with [`create_request`]. Once per operation on a
//! space, before its first request, the index reads the collection back: [`check_existing`] refuses one whose
//! replication, sharding method, vector, graph, quantization, sparse
//! vectors, strict mode, payload storage or any payload index already there
//! differs from what this
//! index makes or can work with, and [`check_placement`] one whose shards
//! are not each held by the answering peer alone, before anything (an index
//! included) is written into it;
//! the missing payload indexes are then added and [`check_collection`] reads
//! back the whole shape. A collection with the same name that something else
//! made, an older layout, or one replaced since the last write is refused
//! rather than written into. That read is a defence, not a lock: the
//! collections under a store's prefix are this index's alone, and an
//! operator who drops and makes one again under its name stops the writers
//! first.

use proxiima_core::{EmbeddingDim, StorageError};
use qdrant_client::qdrant::payload_index_params::IndexParams;
use qdrant_client::qdrant::quantization_config::Quantization;
use qdrant_client::qdrant::vectors_config::Config;
use qdrant_client::qdrant::{
    BoolIndexParamsBuilder, CollectionClusterInfoResponse, CollectionInfo, CreateCollection,
    CreateCollectionBuilder, CreateFieldIndexCollection, CreateFieldIndexCollectionBuilder,
    Datatype, Distance, FieldType, HnswConfigDiff, HnswConfigDiffBuilder,
    IntegerIndexParamsBuilder, KeywordIndexParamsBuilder, Memory, OptimizersConfigDiffBuilder,
    PayloadSchemaInfo, PayloadSchemaType, QuantizationType, ReplicaState,
    ScalarQuantizationBuilder, ShardingMethod, StrictModeConfig, VectorParams, VectorParamsBuilder,
    VectorsConfigBuilder, WriteOrdering, WriteOrderingType,
};

use crate::layout::{
    ACTIVE_ATTEMPT, ATTEMPT_ID, CHUNK_VECTOR, CLAIM_SEQ, DELETE_FENCE, ENTITY_ID, GENERATION,
    HAS_VECTOR, HEAD_REVISION, IS_HEAD, IS_MEMORY, KIND, MEMORY_KIND, METADATA_SYNC_PENDING,
    OWNER_ID, OWNER_REVISION, PRESENT, PUBLISHED, RAW_VECTOR, SCHEMA_ID,
};

/// The oldest Qdrant this index runs against: the release its live tests
/// run on, which honours the `InsertOnly` and `UpdateOnly` modes and the
/// update filter of an upsert inside a batch update. A server that ignores
/// them would treat a reservation as a plain upsert and overwrite a fence
/// another writer set.
pub(crate) const MIN_SERVER: Version = Version(1, 20, 2);

/// Segments per collection: few and large, for throughput across many
/// concurrent searches rather than one search spread over every core; each
/// segment also holds its own files open on the server.
const SEGMENTS: u64 = 2;
/// Per-owner graph links: the global graph is off (`m = 0`), and each
/// owner's points get their own graph through the tenant index.
const PAYLOAD_M: u64 = 16;
const QUANTILE: f32 = 0.99;
/// How far a reported quantile may stray from [`QUANTILE`] in `f32`.
const QUANTILE_SLACK: f32 = 1e-6;

/// A Qdrant release, `major.minor.patch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Version(pub(crate) u64, pub(crate) u64, pub(crate) u64);

impl Version {
    /// `text` when it is exactly three dot-separated decimal numbers.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.').map(|part| {
            (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        });
        let version = Self(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }
}

/// Whether the server that reported `version` can hold this index.
pub(crate) fn check_server(version: &str) -> Result<(), StorageError> {
    match Version::parse(version) {
        Some(version) if version >= MIN_SERVER => Ok(()),
        _ => Err(StorageError::Unavailable(format!(
            "qdrant server must be at least {}.{}.{}",
            MIN_SERVER.0, MIN_SERVER.1, MIN_SERVER.2
        ))),
    }
}

/// A payload index this index makes: the type Qdrant holds it as, where it
/// keeps it, and whether it has graph links of its own.
///
/// Only the owner index has graph links: every search filters on it, and it
/// groups each owner's points on disk and in the graph. With the global
/// graph off and `payload_m` set, Qdrant 1.20.2 builds extra links for every
/// payload index that does not turn them off, over each value enough points
/// share, so a value every point holds, such as one `kind` or `is_head`,
/// would get a second graph over the whole collection. Every other index is
/// made with `enable_hnsw` off.
///
/// Of the keyword and integer indexes only the owner's is kept in memory.
/// The others are kept on disk in each segment Qdrant has optimized, and
/// read through the page cache; a segment that still takes writes holds its
/// indexes in memory whatever they say. Qdrant 1.20.2 keeps a bool index in
/// memory whatever its placement says, so it is made without one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadIndex {
    /// The owner's keyword index: a tenant one, in memory, with graph links.
    Owner,
    /// A keyword index on disk, without graph links.
    Keyword,
    /// An integer index on disk, for lookups and ranges, without graph
    /// links.
    Integer,
    /// A bool index without graph links.
    Bool,
}

impl PayloadIndex {
    /// The type the index is made as.
    fn field_type(self) -> FieldType {
        match self {
            Self::Owner | Self::Keyword => FieldType::Keyword,
            Self::Integer => FieldType::Integer,
            Self::Bool => FieldType::Bool,
        }
    }

    /// The type Qdrant reports the index under.
    fn schema_type(self) -> PayloadSchemaType {
        match self {
            Self::Owner | Self::Keyword => PayloadSchemaType::Keyword,
            Self::Integer => PayloadSchemaType::Integer,
            Self::Bool => PayloadSchemaType::Bool,
        }
    }
}

/// The payload indexes a space collection needs: every field a request of
/// this index filters on. A collection made before an index was listed here
/// gets it on its next write ([`missing_indexes`]).
pub(crate) const PAYLOAD_INDEXES: [(&str, PayloadIndex); 18] = [
    (KIND, PayloadIndex::Keyword),
    (PUBLISHED, PayloadIndex::Bool),
    (PRESENT, PayloadIndex::Bool),
    (HAS_VECTOR, PayloadIndex::Bool),
    (METADATA_SYNC_PENDING, PayloadIndex::Bool),
    (ENTITY_ID, PayloadIndex::Keyword),
    (OWNER_ID, PayloadIndex::Owner),
    (IS_HEAD, PayloadIndex::Bool),
    (IS_MEMORY, PayloadIndex::Bool),
    (GENERATION, PayloadIndex::Integer),
    (ATTEMPT_ID, PayloadIndex::Keyword),
    (ACTIVE_ATTEMPT, PayloadIndex::Keyword),
    (DELETE_FENCE, PayloadIndex::Integer),
    (CLAIM_SEQ, PayloadIndex::Integer),
    (OWNER_REVISION, PayloadIndex::Integer),
    (HEAD_REVISION, PayloadIndex::Integer),
    (SCHEMA_ID, PayloadIndex::Keyword),
    (MEMORY_KIND, PayloadIndex::Keyword),
];

/// The collection `name` of a space of width `dim`: the named chunk vector
/// in cosine, full `f32` on disk and int8 in memory, per-owner graphs only;
/// the named raw vector beside it in dot product, full `f32` on disk, with
/// neither a graph nor quantization, so it costs no memory and Qdrant keeps
/// its components as they were put; one replica and strict mode off.
///
/// One replica, because every comparison a write makes is Qdrant's inside
/// one update: replicas that apply updates in their own order could each
/// commit another attempt of one generation and drop the other's chunks.
/// The factor only says how the collection was made; [`check_placement`]
/// checks where its shards are.
/// Strict mode off, because its limits and its tenant filter refuse requests
/// this index sends, some only after it changed the collection.
pub(crate) fn create_request(name: &str, dim: EmbeddingDim) -> CreateCollection {
    let mut vectors = VectorsConfigBuilder::default();
    vectors.add_named_vector_params(
        CHUNK_VECTOR,
        VectorParamsBuilder::new(dim.width() as u64, Distance::Cosine)
            .on_disk(true)
            .quantization_config(
                ScalarQuantizationBuilder::default()
                    .r#type(QuantizationType::Int8.into())
                    .quantile(QUANTILE)
                    .always_ram(true),
            ),
    );
    // Qdrant scales a cosine vector to unit length as it stores it; a dot
    // product vector it stores as it came.
    vectors.add_named_vector_params(
        RAW_VECTOR,
        VectorParamsBuilder::new(dim.width() as u64, Distance::Dot)
            .on_disk(true)
            .hnsw_config(HnswConfigDiffBuilder::default().m(0).payload_m(0)),
    );
    CreateCollectionBuilder::new(name)
        .vectors_config(vectors)
        .replication_factor(1)
        .write_consistency_factor(1)
        .strict_mode_config(StrictModeConfig {
            enabled: Some(false),
            ..StrictModeConfig::default()
        })
        .hnsw_config(
            HnswConfigDiffBuilder::default()
                .m(0)
                .payload_m(PAYLOAD_M)
                .on_disk(true),
        )
        .on_disk_payload(true)
        .optimizers_config(OptimizersConfigDiffBuilder::default().default_segment_number(SEGMENTS))
        .build()
}

/// The ordering every write of this index asks for: through the shard's
/// one leader, never reordered. On the single replica [`check_placement`]
/// admits it costs nothing; it keeps a write in order even where a replica
/// appeared after that check.
pub(crate) fn strong() -> WriteOrdering {
    WriteOrdering {
        r#type: WriteOrderingType::Strong as i32,
    }
}

/// The request that makes `index` of `field` on `name`.
pub(crate) fn index_request(
    name: &str,
    field: &str,
    index: PayloadIndex,
) -> CreateFieldIndexCollection {
    let request = CreateFieldIndexCollectionBuilder::new(name, field, index.field_type())
        .wait(true)
        .ordering(strong());
    match index {
        // Points are grouped per owner on disk and in the graph.
        PayloadIndex::Owner => {
            request.field_index_params(KeywordIndexParamsBuilder::default().is_tenant(true))
        }
        PayloadIndex::Keyword => request.field_index_params(
            KeywordIndexParamsBuilder::default()
                .on_disk(true)
                .enable_hnsw(false),
        ),
        PayloadIndex::Integer => request.field_index_params(
            IntegerIndexParamsBuilder::default()
                .on_disk(true)
                .enable_hnsw(false),
        ),
        PayloadIndex::Bool => {
            request.field_index_params(BoolIndexParamsBuilder::default().enable_hnsw(false))
        }
    }
    .build()
}

/// The payload indexes `info` lacks.
pub(crate) fn missing_indexes(info: &CollectionInfo) -> Vec<(&'static str, PayloadIndex)> {
    PAYLOAD_INDEXES
        .into_iter()
        .filter(|(field, _)| !info.payload_schema.contains_key(*field))
        .collect()
}

/// Whether `info` holds exactly what this index writes into, apart from
/// payload indexes it may still add: one replica, automatic sharding, the
/// chunk and raw vectors of width `dim` alone, each with the graph and
/// quantization it takes effect as (a per-vector setting over the
/// collection's), no sparse vector, strict mode off, payloads on disk, and
/// every payload index already there of the type and parameters this index
/// makes, kept where it keeps it ([`PayloadIndex`]). Checked before
/// anything, an index included, is written into the collection.
// Qdrant still reports the placement flags the client marks deprecated in
// favour of `memory`; `placed_on_disk` reads either.
#[allow(deprecated)]
pub(crate) fn check_existing(info: &CollectionInfo, dim: EmbeddingDim) -> Result<(), StorageError> {
    let config = info
        .config
        .as_ref()
        .ok_or_else(|| mismatch("configuration"))?;
    let params = config
        .params
        .as_ref()
        .ok_or_else(|| mismatch("configuration"))?;
    // Qdrant leaves the factor out where it is the default, one.
    if params.replication_factor.unwrap_or(1) != 1 {
        return Err(mismatch("replication"));
    }
    // Custom sharding routes each point by a shard key this index never
    // sends: its writes would fail, some after the collection changed.
    // Qdrant leaves the method out where it is the default, automatic.
    match params.sharding_method.map(ShardingMethod::try_from) {
        None | Some(Ok(ShardingMethod::Auto)) => {}
        Some(Ok(ShardingMethod::Custom) | Err(_)) => return Err(mismatch("sharding")),
    }
    if params
        .sparse_vectors_config
        .as_ref()
        .is_some_and(|sparse| !sparse.map.is_empty())
    {
        return Err(mismatch("sparse vectors"));
    }
    // Every limit strict mode sets is one more way a request this index
    // sends is refused, some only after the collection changed, and this
    // client cannot read every setting a newer server reports.
    if config
        .strict_mode_config
        .as_ref()
        .and_then(|strict| strict.enabled)
        == Some(true)
    {
        return Err(mismatch("strict mode"));
    }
    let (chunk, raw) = match params
        .vectors_config
        .as_ref()
        .and_then(|vectors| vectors.config.as_ref())
    {
        Some(Config::ParamsMap(map)) if map.map.len() == 2 => {
            map.map.get(CHUNK_VECTOR).zip(map.map.get(RAW_VECTOR))
        }
        _ => None,
    }
    .ok_or_else(|| mismatch("vectors"))?;
    if !stored_on_disk(chunk, dim, Distance::Cosine) {
        return Err(mismatch("chunk vector"));
    }
    if !stored_on_disk(raw, dim, Distance::Dot) {
        return Err(mismatch("raw vector"));
    }
    // A per-vector setting takes effect over the collection's.
    let graph = |vector: &VectorParams, field: fn(&HnswConfigDiff) -> Option<u64>| {
        [vector.hnsw_config.as_ref(), config.hnsw_config.as_ref()]
            .into_iter()
            .flatten()
            .find_map(field)
    };
    let graph_on_disk = [chunk.hnsw_config.as_ref(), config.hnsw_config.as_ref()]
        .into_iter()
        .flatten()
        .find_map(|hnsw| placed_on_disk(hnsw.memory, hnsw.on_disk));
    if graph(chunk, |hnsw| hnsw.m) != Some(0)
        || graph(chunk, |hnsw| hnsw.payload_m) != Some(PAYLOAD_M)
        || graph_on_disk != Some(true)
    {
        return Err(mismatch("graph"));
    }
    // The raw vector has no graph at all, global or per owner.
    if graph(raw, |hnsw| hnsw.m) != Some(0) || graph(raw, |hnsw| hnsw.payload_m) != Some(0) {
        return Err(mismatch("raw vector graph"));
    }
    let collection_quantization = config.quantization_config.as_ref();
    let quantization = |vector: &VectorParams| {
        vector
            .quantization_config
            .as_ref()
            .or(collection_quantization)
            .and_then(|quantization| quantization.quantization)
    };
    match quantization(chunk) {
        Some(Quantization::Scalar(scalar))
            if scalar.r#type == QuantizationType::Int8 as i32
                && scalar
                    .quantile
                    .is_some_and(|quantile| (quantile - QUANTILE).abs() < QUANTILE_SLACK)
                && placed_on_disk(scalar.memory, scalar.always_ram.map(|in_ram| !in_ram))
                    == Some(false) => {}
        _ => return Err(mismatch("quantization")),
    }
    if quantization(raw).is_some() {
        return Err(mismatch("raw vector quantization"));
    }
    let payload_on_disk = placed_on_disk(
        params.payload.and_then(|payload| payload.memory),
        Some(params.on_disk_payload),
    );
    if payload_on_disk != Some(true) {
        return Err(mismatch("payload storage"));
    }
    for (field, index) in PAYLOAD_INDEXES {
        if let Some(info) = info.payload_schema.get(field) {
            check_index(index, info)?;
        }
    }
    Ok(())
}

/// Whether the collection `cluster` describes keeps each of its shards as
/// one active replica on the peer that answered: every shard held there,
/// none on another peer, none moving, none being resharded.
///
/// The configured replication factor is not enough: a self-hosted cluster
/// can add a replica to a shard, or move one, while the factor still reads
/// one. Two replicas of a shard may apply a claim and a commit in different
/// orders, commit different attempts of one generation, and drop each
/// other's chunks while both report the generation committed. A standalone
/// server, which runs no cluster, answers its local shards here too.
pub(crate) fn check_placement(cluster: &CollectionClusterInfoResponse) -> Result<(), StorageError> {
    if !cluster.remote_shards.is_empty() {
        return Err(mismatch("shard placement (a replica on another peer)"));
    }
    if !cluster.shard_transfers.is_empty() {
        return Err(mismatch("shard placement (a shard transfer)"));
    }
    if !cluster.resharding_operations.is_empty() {
        return Err(mismatch("shard placement (a resharding)"));
    }
    let mut shards = std::collections::BTreeSet::new();
    for shard in &cluster.local_shards {
        if !shards.insert(shard.shard_id) {
            return Err(mismatch("shard placement (a shard held twice)"));
        }
        if shard.state != ReplicaState::Active as i32 {
            return Err(mismatch("shard placement (an inactive replica)"));
        }
    }
    if shards.is_empty() || shards.len() as u64 != cluster.shard_count {
        return Err(mismatch("shard placement (a shard held elsewhere)"));
    }
    Ok(())
}

/// Whether `info` is a whole space collection: as [`check_existing`] reads
/// it, with every payload index there.
pub(crate) fn check_collection(
    info: &CollectionInfo,
    dim: EmbeddingDim,
) -> Result<(), StorageError> {
    check_existing(info, dim)?;
    if missing_indexes(info).is_empty() {
        Ok(())
    } else {
        Err(mismatch("payload index"))
    }
}

/// Whether `vector` holds `dim` single `f32` components on disk, compared
/// by `distance`.
#[allow(deprecated)]
fn stored_on_disk(vector: &VectorParams, dim: EmbeddingDim, distance: Distance) -> bool {
    vector.size == dim.width() as u64
        && vector.distance == distance as i32
        && placed_on_disk(vector.memory, vector.on_disk) == Some(true)
        && vector.multivector_config.is_none()
        && vector
            .datatype
            .is_none_or(|datatype| datatype == Datatype::Float32 as i32)
}

/// Whether a placement keeps its data on disk: the `memory` placement where
/// it is set, as it overrides the older flag, else that flag (`on_disk`,
/// `always_ram` negated, `on_disk_payload`). An unknown placement is
/// neither.
fn placed_on_disk(memory: Option<i32>, flag: Option<bool>) -> Option<bool> {
    match memory.map(Memory::try_from) {
        None => flag,
        Some(Ok(Memory::Cold | Memory::Cached)) => Some(true),
        Some(Ok(Memory::Pinned)) => Some(false),
        Some(Ok(Memory::Unknown) | Err(_)) => None,
    }
}

/// Where Qdrant keeps a payload index, as [`placed_on_disk`] reads it: one
/// reported without a placement is in memory, its default.
fn index_on_disk(memory: Option<i32>, flag: Option<bool>) -> Option<bool> {
    placed_on_disk(memory, Some(flag.unwrap_or(false)))
}

/// Whether `info` is `index` as this index makes it: kept where it keeps
/// it, with graph links only on the owner index, and an integer index that
/// still serves lookups and ranges (each on unless turned off).
#[allow(deprecated)] // Qdrant still reports the older placement flag.
fn check_index(index: PayloadIndex, info: &PayloadSchemaInfo) -> Result<(), StorageError> {
    if info.data_type != index.schema_type() as i32 {
        return Err(mismatch("payload index"));
    }
    let params = info
        .params
        .as_ref()
        .and_then(|params| params.index_params.as_ref());
    match (index, params) {
        // The owner index groups each owner's points and builds their graph.
        (PayloadIndex::Owner, Some(IndexParams::KeywordIndexParams(params)))
            if params.is_tenant == Some(true)
                && params.enable_hnsw != Some(false)
                && index_on_disk(params.memory, params.on_disk) == Some(false) => {}
        (PayloadIndex::Owner, _) => return Err(mismatch("owner index")),
        (PayloadIndex::Keyword, Some(IndexParams::KeywordIndexParams(params)))
            if params.enable_hnsw == Some(false)
                && index_on_disk(params.memory, params.on_disk) == Some(true) => {}
        (PayloadIndex::Integer, Some(IndexParams::IntegerIndexParams(params)))
            if params.enable_hnsw == Some(false)
                && params.lookup != Some(false)
                && params.range != Some(false)
                && index_on_disk(params.memory, params.on_disk) == Some(true) => {}
        (PayloadIndex::Bool, Some(IndexParams::BoolIndexParams(params)))
            if params.enable_hnsw == Some(false) => {}
        (PayloadIndex::Keyword | PayloadIndex::Integer | PayloadIndex::Bool, _) => {
            return Err(mismatch("payload index setting"));
        }
    }
    Ok(())
}

fn mismatch(what: &str) -> StorageError {
    StorageError::Unavailable(format!(
        "qdrant collection exists with another {what} than this index writes"
    ))
}

#[cfg(test)]
#[allow(deprecated)] // Collections described as Qdrant reports them.
mod tests {
    use qdrant_client::qdrant::{
        BinaryQuantization, CollectionConfig, CollectionParams, IntegerIndexParams,
        KeywordIndexParams, LocalShardInfo, PayloadIndexParams, QuantizationConfig,
        RemoteShardInfo, ReshardingInfo, ScalarQuantization, ShardTransferInfo, SparseVectorConfig,
        SparseVectorParams, VectorParams, VectorParamsMap, VectorsConfig,
    };

    use super::*;

    #[test]
    fn a_server_version_is_three_numbers() {
        assert_eq!(Version::parse("1.20.2"), Some(Version(1, 20, 2)));
        assert_eq!(Version::parse("10.0.0"), Some(Version(10, 0, 0)));
        for bad in [
            "",
            "1.20",
            "1.20.2.1",
            "1.20.x",
            "v1.20.2",
            "1.20.2-rc1",
            "1..2",
            " 1.20.2",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_server_before_the_tested_release_is_refused() {
        for new in ["1.20.2", "1.20.10", "1.21.0", "2.0.0"] {
            assert!(check_server(new).is_ok(), "{new}");
        }
        for old in [
            "1.20.1", "1.20.0", "1.17.0", "1.16.3", "1.16.0", "1.15.9", "0.99.99", "dev", "1.20",
        ] {
            assert!(
                matches!(check_server(old), Err(StorageError::Unavailable(_))),
                "{old}"
            );
        }
    }

    /// What Qdrant reports for a collection [`create_request`] made, with
    /// every payload index [`index_request`] made: each with the parameters
    /// it was made with.
    fn made(dim: EmbeddingDim) -> CollectionInfo {
        let request = create_request("c", dim);
        let payload_schema = PAYLOAD_INDEXES
            .into_iter()
            .map(|(field, index)| {
                let info = PayloadSchemaInfo {
                    data_type: index.schema_type() as i32,
                    params: index_request("c", field, index).field_index_params,
                    points: None,
                };
                (field.to_owned(), info)
            })
            .collect();
        CollectionInfo {
            config: Some(CollectionConfig {
                params: Some(CollectionParams {
                    vectors_config: request.vectors_config,
                    on_disk_payload: request.on_disk_payload == Some(true),
                    replication_factor: request.replication_factor,
                    write_consistency_factor: request.write_consistency_factor,
                    ..CollectionParams::default()
                }),
                hnsw_config: request.hnsw_config,
                quantization_config: request.quantization_config,
                strict_mode_config: request.strict_mode_config,
                ..CollectionConfig::default()
            }),
            payload_schema,
            ..CollectionInfo::default()
        }
    }

    fn chunk(info: &mut CollectionInfo) -> &mut VectorParams {
        vectors(info).get_mut(CHUNK_VECTOR).unwrap()
    }

    fn vectors(info: &mut CollectionInfo) -> &mut std::collections::HashMap<String, VectorParams> {
        let Some(Config::ParamsMap(map)) = info
            .config
            .as_mut()
            .and_then(|config| config.params.as_mut())
            .and_then(|params| params.vectors_config.as_mut())
            .and_then(|vectors| vectors.config.as_mut())
        else {
            unreachable!()
        };
        &mut map.map
    }

    fn refused(change: &dyn Fn(&mut CollectionInfo)) -> bool {
        let mut info = made(EmbeddingDim::D384);
        change(&mut info);
        matches!(
            check_collection(&info, EmbeddingDim::D384),
            Err(StorageError::Unavailable(_))
        )
    }

    #[test]
    fn the_collection_this_index_makes_passes_its_check() {
        let info = made(EmbeddingDim::D384);
        assert!(check_collection(&info, EmbeddingDim::D384).is_ok());
        assert!(missing_indexes(&info).is_empty());
        let mut bare = info;
        bare.payload_schema.clear();
        assert!(check_existing(&bare, EmbeddingDim::D384).is_ok());
        assert_eq!(missing_indexes(&bare).len(), PAYLOAD_INDEXES.len());
        assert!(check_collection(&bare, EmbeddingDim::D384).is_err());
    }

    #[test]
    fn a_collection_with_other_vectors_is_refused() {
        assert!(refused(&|info| chunk(info).size = 768));
        assert!(refused(&|info| chunk(info).distance = Distance::Dot as i32));
        assert!(refused(&|info| chunk(info).on_disk = Some(false)));
        assert!(refused(&|info| chunk(info).on_disk = None));
        assert!(refused(&|info| {
            chunk(info).datatype = Some(Datatype::Float16 as i32);
        }));
        assert!(refused(&|info| {
            let params = *chunk(info);
            vectors(info).insert("other".to_owned(), params);
        }));
        assert!(refused(&|info| {
            let params = vectors(info).remove(CHUNK_VECTOR).unwrap();
            vectors(info).insert("other".to_owned(), params);
        }));
        assert!(refused(&|info| {
            let params = *chunk(info);
            info.config
                .as_mut()
                .unwrap()
                .params
                .as_mut()
                .unwrap()
                .vectors_config = Some(VectorsConfig {
                config: Some(Config::Params(params)),
            });
        }));
        assert!(refused(&|info| {
            let map = VectorParamsMap::default();
            info.config
                .as_mut()
                .unwrap()
                .params
                .as_mut()
                .unwrap()
                .vectors_config = Some(VectorsConfig {
                config: Some(Config::ParamsMap(map)),
            });
        }));
        assert!(refused(&|info| info.config = None));
        assert!(refused(&|info| {
            info.config
                .as_mut()
                .unwrap()
                .params
                .as_mut()
                .unwrap()
                .on_disk_payload = false;
        }));
    }

    #[test]
    fn a_collection_with_another_effective_graph_or_quantization_is_refused() {
        fn collection_graph(info: &mut CollectionInfo) -> &mut HnswConfigDiff {
            info.config.as_mut().unwrap().hnsw_config.as_mut().unwrap()
        }
        assert!(refused(&|info| collection_graph(info).m = Some(16)));
        assert!(refused(&|info| collection_graph(info).payload_m = Some(8)));
        assert!(refused(&|info| collection_graph(info).on_disk = Some(false)));
        assert!(refused(
            &|info| info.config.as_mut().unwrap().hnsw_config = None
        ));
        // A per-vector setting takes effect over the collection's.
        assert!(refused(&|info| {
            chunk(info).hnsw_config = Some(HnswConfigDiff {
                m: Some(16),
                ..HnswConfigDiff::default()
            });
        }));
        assert!(refused(&|info| {
            chunk(info).hnsw_config = Some(HnswConfigDiff {
                on_disk: Some(false),
                ..HnswConfigDiff::default()
            });
        }));
        let mut unchanged = made(EmbeddingDim::D384);
        chunk(&mut unchanged).hnsw_config = Some(HnswConfigDiff {
            m: Some(0),
            ..HnswConfigDiff::default()
        });
        assert!(check_collection(&unchanged, EmbeddingDim::D384).is_ok());

        assert!(refused(&|info| chunk(info).quantization_config = None));
        assert!(refused(&|info| scalar(info).always_ram = Some(false)));
        assert!(refused(&|info| {
            chunk(info).quantization_config = Some(QuantizationConfig {
                quantization: Some(Quantization::Binary(BinaryQuantization::default())),
            });
        }));
        // The chunk vector's quantization said for the whole collection
        // passes, as the chunk vector takes it.
        let mut unchanged = made(EmbeddingDim::D384);
        let quantization = chunk(&mut unchanged).quantization_config.take();
        unchanged.config.as_mut().unwrap().quantization_config = quantization;
        assert!(matches!(
            check_collection(&unchanged, EmbeddingDim::D384),
            Err(StorageError::Unavailable(text)) if text.contains("raw vector quantization")
        ));
    }

    fn raw(info: &mut CollectionInfo) -> &mut VectorParams {
        vectors(info).get_mut(RAW_VECTOR).unwrap()
    }

    /// Whether `change` gets the collection refused for its raw vector.
    fn raw_refused(change: &dyn Fn(&mut CollectionInfo)) -> bool {
        let mut info = made(EmbeddingDim::D384);
        change(&mut info);
        matches!(
            check_collection(&info, EmbeddingDim::D384),
            Err(StorageError::Unavailable(text)) if text.contains("raw vector")
        )
    }

    #[test]
    fn a_raw_vector_kept_any_other_way_than_as_put_on_disk_is_refused() {
        // Qdrant scales a cosine vector to unit length as it stores it.
        assert!(raw_refused(
            &|info| raw(info).distance = Distance::Cosine as i32
        ));
        assert!(raw_refused(&|info| raw(info).size = 768));
        assert!(raw_refused(&|info| raw(info).on_disk = Some(false)));
        assert!(raw_refused(&|info| {
            raw(info).datatype = Some(Datatype::Float16 as i32);
        }));
        // Neither a graph nor quantization: no memory spent on it.
        assert!(raw_refused(&|info| raw(info).hnsw_config = None));
        assert!(raw_refused(&|info| {
            raw(info).hnsw_config.as_mut().unwrap().m = Some(16);
        }));
        assert!(raw_refused(&|info| {
            raw(info).quantization_config = chunk(info).quantization_config;
        }));
        // The collection's own graph and quantization do not reach it.
        let mut info = made(EmbeddingDim::D384);
        raw(&mut info).hnsw_config.as_mut().unwrap().payload_m = None;
        assert!(check_collection(&info, EmbeddingDim::D384).is_err());
        assert!(refused(&|info| {
            vectors(info).remove(RAW_VECTOR);
        }));
    }

    fn scalar(info: &mut CollectionInfo) -> &mut ScalarQuantization {
        let Some(Quantization::Scalar(scalar)) = chunk(info)
            .quantization_config
            .as_mut()
            .and_then(|quantization| quantization.quantization.as_mut())
        else {
            unreachable!()
        };
        scalar
    }

    #[test]
    fn a_collection_quantized_at_another_quantile_is_refused() {
        assert!(refused(&|info| scalar(info).quantile = Some(0.95)));
        assert!(refused(&|info| scalar(info).quantile = None));
        let mut info = made(EmbeddingDim::D384);
        scalar(&mut info).quantile = Some(0.990_000_1);
        assert!(check_collection(&info, EmbeddingDim::D384).is_ok());
    }

    #[test]
    fn a_collection_with_a_sparse_vector_is_refused() {
        assert!(refused(&|info| {
            info.config
                .as_mut()
                .unwrap()
                .params
                .as_mut()
                .unwrap()
                .sparse_vectors_config = Some(SparseVectorConfig {
                map: std::collections::HashMap::from([(
                    "sparse".to_owned(),
                    SparseVectorParams::default(),
                )]),
            });
        }));
        let mut info = made(EmbeddingDim::D384);
        info.config
            .as_mut()
            .unwrap()
            .params
            .as_mut()
            .unwrap()
            .sparse_vectors_config = Some(SparseVectorConfig::default());
        assert!(check_collection(&info, EmbeddingDim::D384).is_ok());
    }

    fn strict(change: impl Fn(&mut StrictModeConfig)) -> impl Fn(&mut CollectionInfo) {
        move |info| {
            let mut strict = StrictModeConfig {
                enabled: Some(true),
                ..StrictModeConfig::default()
            };
            change(&mut strict);
            info.config.as_mut().unwrap().strict_mode_config = Some(strict);
        }
    }

    #[test]
    fn a_collection_in_strict_mode_is_refused_however_roomy() {
        assert!(refused(&strict(|_| {})));
        assert!(refused(&strict(|strict| {
            strict.max_payload_index_count = Some(PAYLOAD_INDEXES.len() as u64);
        })));
        assert!(refused(&strict(|strict| {
            strict.search_allow_exact = Some(true);
            strict.max_query_limit = Some(u32::MAX);
            strict.max_payload_index_count = Some(u64::MAX);
            strict.upsert_max_batchsize = Some(u64::MAX);
        })));
        // A collection with an index missing is refused before one is added.
        let mut info = made(EmbeddingDim::D384);
        info.payload_schema.clear();
        strict(|_| {})(&mut info);
        assert!(check_existing(&info, EmbeddingDim::D384).is_err());
        // Strict mode off, however set, or not reported, passes.
        let mut info = made(EmbeddingDim::D384);
        strict(|strict| {
            strict.enabled = Some(false);
            strict.search_allow_exact = Some(false);
        })(&mut info);
        assert!(check_collection(&info, EmbeddingDim::D384).is_ok());
        info.config.as_mut().unwrap().strict_mode_config = None;
        assert!(check_collection(&info, EmbeddingDim::D384).is_ok());
    }

    #[test]
    fn a_replicated_collection_is_refused() {
        fn factor(info: &mut CollectionInfo) -> &mut Option<u32> {
            &mut info
                .config
                .as_mut()
                .unwrap()
                .params
                .as_mut()
                .unwrap()
                .replication_factor
        }
        assert!(refused(&|info| *factor(info) = Some(2)));
        assert!(refused(&|info| *factor(info) = Some(0)));
        let mut info = made(EmbeddingDim::D384);
        assert_eq!(*factor(&mut info), Some(1));
        assert!(check_collection(&info, EmbeddingDim::D384).is_ok());
        *factor(&mut info) = None;
        assert!(check_collection(&info, EmbeddingDim::D384).is_ok());
        // Checked before any index is added.
        info.payload_schema.clear();
        *factor(&mut info) = Some(2);
        assert!(check_existing(&info, EmbeddingDim::D384).is_err());
    }

    #[test]
    fn a_custom_sharded_collection_is_refused_before_any_index_is_added() {
        fn method(info: &mut CollectionInfo) -> &mut Option<i32> {
            &mut info
                .config
                .as_mut()
                .unwrap()
                .params
                .as_mut()
                .unwrap()
                .sharding_method
        }
        assert!(refused(
            &|info| *method(info) = Some(ShardingMethod::Custom as i32)
        ));
        // A method this client does not know is not automatic.
        assert!(refused(&|info| *method(info) = Some(7)));
        let mut info = made(EmbeddingDim::D384);
        for automatic in [None, Some(ShardingMethod::Auto as i32)] {
            *method(&mut info) = automatic;
            assert!(check_collection(&info, EmbeddingDim::D384).is_ok());
        }
        info.payload_schema.clear();
        *method(&mut info) = Some(ShardingMethod::Custom as i32);
        assert!(check_existing(&info, EmbeddingDim::D384).is_err());
    }

    /// What a standalone Qdrant 1.20.2 answers for a collection this index
    /// made: one active local shard and nothing else.
    fn standalone() -> CollectionClusterInfoResponse {
        CollectionClusterInfoResponse {
            peer_id: 7,
            shard_count: 1,
            local_shards: vec![LocalShardInfo {
                shard_id: 0,
                points_count: 3,
                state: ReplicaState::Active as i32,
                shard_key: None,
            }],
            ..CollectionClusterInfoResponse::default()
        }
    }

    fn misplaced(change: impl Fn(&mut CollectionClusterInfoResponse)) -> bool {
        let mut cluster = standalone();
        change(&mut cluster);
        matches!(
            check_placement(&cluster),
            Err(StorageError::Unavailable(text)) if text.contains("shard placement")
        )
    }

    #[test]
    fn only_shards_this_peer_alone_holds_are_written_into() {
        assert!(check_placement(&standalone()).is_ok());
        let mut two = standalone();
        two.shard_count = 2;
        two.local_shards.push(LocalShardInfo {
            shard_id: 1,
            ..two.local_shards[0].clone()
        });
        assert!(
            check_placement(&two).is_ok(),
            "two shards, one replica each"
        );

        assert!(misplaced(|cluster| {
            cluster.remote_shards.push(RemoteShardInfo {
                shard_id: 0,
                peer_id: 8,
                state: ReplicaState::Active as i32,
                shard_key: None,
            });
        }));
        assert!(misplaced(|cluster| {
            cluster.shard_transfers.push(ShardTransferInfo {
                shard_id: 0,
                to_shard_id: None,
                from: 7,
                to: 8,
                sync: true,
            });
        }));
        assert!(misplaced(|cluster| {
            cluster.resharding_operations.push(ReshardingInfo {
                shard_id: 1,
                peer_id: 7,
                shard_key: None,
                direction: 0,
            });
        }));
        // One shard held twice here, as a second local replica.
        assert!(misplaced(|cluster| {
            let again = cluster.local_shards[0].clone();
            cluster.local_shards.push(again);
            cluster.shard_count = 1;
        }));
        for state in [
            ReplicaState::Partial,
            ReplicaState::Dead,
            ReplicaState::Initializing,
            ReplicaState::Listener,
            ReplicaState::Resharding,
            ReplicaState::ActiveRead,
        ] {
            assert!(
                misplaced(|cluster| cluster.local_shards[0].state = state as i32),
                "{state:?}"
            );
        }
        // A shard the answering peer does not hold.
        assert!(misplaced(|cluster| cluster.shard_count = 2));
        assert!(misplaced(|cluster| cluster.local_shards.clear()));
    }

    #[test]
    fn a_memory_placement_overrides_the_flag_it_replaces() {
        // Vectors pinned in memory, a graph and quantized vectors left cold.
        assert!(refused(
            &|info| chunk(info).memory = Some(Memory::Pinned as i32)
        ));
        assert!(refused(&|info| {
            info.config
                .as_mut()
                .unwrap()
                .hnsw_config
                .as_mut()
                .unwrap()
                .memory = Some(Memory::Pinned as i32);
        }));
        assert!(refused(
            &|info| scalar(info).memory = Some(Memory::Cold as i32)
        ));
        assert!(refused(
            &|info| chunk(info).memory = Some(Memory::Unknown as i32)
        ));
        // The same placement said the newer way passes.
        let mut info = made(EmbeddingDim::D384);
        chunk(&mut info).on_disk = None;
        chunk(&mut info).memory = Some(Memory::Cold as i32);
        assert!(check_collection(&info, EmbeddingDim::D384).is_ok());
    }

    #[test]
    fn an_existing_index_of_another_type_is_refused_before_any_is_added() {
        assert!(refused(&|info| {
            info.payload_schema.remove(GENERATION);
        }));
        assert!(refused(&|info| {
            info.payload_schema.get_mut(GENERATION).unwrap().data_type =
                PayloadSchemaType::Float as i32;
        }));
        assert!(refused(&|info| {
            info.payload_schema.get_mut(OWNER_ID).unwrap().params = None;
        }));
        // The owner index without its graph leaves owners unsearchable.
        assert!(refused(&|info| {
            info.payload_schema.get_mut(OWNER_ID).unwrap().params = Some(PayloadIndexParams {
                index_params: Some(IndexParams::KeywordIndexParams(KeywordIndexParams {
                    is_tenant: Some(true),
                    enable_hnsw: Some(false),
                    ..KeywordIndexParams::default()
                })),
            });
        }));
        // With an index missing, a wrong one already there still refuses
        // the collection before the missing one would be added.
        let mut info = made(EmbeddingDim::D384);
        info.payload_schema.remove(ACTIVE_ATTEMPT);
        info.payload_schema.get_mut(OWNER_ID).unwrap().params = None;
        assert!(check_existing(&info, EmbeddingDim::D384).is_err());
        let mut info = made(EmbeddingDim::D384);
        info.payload_schema.remove(KIND);
        info.payload_schema.get_mut(HAS_VECTOR).unwrap().data_type =
            PayloadSchemaType::Keyword as i32;
        assert!(check_existing(&info, EmbeddingDim::D384).is_err());
    }

    /// The `memory` placement, the older placement flag and the graph switch
    /// of the keyword, integer or bool index of `field`.
    fn settings<'a>(
        info: &'a mut CollectionInfo,
        field: &str,
    ) -> (
        &'a mut Option<i32>,
        &'a mut Option<bool>,
        &'a mut Option<bool>,
    ) {
        match index_params(info, field) {
            IndexParams::KeywordIndexParams(params) => (
                &mut params.memory,
                &mut params.on_disk,
                &mut params.enable_hnsw,
            ),
            IndexParams::IntegerIndexParams(params) => (
                &mut params.memory,
                &mut params.on_disk,
                &mut params.enable_hnsw,
            ),
            IndexParams::BoolIndexParams(params) => (
                &mut params.memory,
                &mut params.on_disk,
                &mut params.enable_hnsw,
            ),
            _ => unreachable!(),
        }
    }

    fn index_params<'a>(info: &'a mut CollectionInfo, field: &str) -> &'a mut IndexParams {
        info.payload_schema
            .get_mut(field)
            .and_then(|index| index.params.as_mut())
            .and_then(|params| params.index_params.as_mut())
            .unwrap()
    }

    /// Whether `change` gets the collection refused with `what` in the
    /// reason, before any payload index is added.
    fn refused_as(what: &str, change: &dyn Fn(&mut CollectionInfo)) -> bool {
        let mut info = made(EmbeddingDim::D384);
        change(&mut info);
        matches!(
            check_existing(&info, EmbeddingDim::D384),
            Err(StorageError::Unavailable(text)) if text.contains(what)
        )
    }

    #[test]
    fn a_payload_index_made_another_way_is_refused() {
        let setting =
            |change: &dyn Fn(&mut CollectionInfo)| refused_as("payload index setting", change);
        for (field, index) in PAYLOAD_INDEXES {
            if index == PayloadIndex::Owner {
                continue;
            }
            // As an older release of this index made it: no parameters, so
            // in memory and with graph links of its own.
            assert!(
                setting(&|info| info.payload_schema.get_mut(field).unwrap().params = None),
                "{field}"
            );
            // Graph links of its own, asked for or left to Qdrant's default.
            for graph in [None, Some(true)] {
                assert!(
                    setting(&|info| *settings(info, field).2 = graph),
                    "{field} {graph:?}"
                );
            }
            if index == PayloadIndex::Bool {
                continue;
            }
            assert!(
                setting(&|info| *settings(info, field).1 = Some(false)),
                "{field}"
            );
            for memory in [Memory::Pinned, Memory::Unknown] {
                assert!(
                    setting(&|info| *settings(info, field).0 = Some(memory as i32)),
                    "{field} {memory:?}"
                );
            }
            // The same placement said the newer way passes.
            for memory in [Memory::Cold, Memory::Cached] {
                let mut info = made(EmbeddingDim::D384);
                let (placed, flag, _) = settings(&mut info, field);
                *placed = Some(memory as i32);
                *flag = None;
                assert!(
                    check_collection(&info, EmbeddingDim::D384).is_ok(),
                    "{field} {memory:?}"
                );
            }
        }
    }

    #[test]
    fn an_integer_index_without_lookups_or_ranges_is_refused() {
        fn integer<'a>(info: &'a mut CollectionInfo, field: &str) -> &'a mut IntegerIndexParams {
            let IndexParams::IntegerIndexParams(params) = index_params(info, field) else {
                unreachable!()
            };
            params
        }
        let integers = PAYLOAD_INDEXES
            .into_iter()
            .filter(|(_, index)| *index == PayloadIndex::Integer);
        for (field, _) in integers {
            // Each turned off with the other left to its default, on.
            let turned_off: [fn(&mut IntegerIndexParams); 2] = [
                |params| params.lookup = Some(false),
                |params| params.range = Some(false),
            ];
            for turn_off in turned_off {
                assert!(
                    refused_as("payload index setting", &|info| turn_off(integer(
                        info, field
                    ))),
                    "{field}"
                );
            }
            let mut info = made(EmbeddingDim::D384);
            integer(&mut info, field).lookup = Some(true);
            integer(&mut info, field).range = Some(true);
            assert!(
                check_collection(&info, EmbeddingDim::D384).is_ok(),
                "{field}"
            );
        }
    }

    #[test]
    fn the_owner_index_stays_in_memory_however_its_placement_is_said() {
        let owner_moved = |change: &dyn Fn(&mut CollectionInfo)| refused_as("owner index", change);
        assert!(owner_moved(&|info| *settings(info, OWNER_ID).1 = Some(true)));
        for memory in [Memory::Cold, Memory::Cached, Memory::Unknown] {
            assert!(
                owner_moved(&|info| *settings(info, OWNER_ID).0 = Some(memory as i32)),
                "{memory:?}"
            );
        }
        let mut info = made(EmbeddingDim::D384);
        let (placed, flag, graph) = settings(&mut info, OWNER_ID);
        *placed = Some(Memory::Pinned as i32);
        *flag = Some(true);
        *graph = Some(true);
        assert!(check_collection(&info, EmbeddingDim::D384).is_ok());
        let (placed, flag, _) = settings(&mut info, OWNER_ID);
        *placed = None;
        *flag = Some(false);
        assert!(check_collection(&info, EmbeddingDim::D384).is_ok());
    }
}
