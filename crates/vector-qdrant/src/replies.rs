//! Qdrant's answers, parsed where they enter: every reply is checked against
//! what was asked and what this crate writes, and anything else fails closed
//! as unavailable rather than being guessed at.

use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroU32;

use proxiima_core::storage_ports::VectorCandidateKind;
pub(crate) use proxiima_core::storage_ports::VectorCandidateMatcher as Eligible;
use proxiima_core::{EmbeddingSpace, MemoryId, OwnerId, StorageError};
use qdrant_client::QdrantError;
use qdrant_client::qdrant::value::Kind;
use qdrant_client::qdrant::vector_output::Vector;
use qdrant_client::qdrant::{
    CollectionInfo, GetCollectionInfoResponse, PointGroup, PointId, QueryGroupsResponse,
    RetrievedPoint, ScoredPoint, UpdateBatchResponse, UpdateStatus, Value, group_id, point_id,
};
use uuid::Uuid;

use crate::error::{is_not_found, unavailable};
use crate::index::MAX_CHUNKS_PER_REQUEST;
use crate::layout::{
    ACTIVE_ATTEMPT, ATTEMPT_ID, CHUNK_COUNT, CHUNK_KIND, CLAIM_SEQ, COMMITTED_ATTEMPT,
    DELETE_FENCE, DIM, ENTITY_ID, GENERATION, HAS_VECTOR, HEAD_REVISION, IS_HEAD, IS_MEMORY, KIND,
    MEMORY_KIND, METADATA_SYNC_PENDING, MODEL_ID, OWNER_ID, OWNER_REVISION, PRESENT, PUBLISHED,
    RAW_VECTOR, SCHEMA_ID, STAMP_MAX, STATE_KIND, VERSION, parse_memory_kind,
};

/// How far past `-1..=1` a cosine Qdrant computes in `f32` may stray.
const SCORE_SLACK: f32 = 1e-4;

/// A point that does not hold what this crate writes, or a reply that does
/// not answer the request: the index fails closed rather than guess.
pub(crate) fn corrupt(what: &str) -> StorageError {
    StorageError::Unavailable(format!("qdrant index answered an unreadable {what}"))
}

/// A collection's description, or `None` when Qdrant answered that there is
/// no such collection.
pub(crate) fn collection_info(
    reply: Result<GetCollectionInfoResponse, QdrantError>,
) -> Result<Option<CollectionInfo>, StorageError> {
    match reply {
        Ok(reply) => reply
            .result
            .map(Some)
            .ok_or_else(|| corrupt("collection info")),
        Err(error) if is_not_found(&error) => Ok(None),
        Err(error) => Err(unavailable("collection info", &error)),
    }
}

/// A batch update applied each of its `expected` operations.
pub(crate) fn completed(
    response: &UpdateBatchResponse,
    expected: usize,
) -> Result<(), StorageError> {
    if response.result.len() != expected
        || response
            .result
            .iter()
            .any(|result| result.status != UpdateStatus::Completed as i32)
    {
        return Err(corrupt("update result"));
    }
    Ok(())
}

/// What a key's state point holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyState {
    /// The generation the state point holds: committed with its chunks
    /// while `landed` is set, else `0`, or one a delete fenced and stopped
    /// before it cleared ([`Self::cleared`]).
    pub(crate) generation: i64,
    /// The put attempt that holds the key's claim; `None` when none does.
    pub(crate) active: Option<Uuid>,
    /// How many claims the key has taken. Every claim raises it by one
    /// where it still holds what the claim read, so a copy of a claim that
    /// runs late lands nowhere; nothing lowers it. Below `i64::MAX`, so the
    /// next claim's is one more. Qdrant matches it as an integer, exactly.
    pub(crate) claim_seq: i64,
    pub(crate) fence: i64,
    /// Whether an owner or head update reached the state and maybe not yet
    /// the chunks of its generation.
    pub(crate) unsynced: bool,
    /// What the key holds once a publication committed; `None` before, and
    /// once a fence reaches its generation.
    pub(crate) landed: Option<Landed>,
}

impl KeyState {
    /// Whether the point still holds a publication a delete fenced: the
    /// delete raised the fence and stopped before it cleared it. The key is
    /// absent, whatever the point says, and a retried delete or a newer put
    /// finishes it.
    pub(crate) fn cleared(&self) -> bool {
        self.landed.is_none() && self.generation > 0
    }

    /// The committed publication; `None` while the key is absent.
    pub(crate) fn publication(&self) -> Option<Publication> {
        self.committed().map(|committed| committed.publication)
    }

    /// The committed publication and how many chunks it has; `None` while
    /// the key is absent.
    pub(crate) fn committed(&self) -> Option<Committed> {
        self.landed.as_ref().map(|landed| Committed {
            publication: Publication {
                generation: self.generation,
                attempt: landed.attempt,
            },
            chunks: landed.chunks,
        })
    }
}

/// A key's publication: its generation and the put attempt that wrote its
/// chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Publication {
    pub(crate) generation: i64,
    pub(crate) attempt: Uuid,
}

/// A committed publication as a search scores it: every one of its
/// `chunks` chunks holds its vector, and a memory scores by all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Committed {
    pub(crate) publication: Publication,
    pub(crate) chunks: NonZeroU32,
}

/// A present key's entry fields, and the revisions of its owner and head
/// updates. An absent key holds none of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Landed {
    /// The put attempt whose chunks are committed.
    pub(crate) attempt: Uuid,
    /// How many chunks that attempt wrote.
    pub(crate) chunks: NonZeroU32,
    pub(crate) model_id: String,
    pub(crate) dim: i64,
    pub(crate) owner: Uuid,
    pub(crate) version: i32,
    pub(crate) is_head: bool,
    /// A memory published before the index stored its layer is one of any.
    pub(crate) kind: VectorCandidateKind,
    /// Schema ID if present on this publication.
    pub(crate) schema: Option<String>,
    pub(crate) owner_revision: i64,
    pub(crate) head_revision: i64,
}

/// A state point's entity id and what it holds.
pub(crate) fn key_state(point: &RetrievedPoint) -> Result<(Uuid, KeyState), StorageError> {
    let entity = point_uuid(point.id.as_ref()).ok_or_else(|| corrupt("state point id"))?;
    let payload = &point.payload;
    if text(payload, KIND) != Some(STATE_KIND)
        || text(payload, ENTITY_ID).and_then(|id| Uuid::parse_str(id).ok()) != Some(entity)
    {
        return Err(corrupt("state point"));
    }
    let stamp = |field| {
        integer(payload, field)
            .filter(|value| (0..=STAMP_MAX).contains(value))
            .ok_or_else(|| corrupt("state stamp"))
    };
    let flag = |field| boolean(payload, field).ok_or_else(|| corrupt("state flag"));
    let attempt = |field| attempt(payload, field, "state attempt");
    let present = flag(PRESENT)?;
    let committed = attempt(COMMITTED_ATTEMPT)?;
    let state = KeyState {
        generation: stamp(GENERATION)?,
        active: attempt(ACTIVE_ATTEMPT)?,
        claim_seq: integer(payload, CLAIM_SEQ)
            .filter(|claims| (0..i64::MAX).contains(claims))
            .ok_or_else(|| corrupt("state claim sequence"))?,
        fence: stamp(DELETE_FENCE)?,
        unsynced: flag(METADATA_SYNC_PENDING)?,
        landed: None,
    };
    // A key holds a generation, and the attempt that wrote it, exactly
    // while it is present.
    if present != (state.generation > 0) || present != committed.is_some() {
        return Err(corrupt("state generation"));
    }
    // Qdrant applies a delete's operations one by one: one that stopped
    // after its fence left the publication it fenced, which is gone.
    let (Some(committed), false) = (committed, state.fence >= state.generation) else {
        return Ok((entity, state));
    };
    let landed = Landed {
        attempt: committed,
        // No put writes more, and a listing looks each one up.
        chunks: integer(payload, CHUNK_COUNT)
            .filter(|&chunks| usize::try_from(chunks).is_ok_and(|n| n <= MAX_CHUNKS_PER_REQUEST))
            .and_then(|chunks| u32::try_from(chunks).ok())
            .and_then(NonZeroU32::new)
            .ok_or_else(|| corrupt("state chunk count"))?,
        model_id: text(payload, MODEL_ID)
            .ok_or_else(|| corrupt("state model id"))?
            .to_owned(),
        dim: integer(payload, DIM).ok_or_else(|| corrupt("state width"))?,
        owner: text(payload, OWNER_ID)
            .and_then(|owner| Uuid::parse_str(owner).ok())
            .ok_or_else(|| corrupt("state owner"))?,
        version: integer(payload, VERSION)
            .and_then(|version| i32::try_from(version).ok())
            .ok_or_else(|| corrupt("state version"))?,
        is_head: flag(IS_HEAD)?,
        kind: stored_kind(
            flag(IS_MEMORY)?,
            optional_text(payload, MEMORY_KIND, "state memory kind")?,
        )?,
        schema: optional_text(payload, SCHEMA_ID, "state schema")?.map(str::to_owned),
        owner_revision: stamp(OWNER_REVISION)?,
        head_revision: stamp(HEAD_REVISION)?,
    };
    Ok((
        entity,
        KeyState {
            landed: Some(landed),
            ..state
        },
    ))
}

/// What a state point says its entity is. Only a memory has a layer.
fn stored_kind(is_memory: bool, layer: Option<&str>) -> Result<VectorCandidateKind, StorageError> {
    match (is_memory, layer) {
        (false, None) => Ok(VectorCandidateKind::Goal),
        (true, None) => Ok(VectorCandidateKind::AnyMemory),
        (true, Some(layer)) => parse_memory_kind(layer)
            .map(VectorCandidateKind::Memory)
            .ok_or_else(|| corrupt("state memory kind")),
        (false, Some(_)) => Err(corrupt("state memory kind")),
    }
}

/// The state points Qdrant answered for `requested`: each once, each one
/// asked for; a key without a state point is absent.
pub(crate) fn key_states(
    points: &[RetrievedPoint],
    requested: &BTreeSet<Uuid>,
) -> Result<HashMap<Uuid, KeyState>, StorageError> {
    let mut states = HashMap::with_capacity(points.len());
    for point in points {
        let (entity, state) = key_state(point)?;
        if !requested.contains(&entity) || states.insert(entity, state).is_some() {
            return Err(corrupt("state lookup"));
        }
    }
    Ok(states)
}

/// The payload fields [`chunk`] reads: a read that only parses chunks asks
/// for these alone, and one that left a field out fails closed there.
pub(crate) const CHUNK_FIELDS: [&str; 6] = [
    KIND, ENTITY_ID, GENERATION, ATTEMPT_ID, PUBLISHED, HAS_VECTOR,
];

/// A chunk, reserved, holding its vector or published: its point id, its
/// key and the publication its attempt writes. Anything else fails closed.
pub(crate) fn chunk(point: &RetrievedPoint) -> Result<(Uuid, Uuid, Publication), StorageError> {
    let id = point_uuid(point.id.as_ref()).ok_or_else(|| corrupt("chunk id"))?;
    let payload = &point.payload;
    let entity = text(payload, ENTITY_ID).and_then(|entity| Uuid::parse_str(entity).ok());
    let generation =
        integer(payload, GENERATION).filter(|generation| (1..=STAMP_MAX).contains(generation));
    let attempt = attempt(payload, ATTEMPT_ID, "chunk attempt")?;
    match (
        text(payload, KIND),
        boolean(payload, PUBLISHED),
        boolean(payload, HAS_VECTOR),
        entity,
        generation,
        attempt,
    ) {
        (Some(CHUNK_KIND), Some(_), Some(_), Some(entity), Some(generation), Some(attempt)) => {
            Ok((
                id,
                entity,
                Publication {
                    generation,
                    attempt,
                },
            ))
        }
        _ => Err(corrupt("chunk")),
    }
}

/// A chunk a search scores, read with its components as they were put: its
/// key, the publication it belongs to, and those components, `width`
/// finite ones. A chunk without them, or one of another width, fails
/// closed.
pub(crate) fn chunk_vector(
    point: &RetrievedPoint,
    width: usize,
) -> Result<(Uuid, Publication, Vec<f32>), StorageError> {
    let (_, entity, publication) = chunk(point)?;
    if boolean(&point.payload, HAS_VECTOR) != Some(true) {
        return Err(corrupt("chunk vector"));
    }
    match point
        .vectors
        .as_ref()
        .and_then(|vectors| vectors.get_vector_by_name(RAW_VECTOR))
    {
        Some(Vector::Dense(dense))
            if dense.data.len() == width && dense.data.iter().all(|value| value.is_finite()) =>
        {
            Ok((entity, publication, dense.data))
        }
        _ => Err(corrupt("chunk vector")),
    }
}

/// The publication a search may rank `entity` by from the state it holds:
/// `None` when the key is absent or the filter does not admit what the
/// state holds. A state of another space fails closed.
pub(crate) fn rankable(
    entity: Uuid,
    state: &KeyState,
    space: &EmbeddingSpace,
    eligible: &Eligible,
) -> Result<Option<Committed>, StorageError> {
    let (Some(landed), Some(committed)) = (&state.landed, state.committed()) else {
        return Ok(None);
    };
    if landed.model_id != space.model_id()
        || i64::try_from(space.dim().width()).ok() != Some(landed.dim)
    {
        return Err(corrupt("state space"));
    }
    let matches = eligible.admits(
        MemoryId::new(entity),
        OwnerId::new(landed.owner),
        landed.is_head,
        landed.kind,
        landed.schema.as_deref(),
    );
    Ok(matches.then_some(committed))
}

/// A state point a search's own state filter returned: a present memory of
/// `space` that `eligible` admits, with its committed publication; `None`
/// for one a delete fenced and has not cleared yet ([`KeyState::cleared`]),
/// which is absent though its point still says present. Anything else
/// contradicts the filter, and the search fails closed.
pub(crate) fn listed(
    point: &RetrievedPoint,
    space: &EmbeddingSpace,
    eligible: &Eligible,
) -> Result<Option<(Uuid, KeyState, Committed)>, StorageError> {
    let (entity, state) = key_state(point)?;
    if state.cleared() {
        return Ok(None);
    }
    match rankable(entity, &state, space, eligible)? {
        Some(committed) => Ok(Some((entity, state, committed))),
        None => Err(corrupt("search state")),
    }
}

/// A memory scored exactly: the raw cosine of the best chunk of its
/// committed publication, and that publication.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Hit {
    pub(crate) entity: Uuid,
    pub(crate) score: f32,
    pub(crate) publication: Publication,
    /// The score the graph shortlisted it at, in Qdrant's own `f32`, which
    /// a page's floor is in too; `None` for a memory scored apart from the
    /// graph's shortlist.
    pub(crate) graph_score: Option<f32>,
}

/// A memory on the graph's shortlist: its id and the score of its best
/// chunk there. Nothing of the chunk's payload: Qdrant picks a group's chunk
/// before it reads the payload, so a chunk a delete or a replacement dropped
/// meanwhile comes back without one. The memory's state decides what it is
/// ranked by.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Shortlisted {
    pub(crate) entity: Uuid,
    pub(crate) score: f32,
}

/// The shortlist a grouped search answered, asked for at most `limit`
/// groups above zero outside `excluded`: one group per memory, none of
/// `excluded`, each with its one best chunk scoring a cosine above zero.
pub(crate) fn shortlist(
    response: QueryGroupsResponse,
    limit: u64,
    excluded: &BTreeSet<Uuid>,
) -> Result<Vec<Shortlisted>, StorageError> {
    let groups = response
        .result
        .ok_or_else(|| corrupt("search result"))?
        .groups;
    if groups.len() as u64 > limit {
        return Err(corrupt("search result size"));
    }
    let mut memories = BTreeSet::new();
    groups
        .into_iter()
        .map(|group| {
            let shortlisted = shortlisted(group)?;
            // The search asked for scores strictly above zero.
            if shortlisted.score <= 0.0 {
                return Err(corrupt("search score"));
            }
            if !excluded.contains(&shortlisted.entity) && memories.insert(shortlisted.entity) {
                Ok(shortlisted)
            } else {
                Err(corrupt("search group"))
            }
        })
        .collect()
}

fn shortlisted(group: PointGroup) -> Result<Shortlisted, StorageError> {
    let entity = match group.id.and_then(|id| id.kind) {
        Some(group_id::Kind::StringValue(id)) => Uuid::parse_str(&id).ok(),
        _ => None,
    }
    .ok_or_else(|| corrupt("search group id"))?;
    let [best] = <[_; 1]>::try_from(group.hits).map_err(|_| corrupt("search group size"))?;
    Ok(Shortlisted {
        entity,
        score: cosine(&best)?,
    })
}

/// Of `shortlist`, the memories a search may rank, each with the
/// publication its key's state commits: a memory whose key is absent, as
/// one deleted since the shortlist was read, or whose state the filter no
/// longer admits is left out.
pub(crate) fn admitted(
    shortlist: &[Shortlisted],
    states: &HashMap<Uuid, KeyState>,
    space: &EmbeddingSpace,
    eligible: &Eligible,
) -> Result<Vec<(Uuid, Committed)>, StorageError> {
    let mut admitted = Vec::with_capacity(shortlist.len());
    for shortlisted in shortlist {
        let Some(state) = states.get(&shortlisted.entity) else {
            continue;
        };
        if let Some(committed) = rankable(shortlisted.entity, state, space, eligible)? {
            admitted.push((shortlisted.entity, committed));
        }
    }
    Ok(admitted)
}

/// A hit's score as a cosine: finite and within `-1..=1`, give or take what
/// `f32` arithmetic strays. Anything else is not a cosine and is refused,
/// never clamped into one.
fn cosine(point: &ScoredPoint) -> Result<f32, StorageError> {
    if (-1.0 - SCORE_SLACK..=1.0 + SCORE_SLACK).contains(&point.score) {
        Ok(point.score)
    } else {
        Err(corrupt("search score"))
    }
}

/// The ids of a scroll page read from `offset`: strictly ascending, none
/// before `offset`, and a next offset past every one, so paging ends; an
/// empty page is the last. Returns the next offset.
pub(crate) fn scroll_page(
    points: &[RetrievedPoint],
    offset: Option<Uuid>,
    next: Option<&PointId>,
) -> Result<(Vec<Uuid>, Option<Uuid>), StorageError> {
    if points.is_empty() && next.is_some() {
        return Err(corrupt("scroll offset"));
    }
    let mut ids = Vec::with_capacity(points.len());
    for point in points {
        let id = point_uuid(point.id.as_ref()).ok_or_else(|| corrupt("scroll point id"))?;
        let ordered = match (ids.last(), offset) {
            (Some(last), _) => id > *last,
            (None, Some(floor)) => id >= floor,
            (None, None) => true,
        };
        if !ordered {
            return Err(corrupt("scroll order"));
        }
        ids.push(id);
    }
    let next = match next {
        None => None,
        Some(next) => {
            let next = point_uuid(Some(next)).ok_or_else(|| corrupt("scroll offset"))?;
            if ids.last().is_some_and(|last| next <= *last) {
                return Err(corrupt("scroll offset"));
            }
            Some(next)
        }
    };
    Ok((ids, next))
}

pub(crate) fn point_uuid(id: Option<&PointId>) -> Option<Uuid> {
    match id?.point_id_options.as_ref()? {
        point_id::PointIdOptions::Uuid(id) => Uuid::parse_str(id).ok(),
        point_id::PointIdOptions::Num(_) => None,
    }
}

pub(crate) fn integer(payload: &HashMap<String, Value>, key: &str) -> Option<i64> {
    match payload.get(key)?.kind.as_ref()? {
        Kind::IntegerValue(value) => Some(*value),
        _ => None,
    }
}

pub(crate) fn boolean(payload: &HashMap<String, Value>, key: &str) -> Option<bool> {
    match payload.get(key)?.kind.as_ref()? {
        Kind::BoolValue(value) => Some(*value),
        _ => None,
    }
}

/// The put attempt `key` names: `None` for the empty text a field holds
/// when it names none; anything but that or a UUID is `what`, unreadable.
fn attempt(
    payload: &HashMap<String, Value>,
    key: &str,
    what: &str,
) -> Result<Option<Uuid>, StorageError> {
    match text(payload, key) {
        Some("") => Ok(None),
        Some(id) => Uuid::parse_str(id).map(Some).map_err(|_| corrupt(what)),
        None => Err(corrupt(what)),
    }
}

/// Older points omit these fields. A new publication can also clear a label with an
/// explicit null. Reject any other non-string value.
fn optional_text<'a>(
    payload: &'a HashMap<String, Value>,
    key: &str,
    what: &str,
) -> Result<Option<&'a str>, StorageError> {
    match payload.get(key).map(|value| value.kind.as_ref()) {
        None | Some(Some(Kind::NullValue(_))) => Ok(None),
        Some(_) => text(payload, key).map(Some).ok_or_else(|| corrupt(what)),
    }
}

pub(crate) fn text<'a>(payload: &'a HashMap<String, Value>, key: &str) -> Option<&'a str> {
    match payload.get(key)?.kind.as_ref()? {
        Kind::StringValue(value) => Some(value),
        _ => None,
    }
}

#[cfg(test)]
#[path = "replies_tests.rs"]
mod tests;
