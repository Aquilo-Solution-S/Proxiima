use proxiima_core::storage_ports::{VectorCandidateFilter, VectorCandidateKind};
use proxiima_core::verbs::query::SupersessionStatus;
use proxiima_core::{EmbeddingDim, MemoryKind, UserId};
use qdrant_client::qdrant::{
    DenseVector, GroupId, GroupsResult, NamedVectorsOutput, SparseVector, UpdateResult,
    VectorOutput, VectorsOutput, vectors_output,
};

use super::*;

#[allow(clippy::needless_pass_by_value)] // Read as `unavailable(call(..))`.
fn unavailable<T: std::fmt::Debug>(result: Result<T, StorageError>) -> bool {
    matches!(result, Err(StorageError::Unavailable(_)))
}

#[test]
fn a_batch_counts_only_when_every_operation_completed() {
    let response = |statuses: &[UpdateStatus]| UpdateBatchResponse {
        result: statuses
            .iter()
            .map(|status| UpdateResult {
                operation_id: Some(1),
                status: *status as i32,
            })
            .collect(),
        ..UpdateBatchResponse::default()
    };
    let done = UpdateStatus::Completed;
    assert!(completed(&response(&[done, done]), 2).is_ok());
    assert!(unavailable(completed(&response(&[done]), 2)));
    assert!(unavailable(completed(&response(&[done, done, done]), 2)));
    for other in [
        UpdateStatus::Acknowledged,
        UpdateStatus::UnknownUpdateStatus,
        UpdateStatus::ClockRejected,
        UpdateStatus::WaitTimeout,
    ] {
        assert!(unavailable(completed(&response(&[done, other]), 2)));
    }
}

#[test]
fn collection_info_is_there_absent_or_unreadable() {
    let info = CollectionInfo::default();
    let answered = GetCollectionInfoResponse {
        result: Some(info.clone()),
        ..GetCollectionInfoResponse::default()
    };
    assert_eq!(collection_info(Ok(answered)).unwrap(), Some(info));
    assert!(unavailable(collection_info(Ok(
        GetCollectionInfoResponse::default()
    ))));
    let status = |code| QdrantError::ResponseError {
        status: tonic::Status::new(code, "x"),
    };
    assert_eq!(
        collection_info(Err(status(tonic::Code::NotFound))).unwrap(),
        None
    );
    assert!(unavailable(collection_info(Err(status(
        tonic::Code::Unavailable
    )))));
}

const OWNER: u128 = 10;
/// The attempt that committed [`landed_point`]'s publication.
const COMMITTED: Uuid = Uuid::from_u128(70);
/// The attempt that holds [`landed_point`]'s claim.
const ACTIVE: Uuid = Uuid::from_u128(80);

/// The state point of `entity` as this crate writes a landed key.
fn landed_point(entity: Uuid) -> RetrievedPoint {
    let payload = HashMap::from([
        (KIND.to_owned(), Value::from(STATE_KIND)),
        (ENTITY_ID.to_owned(), Value::from(entity.to_string())),
        (MODEL_ID.to_owned(), Value::from("m")),
        (DIM.to_owned(), Value::from(384_i64)),
        (PRESENT.to_owned(), Value::from(true)),
        (GENERATION.to_owned(), Value::from(7_i64)),
        (ACTIVE_ATTEMPT.to_owned(), Value::from(ACTIVE.to_string())),
        (
            COMMITTED_ATTEMPT.to_owned(),
            Value::from(COMMITTED.to_string()),
        ),
        (DELETE_FENCE.to_owned(), Value::from(3_i64)),
        (CLAIM_SEQ.to_owned(), Value::from(4_i64)),
        (
            OWNER_ID.to_owned(),
            Value::from(Uuid::from_u128(OWNER).to_string()),
        ),
        (OWNER_REVISION.to_owned(), Value::from(2_i64)),
        (IS_HEAD.to_owned(), Value::from(true)),
        (HEAD_REVISION.to_owned(), Value::from(0_i64)),
        (METADATA_SYNC_PENDING.to_owned(), Value::from(false)),
        (VERSION.to_owned(), Value::from(1_i64)),
        (IS_MEMORY.to_owned(), Value::from(true)),
        (CHUNK_COUNT.to_owned(), Value::from(2_i64)),
    ]);
    RetrievedPoint {
        id: Some(PointId::from(entity.to_string())),
        payload,
        ..RetrievedPoint::default()
    }
}

#[test]
fn a_state_point_is_read_whole_or_refused() {
    let entity = Uuid::from_u128(1);
    let (id, state) = key_state(&landed_point(entity)).unwrap();
    assert_eq!(id, entity);
    assert_eq!(
        (state.generation, state.active, state.claim_seq, state.fence),
        (7, Some(ACTIVE), 4, 3)
    );
    assert_eq!(state.landed.as_ref().unwrap().owner_revision, 2);
    assert_eq!(state.landed.as_ref().unwrap().owner, Uuid::from_u128(OWNER));
    assert_eq!(
        state.committed(),
        Some(Committed {
            publication: Publication {
                generation: 7,
                attempt: COMMITTED
            },
            chunks: NonZeroU32::new(2).unwrap(),
        })
    );

    // A claimed or fenced key without entry fields or revisions, as a
    // delete leaves it, is absent, not broken.
    let mut skeleton = landed_point(entity);
    skeleton.payload.insert(PRESENT.into(), Value::from(false));
    skeleton
        .payload
        .insert(GENERATION.into(), Value::from(0_i64));
    skeleton
        .payload
        .insert(COMMITTED_ATTEMPT.into(), Value::from(""));
    for field in [
        OWNER_ID,
        OWNER_REVISION,
        IS_HEAD,
        HEAD_REVISION,
        VERSION,
        IS_MEMORY,
        MODEL_ID,
        DIM,
        CHUNK_COUNT,
    ] {
        skeleton.payload.remove(field);
    }
    let (_, absent) = key_state(&skeleton).unwrap();
    assert_eq!((absent.landed, absent.active), (None, Some(ACTIVE)));
    let mut unclaimed = skeleton.clone();
    unclaimed
        .payload
        .insert(ACTIVE_ATTEMPT.into(), Value::from(""));
    assert_eq!(key_state(&unclaimed).unwrap().1.active, None);

    let broken: [(&str, Option<Value>); 24] = [
        (KIND, Some(Value::from("chunk"))),
        (KIND, None),
        (ENTITY_ID, Some(Value::from(Uuid::from_u128(2).to_string()))),
        (PRESENT, Some(Value::from(1_i64))),
        (GENERATION, None),
        (GENERATION, Some(Value::from(-1_i64))),
        (GENERATION, Some(Value::from(STAMP_MAX + 1))),
        (ACTIVE_ATTEMPT, None),
        (ACTIVE_ATTEMPT, Some(Value::from("not a uuid"))),
        (COMMITTED_ATTEMPT, None),
        (COMMITTED_ATTEMPT, Some(Value::from(""))),
        (COMMITTED_ATTEMPT, Some(Value::from(1_i64))),
        (DELETE_FENCE, Some(Value::from(1.5))),
        (CLAIM_SEQ, None),
        (CLAIM_SEQ, Some(Value::from(-1_i64))),
        // No claim can follow it.
        (CLAIM_SEQ, Some(Value::from(i64::MAX))),
        (OWNER_REVISION, None),
        (HEAD_REVISION, Some(Value::from("0"))),
        (METADATA_SYNC_PENDING, None),
        (OWNER_ID, Some(Value::from("not a uuid"))),
        (VERSION, Some(Value::from(i64::from(i32::MAX) + 1))),
        (IS_HEAD, None),
        (IS_MEMORY, Some(Value::from("yes"))),
        (MODEL_ID, None),
    ];
    for (field, value) in broken {
        let mut point = landed_point(entity);
        match value.clone() {
            Some(value) => point.payload.insert(field.into(), value),
            None => point.payload.remove(field),
        };
        assert!(unavailable(key_state(&point)), "{field}: {value:?}");
    }
    let mut unborn = landed_point(entity);
    unborn.payload.insert(GENERATION.into(), Value::from(0_i64));
    assert!(unavailable(key_state(&unborn)), "present at generation 0");
    let mut ghost = skeleton.clone();
    ghost.payload.insert(GENERATION.into(), Value::from(4_i64));
    assert!(unavailable(key_state(&ghost)), "absent at a generation");
    let mut orphan = skeleton.clone();
    orphan
        .payload
        .insert(COMMITTED_ATTEMPT.into(), Value::from(COMMITTED.to_string()));
    assert!(
        unavailable(key_state(&orphan)),
        "absent with a committed attempt"
    );
    let mut numbered = landed_point(entity);
    numbered.id = Some(PointId::from(5_u64));
    assert!(unavailable(key_state(&numbered)));
}

#[test]
fn a_committed_publication_says_how_many_chunks_it_has() {
    let entity = Uuid::from_u128(1);
    let past = i64::try_from(crate::index::MAX_CHUNKS_PER_REQUEST).unwrap() + 1;
    for chunks in [
        None,
        Some(0_i64),
        Some(-2),
        Some(past),
        Some(i64::from(u32::MAX) + 1),
    ] {
        let mut point = landed_point(entity);
        match chunks {
            Some(chunks) => point
                .payload
                .insert(CHUNK_COUNT.into(), Value::from(chunks)),
            None => point.payload.remove(CHUNK_COUNT),
        };
        assert!(unavailable(key_state(&point)), "{chunks:?}");
    }
    let mut text = landed_point(entity);
    text.payload.insert(CHUNK_COUNT.into(), Value::from("2"));
    assert!(unavailable(key_state(&text)));
}

#[test]
fn a_publication_its_fence_reaches_is_absent_whatever_the_point_holds() {
    let entity = Uuid::from_u128(1);
    // A delete at 7 or above raised the fence and stopped before it cleared
    // the publication of generation 7.
    for fence in [7_i64, 8, STAMP_MAX] {
        let mut fenced = landed_point(entity);
        fenced
            .payload
            .insert(DELETE_FENCE.into(), Value::from(fence));
        let (_, state) = key_state(&fenced).unwrap();
        assert!(state.cleared(), "{fence}");
        assert_eq!((state.publication(), state.generation), (None, 7));
        let all = eligible(&[OWNER], &[1], SupersessionStatus::IncludeSuperseded);
        assert_eq!(rankable(entity, &state, &space(), &all).unwrap(), None);
        assert_eq!(listed(&fenced, &space(), &all).unwrap(), None);
    }
    // Below the generation the fence leaves it present.
    let (_, state) = key_state(&landed_point(entity)).unwrap();
    assert!(!state.cleared());
    let (_, absent) = key_state(&{
        let mut point = landed_point(entity);
        point.payload.insert(PRESENT.into(), Value::from(false));
        point.payload.insert(GENERATION.into(), Value::from(0_i64));
        point
            .payload
            .insert(COMMITTED_ATTEMPT.into(), Value::from(""));
        point
    })
    .unwrap();
    assert!(!absent.cleared());
}

#[test]
fn a_lookup_answers_each_asked_key_once() {
    let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let asked = BTreeSet::from([a, b]);
    let states = key_states(&[landed_point(a)], &asked).unwrap();
    assert_eq!(states.keys().copied().collect::<Vec<_>>(), [a]);
    assert!(unavailable(key_states(
        &[landed_point(a), landed_point(a)],
        &asked
    )));
    assert!(unavailable(key_states(
        &[landed_point(Uuid::from_u128(3))],
        &asked
    )));
}

fn space() -> EmbeddingSpace {
    EmbeddingSpace::new("m", EmbeddingDim::D384)
}

fn eligible(owners: &[u128], memories: &[u128], supersession: SupersessionStatus) -> Eligible {
    Eligible::new(&VectorCandidateFilter {
        owners: owners
            .iter()
            .map(|owner| OwnerId::from(UserId::new(Uuid::from_u128(*owner))))
            .collect(),
        memories: memories
            .iter()
            .map(|memory| MemoryId::new(Uuid::from_u128(*memory)))
            .collect(),
        supersession,
        ..VectorCandidateFilter::default()
    })
}

#[test]
fn a_looked_up_state_is_ranked_only_as_the_filter_admits_it() {
    let entity = Uuid::from_u128(1);
    let (_, state) = key_state(&landed_point(entity)).unwrap();
    let heads = SupersessionStatus::HeadsOnly;
    let all = SupersessionStatus::IncludeSuperseded;
    let rank = |eligible: &Eligible, state: &KeyState| {
        rankable(entity, state, &space(), eligible)
            .unwrap()
            .map(|committed| committed.publication.generation)
    };
    assert_eq!(rank(&eligible(&[OWNER], &[], heads), &state), Some(7));
    assert_eq!(rank(&eligible(&[], &[1], heads), &state), Some(7));
    assert_eq!(rank(&eligible(&[11], &[], heads), &state), None);
    let mut superseded = state.clone();
    superseded.landed.as_mut().unwrap().is_head = false;
    assert_eq!(rank(&eligible(&[OWNER], &[], heads), &superseded), None);
    assert_eq!(rank(&eligible(&[OWNER], &[], all), &superseded), Some(7));
    let mut goal = state.clone();
    goal.landed.as_mut().unwrap().kind = VectorCandidateKind::Goal;
    assert_eq!(rank(&eligible(&[OWNER], &[], all), &goal), None);
    let goals = classed(&[], VectorCandidateKind::Goal);
    assert_eq!(rank(&goals, &goal), Some(7));
    assert_eq!(rank(&goals, &state), None);
    let absent = KeyState {
        generation: 0,
        landed: None,
        ..state.clone()
    };
    assert_eq!(rank(&eligible(&[OWNER], &[], all), &absent), None);
    for other in [
        EmbeddingSpace::new("n", EmbeddingDim::D384),
        EmbeddingSpace::new("m", EmbeddingDim::D768),
    ] {
        assert!(unavailable(rankable(
            entity,
            &state,
            &other,
            &eligible(&[OWNER], &[], all)
        )));
    }
}

#[test]
fn a_listed_state_that_contradicts_the_search_filter_fails_closed() {
    let entity = Uuid::from_u128(1);
    let heads = eligible(&[OWNER], &[], SupersessionStatus::HeadsOnly);
    assert_eq!(
        listed(&landed_point(entity), &space(), &heads)
            .unwrap()
            .unwrap()
            .0,
        entity
    );
    let change = |field: &str, value: Value| {
        let mut point = landed_point(entity);
        point.payload.insert(field.into(), value);
        point
    };
    for (point, filter) in [
        (change(IS_MEMORY, Value::from(false)), &heads),
        (change(IS_HEAD, Value::from(false)), &heads),
        (
            change(OWNER_ID, Value::from(Uuid::from_u128(11).to_string())),
            &heads,
        ),
        (change(MODEL_ID, Value::from("n")), &heads),
        (change(DIM, Value::from(768_i64)), &heads),
        (
            {
                let mut point = change(PRESENT, Value::from(false));
                point.payload.insert(GENERATION.into(), Value::from(0_i64));
                point
                    .payload
                    .insert(COMMITTED_ATTEMPT.into(), Value::from(""));
                point
            },
            &heads,
        ),
    ] {
        assert!(
            unavailable(listed(&point, &space(), filter)),
            "{:?}",
            point.payload
        );
    }
}

/// A chunk hit of publication `generation` by [`COMMITTED`], naming
/// `entity` in its payload.
fn scored(id: Option<u128>, score: f32, generation: Option<i64>) -> ScoredPoint {
    let mut payload = HashMap::from([
        (
            ENTITY_ID.to_owned(),
            Value::from(Uuid::from_u128(9).to_string()),
        ),
        (ATTEMPT_ID.to_owned(), Value::from(COMMITTED.to_string())),
    ]);
    if let Some(generation) = generation {
        payload.insert(GENERATION.to_owned(), Value::from(generation));
    }
    ScoredPoint {
        id: id.map(|id| PointId::from(Uuid::from_u128(id).to_string())),
        score,
        payload,
        ..ScoredPoint::default()
    }
}

fn group(id: Option<group_id::Kind>, hit: ScoredPoint) -> PointGroup {
    PointGroup {
        id: id.map(|kind| GroupId { kind: Some(kind) }),
        hits: vec![hit],
        lookup: None,
    }
}

fn named(entity: Uuid) -> group_id::Kind {
    group_id::Kind::StringValue(entity.to_string())
}

fn answered(groups: Vec<PointGroup>) -> QueryGroupsResponse {
    QueryGroupsResponse {
        result: Some(GroupsResult { groups }),
        ..QueryGroupsResponse::default()
    }
}

fn publication(generation: i64) -> Publication {
    Publication {
        generation,
        attempt: COMMITTED,
    }
}

fn committed(generation: i64) -> Committed {
    Committed {
        publication: publication(generation),
        chunks: NonZeroU32::new(2).unwrap(),
    }
}

#[test]
fn a_shortlist_answers_one_best_chunk_per_memory() {
    let entity = Uuid::from_u128(9);
    let other = Uuid::from_u128(8);
    let none = BTreeSet::new();
    let good = |chunk, score| group(Some(named(entity)), scored(Some(chunk), score, Some(4)));
    assert_eq!(
        shortlist(answered(vec![good(100, 0.25)]), 1, &none).unwrap(),
        [Shortlisted {
            entity,
            score: 0.25
        }]
    );
    // Cosines in `f32` may stray just past the unit range.
    assert!(shortlist(answered(vec![good(100, 1.000_05)]), 1, &none).is_ok());
    assert!(shortlist(answered(vec![good(100, f32::MIN_POSITIVE / 2.0)]), 1, &none).is_ok());
    assert!(
        shortlist(answered(Vec::new()), 1, &none)
            .unwrap()
            .is_empty()
    );
    assert!(unavailable(shortlist(
        QueryGroupsResponse::default(),
        1,
        &none
    )));
    let mut two = good(100, 0.25);
    two.hits.push(two.hits[0].clone());
    let mut empty = good(100, 0.25);
    empty.hits.clear();
    for (bad, limit) in [
        (vec![group(None, scored(Some(100), 0.25, Some(4)))], 1),
        (
            vec![group(
                Some(group_id::Kind::UnsignedValue(9)),
                scored(Some(100), 0.25, Some(4)),
            )],
            1,
        ),
        (
            vec![group(
                Some(group_id::Kind::StringValue("x".into())),
                scored(Some(100), 0.25, Some(4)),
            )],
            1,
        ),
        (vec![good(100, f32::NAN)], 1),
        (vec![good(100, f32::INFINITY)], 1),
        (vec![good(100, f32::NEG_INFINITY)], 1),
        (vec![good(100, 5.0)], 1),
        (vec![good(100, 1.01)], 1),
        // The search asked for scores strictly above zero.
        (vec![good(100, 0.0)], 1),
        (vec![good(100, -0.1)], 1),
        (vec![good(100, -1.000_05)], 1),
        (vec![good(100, 0.5), good(101, 0.25)], 2),
        (
            vec![
                good(100, 0.5),
                group(Some(named(other)), scored(Some(101), 0.25, Some(4))),
            ],
            1,
        ),
        (vec![two], 1),
        (vec![empty], 1),
    ] {
        assert!(
            unavailable(shortlist(answered(bad.clone()), limit, &none)),
            "{bad:?} limit {limit}"
        );
    }
    // A memory the search excluded is never an answer.
    let read = BTreeSet::from([entity]);
    assert!(unavailable(shortlist(
        answered(vec![good(100, 0.25)]),
        1,
        &read
    )));
    assert!(shortlist(answered(vec![good(100, 0.25)]), 1, &BTreeSet::from([other])).is_ok());
}

/// Qdrant picks a group's chunk before it reads the payload: a chunk a
/// delete or a replacement dropped in between comes back without one. Such
/// a shortlist is read whole, and its memories are ranked as their states
/// stand: a deleted one is left out, without failing the search.
#[test]
fn a_shortlisted_chunk_dropped_before_its_payload_was_read_is_ranked_by_its_state() {
    let (kept, deleted, fenced) = (Uuid::from_u128(9), Uuid::from_u128(8), Uuid::from_u128(7));
    let bare = |entity: Uuid, score| {
        group(
            Some(named(entity)),
            ScoredPoint {
                id: Some(PointId::from(Uuid::from_u128(100).to_string())),
                score,
                ..ScoredPoint::default()
            },
        )
    };
    let page = shortlist(
        answered(vec![bare(kept, 0.5), bare(deleted, 0.4), bare(fenced, 0.3)]),
        3,
        &BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(
        page.iter().map(|hit| hit.entity).collect::<Vec<_>>(),
        [kept, deleted, fenced]
    );
    let (_, landed) = key_state(&landed_point(kept)).unwrap();
    // A delete that raised its fence and stopped before it cleared.
    let mut cut = landed_point(fenced);
    cut.payload
        .insert(DELETE_FENCE.to_owned(), Value::from(7_i64));
    let (_, cut) = key_state(&cut).unwrap();
    let states = HashMap::from([(kept, landed), (fenced, cut)]);
    let filter = eligible(&[OWNER], &[], SupersessionStatus::HeadsOnly);
    assert_eq!(
        admitted(&page, &states, &space(), &filter).unwrap(),
        [(kept, committed(7))]
    );
}

/// A chunk of [`COMMITTED`]'s publication 4 of entity 9 as a search reads
/// it, with `values` as its vector.
fn chunk_with(values: Vec<f32>) -> RetrievedPoint {
    let mut point = chunk_point(Uuid::from_u128(9));
    point.payload.extend([
        (GENERATION.to_owned(), Value::from(4_i64)),
        (ATTEMPT_ID.to_owned(), Value::from(COMMITTED.to_string())),
        (PUBLISHED.to_owned(), Value::from(true)),
        (HAS_VECTOR.to_owned(), Value::from(true)),
    ]);
    point.vectors = Some(named_vector(
        RAW_VECTOR,
        Vector::Dense(DenseVector { data: values }),
    ));
    point
}

fn named_vector(name: &str, vector: Vector) -> VectorsOutput {
    VectorsOutput {
        vectors_options: Some(vectors_output::VectorsOptions::Vectors(
            NamedVectorsOutput {
                vectors: HashMap::from([(
                    name.to_owned(),
                    VectorOutput {
                        vector: Some(vector),
                        ..VectorOutput::default()
                    },
                )]),
            },
        )),
    }
}

#[test]
fn a_scored_chunk_holds_its_vector_whole_or_is_refused() {
    let (entity, scored, vector) = chunk_vector(&chunk_with(vec![0.6, 0.8, 0.0]), 3).unwrap();
    assert_eq!((entity, scored), (Uuid::from_u128(9), publication(4)));
    assert_eq!(vector, [0.6, 0.8, 0.0]);

    let mut unattached = chunk_with(vec![0.6, 0.8, 0.0]);
    unattached
        .payload
        .insert(HAS_VECTOR.to_owned(), Value::from(false));
    let mut missing = chunk_with(Vec::new());
    missing.vectors = None;
    // The vector the graph searches, scaled to unit length, is not the one
    // a search scores.
    let mut renamed = chunk_with(Vec::new());
    renamed.vectors = Some(named_vector(
        "chunk",
        Vector::Dense(DenseVector {
            data: vec![0.6, 0.8, 0.0],
        }),
    ));
    let mut sparse = chunk_with(Vec::new());
    sparse.vectors = Some(named_vector(
        RAW_VECTOR,
        Vector::Sparse(SparseVector {
            values: vec![1.0],
            indices: vec![0],
        }),
    ));
    for bad in [
        chunk_with(vec![0.6, 0.8]),
        chunk_with(vec![0.6, 0.8, 0.0, 0.0]),
        chunk_with(vec![0.6, f32::NAN, 0.0]),
        chunk_with(vec![f32::INFINITY, 0.0, 0.0]),
        unattached,
        missing,
        renamed,
        sparse,
    ] {
        assert!(unavailable(chunk_vector(&bad, 3)), "{bad:?}");
    }
}

/// A search reads a chunk by [`CHUNK_FIELDS`] alone, and parses it as the
/// whole published chunk.
#[test]
fn a_chunk_read_by_its_fields_alone_parses_as_the_whole_one() {
    let mut whole = chunk_with(vec![0.6, 0.8, 0.0]);
    whole.payload.extend([
        (
            OWNER_ID.to_owned(),
            Value::from(Uuid::from_u128(3).to_string()),
        ),
        (OWNER_REVISION.to_owned(), Value::from(0_i64)),
        (IS_HEAD.to_owned(), Value::from(true)),
        (HEAD_REVISION.to_owned(), Value::from(0_i64)),
        (IS_MEMORY.to_owned(), Value::from(true)),
    ]);
    let mut selected = whole.clone();
    selected
        .payload
        .retain(|field, _| CHUNK_FIELDS.contains(&field.as_str()));
    assert_eq!(
        chunk_vector(&selected, 3).unwrap(),
        chunk_vector(&whole, 3).unwrap()
    );
}

fn at(id: u128) -> RetrievedPoint {
    RetrievedPoint {
        id: Some(PointId::from(Uuid::from_u128(id).to_string())),
        ..RetrievedPoint::default()
    }
}

fn offset(id: u128) -> PointId {
    PointId::from(Uuid::from_u128(id).to_string())
}

#[test]
fn a_scroll_page_ascends_and_its_next_offset_advances() {
    let u = Uuid::from_u128;
    assert_eq!(
        scroll_page(&[at(2), at(3)], Some(u(2)), Some(&offset(4))).unwrap(),
        (vec![u(2), u(3)], Some(u(4)))
    );
    assert_eq!(scroll_page(&[], None, None).unwrap(), (Vec::new(), None));
    assert_eq!(
        scroll_page(&[], Some(u(2)), None).unwrap(),
        (Vec::new(), None)
    );
    for (points, from, next) in [
        (vec![at(3), at(2)], None, None),
        (vec![at(2), at(2)], None, None),
        (vec![at(1)], Some(2), None),
        (vec![at(2), at(3)], None, Some(3)),
        (vec![at(2), at(3)], None, Some(1)),
        // An empty page that names a next one would page forever.
        (Vec::new(), Some(2), Some(3)),
        (Vec::new(), None, Some(3)),
    ] {
        let next = next.map(offset);
        assert!(
            unavailable(scroll_page(&points, from.map(u), next.as_ref())),
            "{points:?} from {from:?} next {next:?}"
        );
    }
    let numbered = PointId::from(5_u64);
    assert!(unavailable(scroll_page(&[at(1)], None, Some(&numbered))));
}

/// A reservation as this crate writes it.
fn chunk_point(entity: Uuid) -> RetrievedPoint {
    RetrievedPoint {
        id: Some(PointId::from(Uuid::from_u128(90).to_string())),
        payload: HashMap::from([
            (KIND.to_owned(), Value::from(CHUNK_KIND)),
            (ENTITY_ID.to_owned(), Value::from(entity.to_string())),
            (GENERATION.to_owned(), Value::from(9_i64)),
            (ATTEMPT_ID.to_owned(), Value::from(ACTIVE.to_string())),
            (PUBLISHED.to_owned(), Value::from(false)),
            (HAS_VECTOR.to_owned(), Value::from(false)),
        ]),
        ..RetrievedPoint::default()
    }
}

#[test]
fn a_chunk_is_read_whole_or_refused_whatever_step_it_reached() {
    let entity = Uuid::from_u128(1);
    let read = (
        Uuid::from_u128(90),
        entity,
        Publication {
            generation: 9,
            attempt: ACTIVE,
        },
    );
    assert_eq!(chunk(&chunk_point(entity)).unwrap(), read);
    // One holding its vector, then published, is read alike.
    let mut attached = chunk_point(entity);
    attached
        .payload
        .insert(HAS_VECTOR.to_owned(), Value::from(true));
    assert_eq!(chunk(&attached).unwrap(), read);
    attached
        .payload
        .insert(PUBLISHED.to_owned(), Value::from(true));
    assert_eq!(chunk(&attached).unwrap(), read);
    let broken: [(&str, Option<Value>); 8] = [
        (KIND, Some(Value::from(STATE_KIND))),
        (PUBLISHED, None),
        (HAS_VECTOR, None),
        (ENTITY_ID, Some(Value::from("not a uuid"))),
        (GENERATION, Some(Value::from(0_i64))),
        (GENERATION, None),
        (ATTEMPT_ID, Some(Value::from(""))),
        (ATTEMPT_ID, None),
    ];
    for (field, value) in broken {
        let mut point = chunk_point(entity);
        match value.clone() {
            Some(value) => point.payload.insert(field.into(), value),
            None => point.payload.remove(field),
        };
        assert!(unavailable(chunk(&point)), "{field}: {value:?}");
    }
    let mut numbered = chunk_point(entity);
    numbered.id = Some(PointId::from(5_u64));
    assert!(unavailable(chunk(&numbered)));
}

/// Build a committed point with optional kind and schema labels.
fn classed_point(entity: Uuid, kind: Option<&str>, schema: Option<&str>) -> RetrievedPoint {
    let mut point = landed_point(entity);
    if let Some(kind) = kind {
        point
            .payload
            .insert(MEMORY_KIND.to_owned(), Value::from(kind));
    }
    if let Some(schema) = schema {
        point
            .payload
            .insert(SCHEMA_ID.to_owned(), Value::from(schema));
    }
    point
}

fn classed(schemas: &[&str], kind: VectorCandidateKind) -> Eligible {
    Eligible::new(&VectorCandidateFilter {
        owners: vec![OwnerId::from(UserId::new(Uuid::from_u128(OWNER)))],
        schema_ids: schemas
            .iter()
            .map(|schema| proxiima_core::SchemaId::new((*schema).to_owned()))
            .collect(),
        kind,
        ..VectorCandidateFilter::default()
    })
}

#[test]
fn a_state_reads_its_memory_kind_and_schema_or_none_where_not_stored() {
    let entity = Uuid::from_u128(1);
    let landed = |point: &RetrievedPoint| key_state(point).unwrap().1.landed.unwrap();
    let legacy = landed(&landed_point(entity));
    assert_eq!(
        (legacy.kind, legacy.schema),
        (VectorCandidateKind::AnyMemory, None)
    );
    let full = landed(&classed_point(entity, Some("Perspective"), Some("s/a")));
    assert_eq!(
        (full.kind, full.schema.as_deref()),
        (
            VectorCandidateKind::Memory(MemoryKind::Perspective),
            Some("s/a")
        )
    );
    let fact = VectorCandidateKind::Memory(MemoryKind::Fact);
    let kind_only = landed(&classed_point(entity, Some("Fact"), None));
    assert_eq!((kind_only.kind, kind_only.schema), (fact, None));

    let change = |field: &str, value: Value| {
        let mut point = classed_point(entity, Some("Fact"), Some("s/a"));
        point.payload.insert(field.into(), value);
        point
    };
    for bad in [
        change(MEMORY_KIND, Value::from("Goal")),
        change(MEMORY_KIND, Value::from("fact")),
        change(MEMORY_KIND, Value::from(1_i64)),
        change(SCHEMA_ID, Value::from(true)),
        // Only a memory has a layer.
        change(IS_MEMORY, Value::from(false)),
    ] {
        assert!(unavailable(key_state(&bad)), "{bad:?}");
    }
    // A field a commit names no value for holds null: unknown, as absent.
    let null = || Value {
        kind: Some(Kind::NullValue(0)),
    };
    let mut nulled = classed_point(entity, Some("Fact"), None);
    nulled.payload.insert(SCHEMA_ID.into(), null());
    let nulled = landed(&nulled);
    assert_eq!((nulled.kind, nulled.schema), (fact, None));
    // A Goal has no layer, absent or null, and a schema since puts name one.
    let mut goal = classed_point(entity, None, Some("g/a"));
    goal.payload.insert(IS_MEMORY.into(), Value::from(false));
    let read = landed(&goal);
    assert_eq!(
        (read.kind, read.schema.as_deref()),
        (VectorCandidateKind::Goal, Some("g/a"))
    );
    goal.payload.insert(MEMORY_KIND.into(), null());
    goal.payload.insert(SCHEMA_ID.into(), null());
    let read = landed(&goal);
    assert_eq!((read.kind, read.schema), (VectorCandidateKind::Goal, None));
}

/// `Proxiima.Search.vectorSchemaEligible`: each field narrows on its own,
/// and a field the publication does not hold passes that field alone.
#[test]
fn a_schema_or_kind_filter_admits_its_class_and_what_lacks_the_field() {
    let entity = Uuid::from_u128(1);
    let rank = |eligible: &Eligible, point: &RetrievedPoint| {
        let (_, state) = key_state(point).unwrap();
        rankable(entity, &state, &space(), eligible)
            .unwrap()
            .is_some()
    };
    let fact_a = classed_point(entity, Some("Fact"), Some("s/a"));
    let fact_b = classed_point(entity, Some("Fact"), Some("s/b"));
    let view_a = classed_point(entity, Some("Perspective"), Some("s/a"));
    let fact_unknown_schema = classed_point(entity, Some("Fact"), None);
    let view_unknown_schema = classed_point(entity, Some("Perspective"), None);
    let legacy = landed_point(entity);
    let goal_of = |schema| {
        let mut point = classed_point(entity, None, schema);
        point.payload.insert(IS_MEMORY.into(), Value::from(false));
        point
    };
    let (goal_a, goal_unknown_schema) = (goal_of(Some("s/a")), goal_of(None));
    let any = VectorCandidateKind::AnyMemory;
    let fact = VectorCandidateKind::Memory(MemoryKind::Fact);
    let goal = VectorCandidateKind::Goal;
    for (eligible, point, admitted) in [
        // No class filter admits every class.
        (classed(&[], any), &fact_a, true),
        (classed(&[], any), &view_a, true),
        (classed(&[], any), &legacy, true),
        // A schema filter: membership, or no schema stored.
        (classed(&["s/a"], any), &fact_a, true),
        (classed(&["s/a"], any), &fact_b, false),
        (classed(&["s/b", "s/a"], any), &fact_b, true),
        (classed(&["s/a"], any), &fact_unknown_schema, true),
        (classed(&["s/a"], any), &legacy, true),
        // A kind filter: the kind, or no kind stored.
        (classed(&[], fact), &fact_a, true),
        (classed(&[], fact), &view_a, false),
        (classed(&[], fact), &legacy, true),
        // Both, conjunctively; an unknown schema never passes a known kind.
        (classed(&["s/a"], fact), &fact_a, true),
        (classed(&["s/a"], fact), &view_a, false),
        (classed(&["s/a"], fact), &fact_b, false),
        (classed(&["s/a"], fact), &fact_unknown_schema, true),
        (classed(&["s/a"], fact), &view_unknown_schema, false),
        (classed(&["s/a"], fact), &legacy, true),
        // Memories or Goals, never both, whatever labels are missing.
        (classed(&[], any), &goal_unknown_schema, false),
        (classed(&["s/a"], fact), &goal_a, false),
        (classed(&[], goal), &legacy, false),
        (classed(&["s/a"], goal), &fact_a, false),
        // A Goal's schema narrows as a memory's does.
        (classed(&["s/a"], goal), &goal_a, true),
        (classed(&["s/b"], goal), &goal_a, false),
        (classed(&["s/b"], goal), &goal_unknown_schema, true),
    ] {
        assert_eq!(rank(&eligible, point), admitted, "{eligible:?} {point:?}");
    }
    // The class narrows the owner route and the exact memory route alike.
    let exact = Eligible::new(&VectorCandidateFilter {
        memories: vec![MemoryId::new(entity)],
        kind: fact,
        ..VectorCandidateFilter::default()
    });
    assert!(rank(&exact, &fact_a));
    assert!(!rank(&exact, &view_a));
    // A listed state the class filter should have kept out fails closed.
    assert!(unavailable(listed(&view_a, &space(), &classed(&[], fact))));
}
