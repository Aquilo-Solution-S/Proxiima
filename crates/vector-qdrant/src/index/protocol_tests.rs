//! The write protocol against a live Qdrant, request by request: a put on
//! one index pauses at a seam between two of its requests while a second
//! index, as another process would hold, writes the same key; or a put
//! stops for good there, as a crashed writer would, and is retried. Each run
//! ends where the ledger's rules end, and the raw points show what a writer
//! left behind.

#[path = "../../tests/common/mod.rs"]
mod common;

use common::{Chunk, Scratch, at, fact, id};
use proxiima_core::UserId;
use proxiima_core::storage_ports::{VectorCandidate, VectorCandidateKind, VectorEntry};
use proxiima_core::verbs::query::SupersessionStatus;

use super::search::{PageFill, Pause, Search, candidate_filter, next_band, rank};
use super::write::{PreparedPut, Seam, commit_operations, skeleton};
use super::*;
use crate::cosine::normalize_for_cosine;
use crate::layout::{CHUNK_KIND, CHUNK_VECTOR, DELETE_FENCE, SCHEMA_ID, chunk_point_id};
use crate::replies::{Eligible, Shortlisted};

/// Every seam of a put, in order.
const SEAMS: [Seam; 7] = [
    Seam::Claim,
    Seam::Reserve,
    Seam::Barrier,
    Seam::Attach,
    Seam::Publish,
    Seam::Commit,
    Seam::Collect,
];

fn owner(n: u128) -> OwnerId {
    OwnerId::from(UserId::new(Uuid::from_u128(n)))
}

fn space() -> EmbeddingSpace {
    EmbeddingSpace::new("m", EmbeddingDim::D384)
}

fn key(entity: Uuid) -> VectorKey {
    VectorKey {
        entity_id: entity,
        space: space(),
    }
}

fn target(entity: Uuid, generation: i64) -> [VectorMetadataTarget; 1] {
    [VectorMetadataTarget {
        key: key(entity),
        generation,
    }]
}

fn stamp(value: i64) -> Stamp {
    Stamp::new(value, "test").unwrap()
}

fn entry_put(
    entity: Uuid,
    owner: OwnerId,
    generation: i64,
    vectors: &[SpaceVector],
) -> VectorPut<'_> {
    VectorPut {
        schema_id: None,
        entity: fact(entity),
        owner,
        version: 1,
        generation,
        is_head: true,
        vectors,
    }
}

/// The one put of `entity` as `prepare` checks it.
fn prepared(
    entity: Uuid,
    owner: OwnerId,
    generation: i64,
    vectors: &[SpaceVector],
) -> PreparedPut<'_> {
    let mut spaces = prepare(&[entry_put(entity, owner, generation, vectors)]).unwrap();
    spaces.pop_first().unwrap().1.1.pop().unwrap()
}

/// Run `put` on `index`; at seam `at`, run `between`. With `stop`, end at
/// that seam as a crashed writer would.
async fn put_at<F: Future<Output = ()>>(
    index: &QdrantVectorIndex,
    put: &PreparedPut<'_>,
    at: Seam,
    stop: Option<Seam>,
    between: impl FnOnce() -> F,
) -> Result<(), StorageError> {
    let collection = index.collection(&put.space);
    index.ensure(&collection, put.space.dim()).await.unwrap();
    let mut between = Some(between);
    let mut dispatched = BTreeSet::new();
    index
        .put_slice(
            &collection,
            std::slice::from_ref(put),
            &mut dispatched,
            &mut |seam| {
                let run = if seam == at { between.take() } else { None };
                async move {
                    if let Some(run) = run {
                        run().await;
                    }
                    if stop == Some(seam) {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                }
            },
        )
        .await
}

/// Whether `result` is the refusal of a put whose claim another writer
/// took before it committed.
fn superseded(result: &Result<(), StorageError>) -> bool {
    matches!(result, Err(StorageError::Retryable(text)) if text.contains("superseded"))
}

/// The state point of `entity`, as the index reads it.
async fn state(index: &QdrantVectorIndex, entity: Uuid) -> Option<KeyState> {
    index
        .states(&index.collection(&space()), "test", [entity])
        .await
        .unwrap()
        .remove(&entity)
}

/// The entry `entries` lists for `entity`.
async fn entry(index: &QdrantVectorIndex, entity: Uuid) -> Option<VectorEntry> {
    index
        .entries(None, 1000)
        .await
        .unwrap()
        .entries
        .into_iter()
        .find(|entry| entry.key.entity_id == entity)
}

/// The candidate `nearest` ranks for `entity` among `owner`'s memories, for
/// a query along the first axis.
async fn candidate(
    index: &QdrantVectorIndex,
    owner: OwnerId,
    entity: Uuid,
    supersession: SupersessionStatus,
) -> Option<VectorCandidate> {
    candidate_between(index, owner, entity, supersession, || async {}).await
}

/// As [`candidate`], running `between` once the search's positive band is
/// read and before its zero band is.
async fn candidate_between<F: Future<Output = ()>>(
    index: &QdrantVectorIndex,
    owner: OwnerId,
    entity: Uuid,
    supersession: SupersessionStatus,
    between: impl FnOnce() -> F,
) -> Option<VectorCandidate> {
    candidate_at(index, owner, entity, supersession, Pause::Bands, between)
        .await
        .unwrap()
}

/// As [`candidate`], running `between` the first time the search reaches
/// `at`; the search's error as it failed.
async fn candidate_at<F: Future<Output = ()>>(
    index: &QdrantVectorIndex,
    owner: OwnerId,
    entity: Uuid,
    supersession: SupersessionStatus,
    at_pause: Pause,
    between: impl FnOnce() -> F,
) -> Result<Option<VectorCandidate>, StorageError> {
    let filter = VectorCandidateFilter {
        owners: vec![owner],
        supersession,
        ..VectorCandidateFilter::default()
    };
    let mut between = Some(between);
    let page = index
        .nearest_with(&filter, &at(&space(), 0.0), 1000, |pause| {
            let run = if pause == at_pause {
                between.take()
            } else {
                None
            };
            async move {
                if let Some(run) = run {
                    run().await;
                }
            }
        })
        .await?;
    Ok(page
        .candidates
        .into_iter()
        .find(|candidate| candidate.memory_id.into_inner() == entity))
}

/// A delete another process runs while a put waits at any seam leaves its
/// fence and no vector, whatever the put does after: run on, or stopped at
/// the next seam. A put that loses before it reserves leaves no point at
/// all, and a late retry of the same generation changes nothing.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_racing_delete_at_any_seam_leaves_its_fence_and_no_vector() {
    let scratch = Scratch::new();
    let (a, b) = (scratch.index(0), scratch.index(0));
    let vectors = [at(&space(), 0.0), at(&space(), 0.5)];
    let mut next = 0;
    for (n, &seam) in SEAMS.iter().enumerate() {
        for stop in [None, SEAMS.get(n + 1).copied()] {
            next += 1;
            let entity = id(next);
            let context = format!("delete at {seam:?}, stop at {stop:?}");
            let put = prepared(entity, owner(10), 9, &vectors);
            put_at(&a, &put, seam, stop, || async {
                b.delete(&[key(entity)], 10).await.unwrap();
            })
            .await
            .unwrap();
            let held = state(&a, entity).await.expect("the fence's state point");
            assert_eq!(
                (held.fence, held.generation, held.landed),
                (10, 0, None),
                "{context}"
            );
            let left = scratch.chunks(entity).await;
            assert!(
                left.iter().all(|chunk| !chunk.vector),
                "{context}: {left:?}"
            );
            if stop.is_none() || seam == Seam::Claim {
                assert!(left.is_empty(), "{context}: {left:?}");
            }
            assert!(entry(&a, entity).await.is_none(), "{context}");
            // The fence holds for a late retry of the same put, which drops
            // whatever the fenced attempt left.
            a.put_batch(&[entry_put(entity, owner(10), 9, &vectors)])
                .await
                .unwrap();
            let left = scratch.chunks(entity).await;
            assert!(left.is_empty(), "{context}: {left:?}");
            assert!(entry(&a, entity).await.is_none(), "{context}");
        }
    }
}

/// Two processes putting one key race at every seam: the newer generation
/// lands, and only its chunks stay. An older put that takes the claim from
/// a newer one waiting after its own claim makes the newer one fail as
/// retryable, never succeed silently, and its retry lands.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn of_two_racing_puts_the_newer_lands() {
    let scratch = Scratch::new();
    let (a, b) = (scratch.index(0), scratch.index(0));
    let older = [at(&space(), 0.3)];
    let newer = [at(&space(), 0.1), at(&space(), 0.2)];
    let vectors = |generation| {
        if generation == 10 {
            &newer[..]
        } else {
            &older[..]
        }
    };
    for (round, (paused, other)) in [(9, 10), (10, 9)].into_iter().enumerate() {
        for (n, &seam) in SEAMS.iter().enumerate() {
            let entity = id(100 * (round as u128 + 1) + n as u128);
            let put = prepared(entity, owner(10), paused, vectors(paused));
            let context = format!("{paused} paused at {seam:?}, {other} between");
            let resumed = put_at(&a, &put, seam, None, || async {
                b.put(fact(entity), owner(10), 1, other, true, vectors(other))
                    .await
                    .unwrap();
            })
            .await;
            // The older put takes the claim the newer one read back.
            let claim_taken = paused == 10 && seam != Seam::Claim && seam != Seam::Collect;
            if claim_taken {
                assert!(superseded(&resumed), "{context}: {resumed:?}");
                assert_eq!(
                    entry(&a, entity).await.map(|entry| entry.generation),
                    Some(9),
                    "{context}"
                );
                a.put(fact(entity), owner(10), 1, 10, true, vectors(10))
                    .await
                    .unwrap();
            } else {
                resumed.unwrap();
            }
            assert_eq!(
                entry(&a, entity).await.map(|entry| entry.generation),
                Some(10),
                "{context}"
            );
            let chunks = scratch.chunks(entity).await;
            assert_eq!(chunks.len(), 2, "{context}: {chunks:?}");
            assert!(
                chunks
                    .iter()
                    .all(|chunk| chunk.generation == 10 && chunk.published && chunk.vector),
                "{context}: {chunks:?}"
            );
        }
    }
}

/// A replacement put that stopped at any seam leaves the committed
/// publication ranked whole until it commits: a search never comes back
/// empty and never ranks the replacement early, even where the
/// replacement's published chunk scores higher. A retry of the same
/// generation lands as an attempt of its own, and the old chunks and the
/// stopped attempt's go only then.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_replacement_stopped_at_any_seam_leaves_the_committed_one_ranked() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    // The replacement would rank higher if it were seen.
    let (old, new) = ([at(&space(), 1.0)], [at(&space(), 0.0)]);
    for (n, &seam) in SEAMS.iter().enumerate() {
        let entity = id(n as u128);
        let context = format!("stopped at {seam:?}");
        index
            .put(fact(entity), owner(10), 1, 7, true, &old)
            .await
            .unwrap();
        let put = prepared(entity, owner(10), 8, &new);
        put_at(&index, &put, seam, Some(seam), || async {})
            .await
            .unwrap();
        let ranked = candidate(&index, owner(10), entity, SupersessionStatus::HeadsOnly)
            .await
            .expect("never empty");
        // Only a put that committed before it stopped ranks as the new one.
        if seam == Seam::Collect {
            assert_eq!(ranked.generation, 8, "{context}");
            assert!((ranked.similarity_score - 1.0).abs() < 1e-5, "{context}");
        } else {
            assert_eq!(ranked.generation, 7, "{context}");
            assert!(
                (ranked.similarity_score - 1.0_f32.cos()).abs() < 1e-5,
                "{context}: {}",
                ranked.similarity_score
            );
            let committed = scratch.chunks(entity).await;
            assert!(
                committed
                    .iter()
                    .any(|chunk| chunk.generation == 7 && chunk.published && chunk.vector),
                "{context}: {committed:?}"
            );
        }

        index
            .put(fact(entity), owner(10), 1, 8, true, &new)
            .await
            .unwrap();
        assert_eq!(
            entry(&index, entity).await.map(|entry| entry.generation),
            Some(8),
            "{context}"
        );
        let ranked = candidate(&index, owner(10), entity, SupersessionStatus::HeadsOnly)
            .await
            .expect("the retried publication");
        assert_eq!(ranked.generation, 8, "{context}");
        assert!((ranked.similarity_score - 1.0).abs() < 1e-5, "{context}");
        let chunks = scratch.chunks(entity).await;
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.generation == 8 && chunk.published && chunk.vector),
            "{context}: {chunks:?}"
        );
    }

    // A landed key that still holds an older chunk, as a writer that
    // crashed between its commit and dropping the old chunks leaves it: the
    // retry drops it.
    let entity = id(99);
    index
        .put(fact(entity), owner(10), 1, 8, true, &new)
        .await
        .unwrap();
    let collection = index.collection(&space());
    let leftover = prepared(entity, owner(10), 7, &old);
    index
        .update(
            &collection,
            "test",
            vec![leftover.reserve(), leftover.attach(), leftover.publish()],
        )
        .await
        .unwrap();
    assert_eq!(scratch.chunks(entity).await.len(), 2);
    index
        .put(fact(entity), owner(10), 1, 8, true, &new)
        .await
        .unwrap();
    let chunks = scratch.chunks(entity).await;
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].generation, 8);
}

/// A put that read its claim back for the last time and then waits, while
/// a newer generation lands and a retry of its own runs, never ranks beside
/// the newer one: its chunks are gone when it resumes, and its commit finds
/// the claim taken.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_put_resumed_after_a_newer_commit_never_ranks_beside_it() {
    let scratch = Scratch::new();
    let (a, b) = (scratch.index(0), scratch.index(0));
    let entity = id(1);
    let (older, newer) = ([at(&space(), 0.0)], [at(&space(), 0.5), at(&space(), 0.6)]);
    let put = prepared(entity, owner(10), 9, &older);
    put_at(&a, &put, Seam::Publish, None, || async {
        b.put(fact(entity), owner(10), 1, 10, true, &newer)
            .await
            .unwrap();
        b.put(fact(entity), owner(10), 1, 9, true, &older)
            .await
            .unwrap();
        let ranked = candidate(&b, owner(10), entity, SupersessionStatus::HeadsOnly).await;
        assert_eq!(ranked.map(|ranked| ranked.generation), Some(10));
    })
    .await
    .unwrap();
    let ranked = candidate(&a, owner(10), entity, SupersessionStatus::HeadsOnly)
        .await
        .expect("the newer publication");
    assert_eq!(ranked.generation, 10);
    assert!((ranked.similarity_score - 0.5_f32.cos()).abs() < 1e-5);
    let chunks = scratch.chunks(entity).await;
    assert_eq!(chunks.len(), 2, "{chunks:?}");
    assert!(
        chunks.iter().all(|chunk| chunk.generation == 10),
        "{chunks:?}"
    );
    let held = state(&a, entity).await.unwrap();
    assert_eq!((held.generation, held.active), (10, None));
}

/// An owner or head update racing a put lands only once the put's key is
/// committed, and the chunks then hold what the state holds: `entries` and
/// `nearest` agree at every seam.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn metadata_racing_a_put_leaves_entries_and_search_agreeing() {
    let scratch = Scratch::new();
    let (a, b) = (scratch.index(0), scratch.index(0));
    let (alice, bob) = (owner(10), owner(11));
    let vectors = [at(&space(), 0.0), at(&space(), 0.4)];
    for (n, &seam) in SEAMS.iter().enumerate() {
        let entity = id(n as u128);
        let put = prepared(entity, alice, 9, &vectors);
        put_at(&a, &put, seam, None, || async {
            b.set_owner(&target(entity, 9), bob, 5).await.unwrap();
            b.set_head(&target(entity, 9), false, 5).await.unwrap();
        })
        .await
        .unwrap();
        let held = entry(&a, entity).await.expect("the landed put");
        let committed_first = seam == Seam::Collect;
        assert_eq!(
            (held.owner, held.is_head),
            if committed_first {
                (bob, false)
            } else {
                (alice, true)
            },
            "{seam:?}"
        );
        assert!(!state(&a, entity).await.unwrap().unsynced, "{seam:?}");
        for chunk in scratch.chunks(entity).await {
            assert_eq!(
                (chunk.owner, chunk.is_head),
                (
                    Some(held.owner.into_inner().to_string()),
                    Some(held.is_head)
                ),
                "{seam:?}"
            );
        }
        for (owner, supersession) in [
            (alice, SupersessionStatus::HeadsOnly),
            (alice, SupersessionStatus::IncludeSuperseded),
            (bob, SupersessionStatus::HeadsOnly),
            (bob, SupersessionStatus::IncludeSuperseded),
        ] {
            let listed = held.owner == owner
                && (held.is_head || supersession == SupersessionStatus::IncludeSuperseded);
            assert_eq!(
                candidate(&a, owner, entity, supersession).await.is_some(),
                listed,
                "{seam:?}: {owner:?} {supersession:?}"
            );
        }
    }
}

/// An owner or head update that reached the state but not the chunks, as a
/// writer that stopped there leaves it, is searched as the state holds it
/// before any retry: the old owner finds nothing, the new owner finds the
/// memory at its true score, and the head filter follows the state. The
/// retry copies the state to the chunks and clears the mark.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn an_unfinished_owner_or_head_update_ranks_as_the_state_holds() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let (alice, bob) = (owner(10), owner(11));
    let collection = index.collection(&space());
    // One key moves owner, one leaves its series' head, one does both.
    let (moved, superseded, both) = (id(1), id(2), id(3));
    let vectors = [at(&space(), 0.4)];
    for entity in [moved, superseded, both] {
        index
            .put(fact(entity), alice, 1, 9, true, &vectors)
            .await
            .unwrap();
    }
    let to_bob = Metadata::Owner(bob);
    let unhead = Metadata::Head(false);
    index
        .update(
            &collection,
            "test",
            vec![
                to_bob.mark(moved, stamp(9), stamp(5)),
                unhead.mark(superseded, stamp(9), stamp(5)),
                to_bob.mark(both, stamp(9), stamp(5)),
                unhead.mark(both, stamp(9), stamp(5)),
            ],
        )
        .await
        .unwrap();
    for entity in [moved, superseded, both] {
        assert!(state(&index, entity).await.unwrap().unsynced);
        let chunk = &scratch.chunks(entity).await[0];
        assert_eq!(
            (chunk.owner.clone(), chunk.is_head),
            (Some(alice.into_inner().to_string()), Some(true)),
            "the chunks still hold the old metadata"
        );
    }
    let true_score = 0.4_f32.cos();
    let heads = SupersessionStatus::HeadsOnly;
    let all = SupersessionStatus::IncludeSuperseded;
    let expectations = [
        (moved, alice, heads, false),
        (moved, alice, all, false),
        (moved, bob, heads, true),
        (moved, bob, all, true),
        (superseded, alice, heads, false),
        (superseded, alice, all, true),
        (superseded, bob, all, false),
        (both, alice, heads, false),
        (both, alice, all, false),
        (both, bob, heads, false),
        (both, bob, all, true),
    ];
    let check = |stage: &'static str| {
        let index = &index;
        async move {
            for (entity, owner, supersession, found) in expectations {
                let ranked = candidate(index, owner, entity, supersession).await;
                assert_eq!(
                    ranked.is_some(),
                    found,
                    "{stage}: {entity} for {owner:?} {supersession:?}"
                );
                if let Some(ranked) = ranked {
                    assert_eq!(ranked.generation, 9);
                    assert!(
                        (ranked.similarity_score - true_score).abs() < 1e-5,
                        "{stage}: {entity} scored {}",
                        ranked.similarity_score
                    );
                }
            }
        }
    };
    check("before the retry").await;

    index.set_owner(&target(moved, 9), bob, 5).await.unwrap();
    index
        .set_head(&target(superseded, 9), false, 5)
        .await
        .unwrap();
    index.set_owner(&target(both, 9), bob, 5).await.unwrap();
    for (entity, owner, is_head) in [
        (moved, bob, true),
        (superseded, alice, false),
        (both, bob, false),
    ] {
        assert!(!state(&index, entity).await.unwrap().unsynced, "{entity}");
        let chunk = &scratch.chunks(entity).await[0];
        assert_eq!(
            (chunk.owner.clone(), chunk.is_head),
            (Some(owner.into_inner().to_string()), Some(is_head)),
            "{entity}"
        );
    }
    check("after the retry").await;
}

/// A failing slice names exactly the entries no request carried: a put its
/// key's state had already passed, an older put of a key folded into a
/// newer one, and a retry of a generation that already landed, whose only
/// request (dropping older chunks) comes after the new puts' requests. The
/// new put whose claim was sent is not.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_failing_slice_names_exactly_what_it_never_sent() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let (fresh, stale, landed) = (id(1), id(2), id(3));
    let vectors = [at(&space(), 0.0)];
    for entity in [stale, landed] {
        index
            .put(fact(entity), owner(10), 1, 5, true, &vectors)
            .await
            .unwrap();
    }
    let collection = scratch.only_collection().await;
    let batch = [
        entry_put(fresh, owner(10), 2, &vectors),
        entry_put(stale, owner(10), 4, &vectors),
        entry_put(fresh, owner(10), 3, &vectors),
        entry_put(landed, owner(10), 5, &vectors),
    ];
    // The collection goes just before the claim, so the claim fails.
    let failed = index
        .put_batch_with(&batch, |seam| {
            let scratch = &scratch;
            let collection = &collection;
            async move {
                if seam == Seam::Claim {
                    scratch.drop_collection(collection).await;
                }
                ControlFlow::Continue(())
            }
        })
        .await
        .unwrap_err();
    assert!(
        matches!(failed.error, StorageError::Unavailable(_)),
        "{failed}"
    );
    assert_eq!(failed.unsent_indices, [0, 1, 3]);
}

/// Two attempts of one generation and a delete between them: the first
/// read its claim back for the last time and waits to attach its vectors;
/// a retry took the claim from it and waits to reserve; a delete fences the
/// key above both. The retry reserves after the delete and stops; the first
/// attempt then attaches and stops. Its vectors find none of its own chunks
/// and never land on the retry's, so no vector is stored, and a later put
/// of the generation stores none either.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn an_attempt_never_attaches_to_another_attempts_chunks() {
    let scratch = Scratch::new();
    let (a, b) = (scratch.index(0), scratch.index(0));
    let entity = id(1);
    let vectors = [at(&space(), 0.0), at(&space(), 0.5)];
    let first = prepared(entity, owner(10), 9, &vectors);
    let retry = prepared(entity, owner(10), 9, &vectors);
    assert_ne!(first.attempt, retry.attempt);
    put_at(&a, &first, Seam::Attach, Some(Seam::Publish), || async {
        put_at(&b, &retry, Seam::Reserve, Some(Seam::Barrier), || async {
            b.delete(&[key(entity)], 10).await.unwrap();
        })
        .await
        .unwrap();
        let reserved = scratch.chunks(entity).await;
        assert_eq!(reserved.len(), 2, "the retry's reservation: {reserved:?}");
    })
    .await
    .unwrap();
    let left = scratch.chunks(entity).await;
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(
        left.iter().all(|chunk| !chunk.vector && !chunk.published),
        "{left:?}"
    );
    let held = state(&a, entity).await.unwrap();
    assert_eq!((held.fence, held.generation, held.landed), (10, 0, None));
    assert!(entry(&a, entity).await.is_none());
    let all = SupersessionStatus::IncludeSuperseded;
    assert!(candidate(&a, owner(10), entity, all).await.is_none());

    a.put(fact(entity), owner(10), 1, 9, true, &vectors)
        .await
        .unwrap();
    assert!(scratch.chunks(entity).await.is_empty());
    assert!(entry(&a, entity).await.is_none());
}

/// A claim a stopped put of a newer generation left never blocks a put of
/// an older one: it takes the claim and lands. A put whose claim such a
/// writer takes before it commits fails as retryable, never succeeds
/// silently, and leaves the committed publication ranked as it was; its
/// retry lands.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn an_abandoned_claim_never_blocks_a_put_and_a_taken_one_fails_loudly() {
    let scratch = Scratch::new();
    let (a, b) = (scratch.index(0), scratch.index(0));
    let (old, nine, ten) = (
        [at(&space(), 1.0)],
        [at(&space(), 0.0)],
        [at(&space(), 0.5)],
    );
    let heads = SupersessionStatus::HeadsOnly;

    let entity = id(1);
    a.put(fact(entity), owner(10), 1, 7, true, &old)
        .await
        .unwrap();
    let abandoned = prepared(entity, owner(10), 10, &ten);
    put_at(
        &b,
        &abandoned,
        Seam::Reserve,
        Some(Seam::Reserve),
        || async {},
    )
    .await
    .unwrap();
    assert_eq!(
        state(&a, entity).await.unwrap().active,
        Some(abandoned.attempt)
    );
    a.put(fact(entity), owner(10), 1, 9, true, &nine)
        .await
        .unwrap();
    let held = state(&a, entity).await.unwrap();
    assert_eq!((held.generation, held.active), (9, None));
    let ranked = candidate(&a, owner(10), entity, heads).await.unwrap();
    assert_eq!(ranked.generation, 9);
    assert!((ranked.similarity_score - 1.0).abs() < 1e-5);

    let entity = id(2);
    a.put(fact(entity), owner(10), 1, 7, true, &old)
        .await
        .unwrap();
    let put = prepared(entity, owner(10), 9, &nine);
    let taken = put_at(&a, &put, Seam::Commit, None, || async {
        let abandoned = prepared(entity, owner(10), 10, &ten);
        put_at(
            &b,
            &abandoned,
            Seam::Reserve,
            Some(Seam::Reserve),
            || async {},
        )
        .await
        .unwrap();
    })
    .await;
    assert!(superseded(&taken), "{taken:?}");
    assert_eq!(
        entry(&a, entity).await.map(|entry| entry.generation),
        Some(7)
    );
    let ranked = candidate(&a, owner(10), entity, heads).await.unwrap();
    assert_eq!(ranked.generation, 7);
    assert!((ranked.similarity_score - 1.0_f32.cos()).abs() < 1e-5);
    let chunks = scratch.chunks(entity).await;
    assert_eq!(chunks.len(), 1, "the put's own chunks are gone: {chunks:?}");
    assert_eq!(chunks[0].generation, 7);

    a.put(fact(entity), owner(10), 1, 9, true, &nine)
        .await
        .unwrap();
    assert_eq!(
        entry(&a, entity).await.map(|entry| entry.generation),
        Some(9)
    );
    let chunks = scratch.chunks(entity).await;
    assert!(
        chunks.len() == 1 && chunks[0].generation == 9 && chunks[0].vector,
        "{chunks:?}"
    );
}

/// A memory that moves to the searched owner, or becomes its series' head,
/// after a search read its positive band is never listed at zero by that
/// search's zero band: it ranks at its true score, whether the update
/// reached only the state or the chunks too. A memory that scores zero
/// stays at zero.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_memory_admitted_mid_search_ranks_at_its_true_score() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let collection = index.collection(&space());
    let (alice, bob) = (owner(10), owner(11));
    let vectors = [at(&space(), 0.0)];
    let (moved, marked, promoted, promoted_marked, orthogonal) =
        (id(1), id(2), id(3), id(4), id(5));
    for entity in [moved, marked] {
        index
            .put(fact(entity), alice, 1, 9, true, &vectors)
            .await
            .unwrap();
    }
    for entity in [promoted, promoted_marked] {
        index
            .put(fact(entity), bob, 1, 9, false, &vectors)
            .await
            .unwrap();
    }
    let mut across = vec![0.0; space().dim().width()];
    across[2] = 1.0;
    index
        .put(
            fact(orthogonal),
            bob,
            1,
            9,
            true,
            &[SpaceVector::new(space(), across).unwrap()],
        )
        .await
        .unwrap();

    let heads = SupersessionStatus::HeadsOnly;
    let all = SupersessionStatus::IncludeSuperseded;
    let index = &index;
    let collection = &collection;
    let ranked = [
        candidate_between(index, bob, moved, all, || async {
            index.set_owner(&target(moved, 9), bob, 5).await.unwrap();
        })
        .await,
        candidate_between(index, bob, marked, all, || async {
            let mark = Metadata::Owner(bob).mark(marked, stamp(9), stamp(5));
            index.update(collection, "test", vec![mark]).await.unwrap();
        })
        .await,
        candidate_between(index, bob, promoted, heads, || async {
            index.set_head(&target(promoted, 9), true, 5).await.unwrap();
        })
        .await,
        candidate_between(index, bob, promoted_marked, heads, || async {
            let mark = Metadata::Head(true).mark(promoted_marked, stamp(9), stamp(5));
            index.update(collection, "test", vec![mark]).await.unwrap();
        })
        .await,
    ];
    for (entity, ranked) in [moved, marked, promoted, promoted_marked]
        .into_iter()
        .zip(ranked)
    {
        let ranked = ranked.unwrap_or_else(|| panic!("{entity} is admitted"));
        assert_eq!(ranked.generation, 9, "{entity}");
        assert!(
            (ranked.similarity_score - 1.0).abs() < 1e-5,
            "{entity} scored {}",
            ranked.similarity_score
        );
    }
    let flat = candidate(index, bob, orthogonal, all).await.unwrap();
    assert!(flat.similarity_score.abs() < f32::EPSILON, "{flat:?}");
}

/// The raw payload of `entity`'s state point.
async fn state_payload(scratch: &Scratch, entity: Uuid) -> HashMap<String, Value> {
    let collection = scratch.only_collection().await;
    let mut points = scratch
        .client
        .get_points(GetPointsBuilder::new(collection, vec![point(entity)]).with_payload(true))
        .await
        .unwrap()
        .result;
    assert_eq!(points.len(), 1, "{points:?}");
    points.remove(0).payload
}

/// A put that waits to reserve while a delete fences its key, then reserves
/// and stops for good, leaves reservations that hold nothing of the memory,
/// beside a state that holds nothing of the publication the delete cleared.
/// `entries` drops those reservations though no retry ever comes, and so
/// does a retry of the same generation.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_fenced_reservation_holds_nothing_and_is_dropped_without_a_retry() {
    let scratch = Scratch::new();
    let (a, b) = (scratch.index(0), scratch.index(0));
    let vectors = [at(&space(), 0.0), at(&space(), 0.5)];
    let (a, b, vectors) = (&a, &b, &vectors);
    // Committed at 7; a put of 9 waits to reserve while the key is fenced
    // at 10, then reserves and stops for good.
    let crash = |entity| async move {
        a.put(fact(entity), owner(10), 1, 7, true, vectors)
            .await
            .unwrap();
        let put = prepared(entity, owner(10), 9, vectors);
        put_at(a, &put, Seam::Reserve, Some(Seam::Barrier), || async {
            b.delete(&[key(entity)], 10).await.unwrap();
        })
        .await
        .unwrap();
    };

    let (swept, retried) = (id(1), id(2));
    crash(swept).await;
    let shells = scratch.chunks(swept).await;
    assert_eq!(shells.len(), 2, "{shells:?}");
    for shell in &shells {
        assert!(!shell.vector && !shell.published, "{shell:?}");
        assert_eq!(
            (&shell.owner, shell.is_head, shell.is_memory),
            (&None, None, None),
            "{shell:?}"
        );
    }
    let held = state_payload(&scratch, swept).await;
    for field in PUBLICATION_FIELDS {
        assert!(!held.contains_key(field), "{field}: {held:?}");
    }
    let held = state(a, swept).await.unwrap();
    assert_eq!((held.fence, held.generation, held.landed), (10, 0, None));

    // No retry ever comes: listing the entries drops them.
    assert!(a.entries(None, 1000).await.unwrap().entries.is_empty());
    assert!(scratch.chunks(swept).await.is_empty());

    crash(retried).await;
    assert_eq!(scratch.chunks(retried).await.len(), 2);
    a.put(fact(retried), owner(10), 1, 9, true, vectors)
        .await
        .unwrap();
    assert!(scratch.chunks(retried).await.is_empty());
    assert_eq!(state(a, retried).await.unwrap().fence, 10);
}

/// A memory the zero band lists by one publication that a newer one
/// replaces before it is scored ranks by the newer one at its true score,
/// never by the old one at zero; one whose committed publication lost its
/// chunks fails the search rather than rank at zero.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_publication_replaced_mid_search_ranks_by_the_newer_one() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let (alice, bob) = (owner(10), owner(11));
    let all = SupersessionStatus::IncludeSuperseded;
    let entity = id(1);
    index
        .put(fact(entity), alice, 1, 1, true, &[at(&space(), 0.0)])
        .await
        .unwrap();
    let index = &index;
    let ranked = candidate_at(index, bob, entity, all, Pause::Bands, || async {
        // Bob's now, after the positive band missed it.
        index.set_owner(&target(entity, 1), bob, 5).await.unwrap();
    })
    .await;
    assert!(ranked.unwrap().is_some());

    let replaced = id(2);
    index
        .put(fact(replaced), alice, 1, 1, true, &[at(&space(), 0.0)])
        .await
        .unwrap();
    let filter = VectorCandidateFilter {
        owners: vec![bob],
        supersession: all,
        ..VectorCandidateFilter::default()
    };
    let mut paused = 0;
    let page = index
        .nearest_with(&filter, &at(&space(), 0.0), 1000, |pause| {
            paused += 1;
            let call = paused;
            async move {
                match (pause, call) {
                    (Pause::Bands, _) => {
                        index.set_owner(&target(replaced, 1), bob, 5).await.unwrap();
                    }
                    // The zero band listed generation 1; generation 2
                    // replaces it before it is scored.
                    (Pause::Rescore, 2) => {
                        index
                            .put(fact(replaced), bob, 1, 2, true, &[at(&space(), 0.3)])
                            .await
                            .unwrap();
                    }
                    (Pause::Rescore, _) => {}
                }
            }
        })
        .await
        .unwrap();
    let ranked = page
        .candidates
        .iter()
        .find(|candidate| candidate.memory_id.into_inner() == replaced)
        .expect("the newer publication");
    assert_eq!(ranked.generation, 2);
    assert!(
        (ranked.similarity_score - 0.3_f32.cos()).abs() < 1e-5,
        "{ranked:?}"
    );

    // Committed, with its chunks gone.
    let lost = id(3);
    index
        .put(fact(lost), bob, 1, 1, true, &[at(&space(), 0.0)])
        .await
        .unwrap();
    scratch
        .client
        .delete_points(
            qdrant_client::qdrant::DeletePointsBuilder::new(scratch.only_collection().await)
                .points(Filter::must([
                    is_kind(CHUNK_KIND),
                    Condition::matches(ENTITY_ID, lost.to_string()),
                ]))
                .wait(true),
        )
        .await
        .unwrap();
    let failed = candidate_at(index, bob, lost, all, Pause::Bands, || async {}).await;
    assert!(
        matches!(&failed, Err(StorageError::Unavailable(text)) if text.contains("missing its chunks")),
        "{failed:?}"
    );
}

/// What `nearest` ranks among `owner`'s memories for `query`, by id.
async fn ranked_ids(index: &QdrantVectorIndex, owner: OwnerId, query: &SpaceVector) -> Vec<Uuid> {
    let filter = VectorCandidateFilter {
        owners: vec![owner],
        supersession: SupersessionStatus::IncludeSuperseded,
        ..VectorCandidateFilter::default()
    };
    index
        .nearest(&filter, query, 1000)
        .await
        .unwrap()
        .candidates
        .into_iter()
        .map(|candidate| candidate.memory_id.into_inner())
        .collect()
}

/// The keys `entries` lists, each with its generation.
async fn listed(index: &QdrantVectorIndex) -> Vec<(Uuid, i64)> {
    index
        .entries(None, 1000)
        .await
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| (entry.key.entity_id, entry.generation))
        .collect()
}

/// A delete that raised its fence and stopped before it cleared the
/// publication, as Qdrant may stop a batch between its operations, leaves a
/// state still marked present at a generation its fence reaches; a retry of
/// the covered put then drops that publication's chunks. Every reader takes
/// the key as absent: `entries` and both kinds of search leave it out, a
/// search never fails on its missing chunks, an owner or head update does
/// not land on it, and a newer generation above the fence lands as usual.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_delete_stopped_after_its_fence_leaves_the_key_absent_to_every_reader() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let collection = index.collection(&space());
    let (alice, bob) = (owner(10), owner(11));
    let vectors = [at(&space(), 0.0), at(&space(), 0.4)];
    let (fenced, kept) = (id(1), id(2));
    for entity in [fenced, kept] {
        index
            .put(fact(entity), alice, 1, 5, true, &vectors)
            .await
            .unwrap();
    }
    // The delete at 7 raised its fence, and stopped there.
    let fence = set_payload(
        HashMap::from([(DELETE_FENCE.to_owned(), Value::from(7_i64))]),
        state_of(fenced, [below(DELETE_FENCE, stamp(7))]),
    );
    index
        .update(&collection, "test", vec![fence])
        .await
        .unwrap();
    // A retry of the covered put drops the chunks the delete would have.
    index
        .put(fact(fenced), alice, 1, 5, true, &vectors)
        .await
        .unwrap();
    assert!(scratch.chunks(fenced).await.is_empty());
    let held = state_payload(&scratch, fenced).await;
    assert_eq!(held.get(PRESENT), Some(&Value::from(true)), "{held:?}");

    assert_eq!(listed(&index).await, [(kept, 5)]);
    let along = at(&space(), 0.0);
    let zero = SpaceVector::new(space(), vec![0.0; space().dim().width()]).unwrap();
    for query in [&along, &zero] {
        assert_eq!(ranked_ids(&index, alice, query).await, [kept], "{query:?}");
    }

    // Neither update lands on it, nor brings it back.
    index.set_owner(&target(fenced, 5), bob, 3).await.unwrap();
    index.set_head(&target(fenced, 5), false, 3).await.unwrap();
    let held = state_payload(&scratch, fenced).await;
    assert_eq!(
        held.get(OWNER_ID),
        Some(&Value::from(Uuid::from_u128(10).to_string()))
    );
    assert_eq!(held.get(METADATA_SYNC_PENDING), Some(&Value::from(false)));
    assert_eq!(listed(&index).await, [(kept, 5)]);
    for query in [&along, &zero] {
        assert!(ranked_ids(&index, bob, query).await.is_empty());
    }

    // A newer generation above the fence lands as any put does.
    index
        .put(fact(fenced), alice, 1, 8, true, &vectors)
        .await
        .unwrap();
    assert_eq!(listed(&index).await, [(fenced, 8), (kept, 5)]);
    let chunks = scratch.chunks(fenced).await;
    assert!(
        chunks.len() == 2
            && chunks
                .iter()
                .all(|chunk| chunk.generation == 8 && chunk.vector),
        "{chunks:?}"
    );
    assert_eq!(ranked_ids(&index, alice, &along).await, [kept, fenced]);
    // A retried delete finishes what the stopped one began.
    index.delete(&[key(kept)], 6).await.unwrap();
    index
        .update(
            &collection,
            "test",
            vec![set_payload(
                HashMap::from([(DELETE_FENCE.to_owned(), Value::from(9_i64))]),
                state_of(fenced, [below(DELETE_FENCE, stamp(9))]),
            )],
        )
        .await
        .unwrap();
    assert!(listed(&index).await.is_empty());
    index.delete(&[key(fenced)], 9).await.unwrap();
    let held = state(&index, fenced).await.unwrap();
    assert_eq!((held.fence, held.generation, held.landed), (9, 0, None));
    assert!(scratch.chunks(fenced).await.is_empty());
}

/// A collection under a space's name that this index did not make, here
/// with its vectors in memory and the global graph on, is never changed by
/// `entries`: the listing
/// fails before its sweep drops the reservations the collection holds,
/// abandoned as they look.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn entries_never_sweeps_a_collection_made_another_way() {
    use qdrant_client::qdrant::{
        CreateCollectionBuilder, Distance, VectorParamsBuilder, VectorsConfigBuilder,
    };

    let scratch = Scratch::new();
    let index = scratch.index(0);
    let collection = index.collection(&space());
    let mut vectors = VectorsConfigBuilder::default();
    vectors.add_named_vector_params(
        CHUNK_VECTOR,
        VectorParamsBuilder::new(space().dim().width() as u64, Distance::Cosine),
    );
    scratch
        .client
        .create_collection(CreateCollectionBuilder::new(&collection).vectors_config(vectors))
        .await
        .unwrap();
    // A key fenced at 10, and a reservation of its generation 9.
    let entity = id(1);
    let mut fenced = skeleton(entity);
    fenced
        .payload
        .insert(DELETE_FENCE.to_owned(), Value::from(10_i64));
    let chunk = [at(&space(), 0.0)];
    let put = prepared(entity, owner(10), 9, &chunk);
    index
        .update(
            &collection,
            "test",
            vec![insert_only(vec![fenced]), put.reserve()],
        )
        .await
        .unwrap();
    assert_eq!(scratch.chunk_points(entity).await, 1);

    let refused = index.entries(None, 1000).await;
    assert!(
        matches!(&refused, Err(StorageError::Unavailable(text)) if text.contains("collection exists with another")),
        "{refused:?}"
    );
    assert_eq!(scratch.chunk_points(entity).await, 1, "nothing was dropped");
}

/// A memory whose stronger chunk missed the graph's shortlist while its
/// weaker one made it is admitted at its stronger chunk's exact score, and
/// ranked and cut off by it.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_memory_ranks_by_its_best_chunk_whichever_chunk_the_shortlist_held() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let alice = owner(10);
    let (split, single) = (id(1), id(2));
    index
        .put(
            fact(split),
            alice,
            1,
            1,
            true,
            &[at(&space(), 1.2), at(&space(), 0.05)],
        )
        .await
        .unwrap();
    index
        .put(fact(single), alice, 1, 1, true, &[at(&space(), 0.3)])
        .await
        .unwrap();
    let filter = VectorCandidateFilter {
        owners: vec![alice],
        ..VectorCandidateFilter::default()
    };
    let space = space();
    let query = at(&space, 0.0);
    let search = Search {
        collection: index.collection(&space),
        space: &space,
        eligible: Eligible::new(&filter),
        chunks: candidate_filter(&filter, CHUNK_KIND),
        states: candidate_filter(&filter, STATE_KIND),
        query: normalize_for_cosine(query.values()),
        exact: query.values(),
        window: 1,
    };
    // The shortlist held the split memory's weaker chunk, beside the other.
    let weak = 1.2_f32.cos();
    let page = [
        Shortlisted {
            entity: single,
            score: 0.3_f32.cos(),
        },
        Shortlisted {
            entity: split,
            score: weak,
        },
    ];
    let mut admitted = index.admit(&search, &page).await.unwrap().unwrap();
    rank(&mut admitted);
    let order: Vec<(Uuid, f32)> = admitted.iter().map(|hit| (hit.entity, hit.score)).collect();
    assert_eq!(order.len(), 2, "{order:?}");
    assert_eq!((order[0].0, order[1].0), (split, single), "{order:?}");
    assert!((order[0].1 - 0.05_f32.cos()).abs() < 1e-5, "{order:?}");
    // The graph shortlisted it at the page's floor, where more may wait
    // unread: a window of one reads on.
    assert_eq!(
        next_band(&admitted, 1, PageFill::Full { floor: weak }, 2, 2).unwrap(),
        Some(4)
    );
}

/// Qdrant scores memories at `[1, 1, 0, …]` all a rounding below the exact
/// cosine of 1 they rank by. A full first page that holds two of three
/// such memories leaves the third tied at its floor, and a window of one
/// reads on: the largest id, read last, wins.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn memories_tied_at_a_full_pages_floor_are_all_read() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let alice = owner(10);
    let space = space();
    let mut values = vec![0.0; space.dim().width()];
    values[..2].fill(1.0);
    let diagonal = SpaceVector::new(space.clone(), values).unwrap();
    for n in 1..=3 {
        index
            .put(
                fact(id(n)),
                alice,
                1,
                1,
                true,
                std::slice::from_ref(&diagonal),
            )
            .await
            .unwrap();
    }
    let filter = VectorCandidateFilter {
        owners: vec![alice],
        ..VectorCandidateFilter::default()
    };
    let search = Search {
        collection: index.collection(&space),
        space: &space,
        eligible: Eligible::new(&filter),
        chunks: candidate_filter(&filter, CHUNK_KIND),
        states: candidate_filter(&filter, STATE_KIND),
        query: normalize_for_cosine(diagonal.values()),
        exact: diagonal.values(),
        window: 1,
    };
    let shortlist = index
        .groups(&search, &BTreeSet::new(), 3)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(shortlist.len(), 3, "{shortlist:?}");
    let floor = shortlist[0].score;
    assert!(floor < 1.0, "{shortlist:?}");
    assert!(
        shortlist
            .iter()
            .all(|hit| hit.score.total_cmp(&floor).is_eq())
    );
    // The first page of a window of one: two groups, the largest id unread.
    let page: Vec<Shortlisted> = shortlist
        .into_iter()
        .filter(|hit| hit.entity != id(3))
        .collect();
    let fill = PageFill::of(&page, 2).unwrap();
    assert_eq!(fill, PageFill::Full { floor });
    let mut admitted = index.admit(&search, &page).await.unwrap().unwrap();
    rank(&mut admitted);
    assert!(admitted.iter().all(|hit| hit.score > floor), "{admitted:?}");
    assert_eq!(next_band(&admitted, 1, fill, 2, 2).unwrap(), Some(4));

    let found = index.nearest(&filter, &diagonal, 1).await.unwrap();
    let winner: Vec<Uuid> = found
        .candidates
        .iter()
        .map(|candidate| candidate.memory_id.into_inner())
        .collect();
    assert_eq!(winner, [id(3)]);
}

/// A search's zero band ends within the index's timeout, all of it: a page
/// whose scoring never finishes fails the search as unavailable once the
/// timeout passes, rather than hold its caller for each request's timeout
/// in turn.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_zero_band_ends_within_the_timeout_however_long_its_requests_take() {
    let scratch = Scratch::new();
    let alice = owner(10);
    // Making the collection may take longer than the search's timeout.
    scratch
        .index(0)
        .put(fact(id(1)), alice, 1, 1, true, &[at(&space(), 0.0)])
        .await
        .unwrap();
    let index = scratch.index_timing_out(0, "1");
    let filter = VectorCandidateFilter {
        owners: vec![alice],
        ..VectorCandidateFilter::default()
    };
    let started = std::time::Instant::now();
    let searched = tokio::time::timeout(
        Duration::from_secs(30),
        index.nearest_with(&filter, &at(&space(), 0.0), 1000, |pause| async move {
            if pause == Pause::Rescore {
                std::future::pending::<()>().await;
            }
        }),
    )
    .await
    .expect("the search ends within its timeout");
    assert!(
        matches!(&searched, Err(StorageError::Unavailable(text)) if text.contains("work budget")),
        "{searched:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

/// Reservations still under way, more than one sweep reads, never hide the
/// abandoned ones behind them in id order: each `entries` call reads on
/// from where the last one stopped, and drops them in time.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn reservations_under_way_never_hide_the_abandoned_ones_behind_them() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let collection = index.collection(&space());
    let chunk = [at(&space(), 0.0)];
    index
        .put(fact(id(1000)), owner(10), 1, 1, true, &chunk)
        .await
        .unwrap();
    // A reservation of a put of `entity` under its own point id, so the
    // test sets the order a sweep reads them in; with `claimed`, the put
    // holds its key's claim, as one still under way does.
    let reserve = |id: u128, entity: Uuid, claimed: bool| {
        let put = prepared(entity, owner(10), 9, &chunk);
        let shell = PointStruct::new(
            point(Uuid::from_u128(id)),
            HashMap::<String, Vec<f32>>::new(),
            put.shell_payload(),
        );
        let mut operations = if claimed {
            put.claim(None)
        } else {
            vec![insert_only(vec![skeleton(entity)])]
        };
        operations.push(insert_only(vec![shell]));
        operations
    };
    // More reservations of puts still under way than one sweep reads,
    // ahead of an abandoned key's in id order.
    let under_way = u128::from(MAX_SWEPT_CHUNKS) + 6;
    let fenced = id(500);
    index.delete(&[key(fenced)], 10).await.unwrap();
    let operations = (0..under_way)
        .flat_map(|n| reserve((2 << 120) + n, id(100 + n), true))
        .chain((0..3).flat_map(|n| reserve((3 << 120) + n, fenced, false)))
        .collect();
    index.update(&collection, "test", operations).await.unwrap();
    assert_eq!(scratch.chunk_points(fenced).await, 3);

    index.entries(None, 1000).await.unwrap();
    assert_eq!(
        scratch.chunk_points(fenced).await,
        3,
        "the first sweep reads only those under way"
    );
    index.entries(None, 1000).await.unwrap();
    assert_eq!(
        scratch.chunk_points(fenced).await,
        0,
        "the next one reads on to them"
    );
    for n in [0, under_way - 1] {
        assert_eq!(scratch.chunk_points(id(100 + n)).await, 1, "{n}");
    }
    // Swept to the end, the next sweep starts over and finds nothing more.
    index.entries(None, 1000).await.unwrap();
    assert_eq!(scratch.chunk_points(id(100)).await, 1);
}

/// A put that stops for good holding its key's claim, after it reserved its
/// chunks, after it attached its vectors or after it published them, and
/// whose claim a put of an older generation then takes and commits, can
/// never commit: `entries` drops what it left, published or not, though no
/// retry comes and its key holds an older generation than it. A put still
/// holding its claim keeps its chunks, and the committed publication stays
/// whole and ranked.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_stopped_put_whose_claim_an_older_commit_took_is_swept() {
    let scratch = Scratch::new();
    let (a, b) = (scratch.index(0), scratch.index(0));
    let vectors = [at(&space(), 0.0), at(&space(), 0.5)];
    // Stopped after its reservation, after its vectors were attached, and
    // after it published them.
    for (n, stop, attached) in [
        (1, Seam::Barrier, false),
        (2, Seam::Publish, true),
        (3, Seam::Commit, true),
    ] {
        let published = stop == Seam::Commit;
        let (displaced, under_way) = (id(n), id(10 + n));
        a.put(fact(displaced), owner(10), 1, 7, true, &vectors)
            .await
            .unwrap();
        let nine = prepared(displaced, owner(10), 9, &vectors);
        put_at(&a, &nine, stop, Some(stop), || async {})
            .await
            .unwrap();
        b.put(fact(displaced), owner(10), 1, 8, true, &vectors)
            .await
            .unwrap();
        let held = state(&a, displaced).await.unwrap();
        assert_eq!((held.generation, held.active), (8, None), "{stop:?}");
        let left: Vec<Chunk> = scratch
            .chunks(displaced)
            .await
            .into_iter()
            .filter(|chunk| chunk.generation == 9)
            .collect();
        assert_eq!(left.len(), 2, "{stop:?}: {left:?}");
        assert!(
            left.iter()
                .all(|chunk| chunk.published == published && chunk.vector == attached),
            "{stop:?}: {left:?}"
        );
        let claimed = prepared(under_way, owner(10), 5, &vectors);
        put_at(&a, &claimed, stop, Some(stop), || async {})
            .await
            .unwrap();

        // No retry ever comes: listing the entries drops what it left.
        assert_eq!(
            entry(&a, displaced).await.map(|entry| entry.generation),
            Some(8)
        );
        let kept = scratch.chunks(displaced).await;
        assert!(
            kept.len() == 2
                && kept
                    .iter()
                    .all(|chunk| chunk.generation == 8 && chunk.published && chunk.vector),
            "{stop:?}: {kept:?}"
        );
        let ranked = candidate(&a, owner(10), displaced, SupersessionStatus::HeadsOnly)
            .await
            .unwrap();
        assert_eq!(ranked.generation, 8, "{stop:?}");
        // The put still holding its claim keeps it and its chunks.
        assert_eq!(
            state(&a, under_way).await.unwrap().active,
            Some(claimed.attempt),
            "{stop:?}"
        );
        let under: Vec<Chunk> = scratch.chunks(under_way).await;
        assert!(
            under.len() == 2
                && under
                    .iter()
                    .all(|chunk| chunk.generation == 5 && chunk.vector == attached),
            "{stop:?}: {under:?}"
        );
    }
}

/// A claim request Qdrant runs late, as one the client retried while the
/// first copy was still under way, never takes back a claim its attempt
/// lost: the attempt reserved under the retried copy, a put of an older
/// generation took the claim and committed, and `entries` dropped the
/// attempt's chunks before the first copy ran. The attempt then fails as
/// retryable, and never commits a publication without chunks.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_claim_replayed_late_never_takes_back_a_lost_claim() {
    let scratch = Scratch::new();
    let (a, b) = (scratch.index(0), scratch.index(0));
    let entity = id(1);
    let vectors = [at(&space(), 0.0), at(&space(), 0.5)];
    a.put(fact(entity), owner(10), 1, 7, true, &vectors)
        .await
        .unwrap();
    let nine = prepared(entity, owner(10), 9, &vectors);
    let collection = a.collection(&space());
    // The claim request exactly as the put sends it, from the state it reads.
    let first_copy = nine.claim(state(&a, entity).await.as_ref());
    let resumed = put_at(&a, &nine, Seam::Attach, None, || async {
        b.put(fact(entity), owner(10), 1, 8, true, &vectors)
            .await
            .unwrap();
        b.entries(None, 1000).await.unwrap();
        let left = scratch.chunks(entity).await;
        assert!(left.iter().all(|chunk| chunk.generation == 8), "{left:?}");
        a.update(&collection, "test", first_copy).await.unwrap();
        assert_ne!(
            state(&a, entity).await.unwrap().active,
            Some(nine.attempt),
            "the late copy took the claim back"
        );
    })
    .await;
    assert!(superseded(&resumed), "{resumed:?}");
    assert_eq!(
        entry(&a, entity).await.map(|entry| entry.generation),
        Some(8)
    );
    let ranked = candidate(&a, owner(10), entity, SupersessionStatus::HeadsOnly)
        .await
        .unwrap();
    assert_eq!(ranked.generation, 8);
    let chunks = scratch.chunks(entity).await;
    assert!(
        chunks.len() == 2 && chunks.iter().all(|chunk| chunk.generation == 8),
        "{chunks:?}"
    );
}

/// A name of store 1's that is an alias of store 0's collection of the same
/// space is never read or written through: Qdrant resolves the alias in
/// every request but its listing of collections, so every write and search
/// of store 1 refuses it, its listing holds nothing, and store 0's state and
/// chunks stay as they were.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_store_never_reads_or_writes_through_an_alias_under_its_name() {
    use qdrant_client::qdrant::CreateAliasBuilder;

    let scratch = Scratch::new();
    let (other, aliased) = (scratch.index(0), scratch.index(1));
    let (entity, fresh) = (id(1), id(2));
    let vectors = [at(&space(), 0.0), at(&space(), 0.5)];
    other
        .put(fact(entity), owner(10), 1, 7, true, &vectors)
        .await
        .unwrap();
    let held = state(&other, entity).await;
    let stored = scratch.chunks(entity).await;
    let alias = aliased.collection(&space());
    scratch
        .client
        .create_alias(CreateAliasBuilder::new(other.collection(&space()), &alias))
        .await
        .unwrap();

    let refused = |result: Result<(), StorageError>| {
        assert!(
            matches!(&result, Err(StorageError::Unavailable(text)) if text.contains("alias")),
            "{result:?}"
        );
    };
    refused(
        aliased
            .put(fact(entity), owner(10), 1, 9, true, &vectors)
            .await,
    );
    refused(
        aliased
            .put(fact(fresh), owner(10), 1, 1, true, &vectors)
            .await,
    );
    refused(aliased.delete(&[key(entity)], 10).await);
    refused(aliased.set_owner(&target(entity, 7), owner(11), 1).await);
    refused(aliased.set_head(&target(entity, 7), false, 1).await);
    let filter = VectorCandidateFilter {
        owners: vec![owner(10)],
        ..VectorCandidateFilter::default()
    };
    refused(
        aliased
            .nearest(&filter, &at(&space(), 0.0), 10)
            .await
            .map(drop),
    );
    // Its listing reads only collections listed under its own names.
    let listed = aliased.entries(None, 1000).await.unwrap();
    assert!(listed.entries.is_empty() && !listed.has_more, "{listed:?}");

    assert_eq!(state(&other, entity).await, held);
    assert_eq!(scratch.chunks(entity).await, stored);
    assert_eq!(scratch.chunk_points(fresh).await, 0);
    assert!(state(&other, fresh).await.is_none());
    assert_eq!(
        entry(&other, entity).await.map(|entry| entry.generation),
        Some(7)
    );
    let ranked = candidate(&other, owner(10), entity, SupersessionStatus::HeadsOnly)
        .await
        .unwrap();
    assert_eq!(ranked.generation, 7);

    scratch.client.delete_alias(&alias).await.unwrap();
}

/// Drop the point `id` behind the index, as a chunk lost outside it is.
async fn drop_point(scratch: &Scratch, id: Uuid) {
    scratch
        .client
        .delete_points(
            qdrant_client::qdrant::DeletePointsBuilder::new(scratch.only_collection().await)
                .points(Filter::must([Condition::has_id([point(id)])]))
                .wait(true),
        )
        .await
        .unwrap();
}

/// A committed publication read short of its chunks never ranks by the
/// chunks read: with its best chunk gone behind the index, as a
/// replacement drops it between two pages of the search's scan, the search
/// reads the key's state again and, finding the same publication, fails
/// rather than rank the memory by its weaker chunk. `entries` withdraws
/// that publication rather than list it, fencing the key at its generation
/// and keeping its claim sequence, so the store's sweep finds its head
/// without an entry.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_publication_read_short_of_its_chunks_never_ranks_by_the_rest() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let alice = owner(10);
    let entity = id(1);
    index
        .put(
            fact(entity),
            alice,
            1,
            1,
            true,
            &[at(&space(), 0.0), at(&space(), 1.0)],
        )
        .await
        .unwrap();
    let committed = state(&index, entity).await.unwrap().publication().unwrap();
    drop_point(
        &scratch,
        chunk_point_id(entity, stamp(1), committed.attempt, 0),
    )
    .await;
    let read = candidate_at(
        &index,
        alice,
        entity,
        SupersessionStatus::IncludeSuperseded,
        Pause::Bands,
        || async {},
    )
    .await;
    assert!(
        matches!(&read, Err(StorageError::Unavailable(text)) if text.contains("missing its chunks")),
        "{read:?}"
    );

    let before = state(&index, entity).await.unwrap();
    assert_eq!(entry(&index, entity).await, None);
    let withdrawn = state(&index, entity).await.unwrap();
    assert_eq!(withdrawn.publication(), None, "{withdrawn:?}");
    assert!(!withdrawn.cleared(), "{withdrawn:?}");
    assert_eq!(
        (withdrawn.fence, withdrawn.claim_seq, withdrawn.active),
        (1, before.claim_seq, before.active)
    );
    assert_eq!(
        candidate(&index, alice, entity, SupersessionStatus::IncludeSuperseded).await,
        None
    );
}

/// A publication `entries` withdraws for a lost chunk keeps its key's floor
/// at its generation (`Proxiima.Search.putLands`): a put of that generation
/// or an older one lands nothing, one that read the key before the
/// publication landed and claims it only after the withdrawal included, and
/// drops what it reserved; a put of a newer generation lands and ranks, and
/// drops the chunk the withdrawn publication left.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_withdrawn_publication_keeps_its_keys_floor() {
    let scratch = Scratch::new();
    let (a, b) = (scratch.index(0), scratch.index(0));
    let alice = owner(10);
    let entity = id(1);
    let chunks = [at(&space(), 0.0), at(&space(), 1.0)];
    // A put of 4 read the key and waits to claim it while 5 lands, loses
    // a chunk and is withdrawn.
    let delayed = prepared(entity, alice, 4, &chunks);
    put_at(&a, &delayed, Seam::Claim, None, || async {
        b.put(fact(entity), alice, 1, 5, true, &chunks)
            .await
            .unwrap();
        let committed = state(&b, entity).await.unwrap().publication().unwrap();
        drop_point(
            &scratch,
            chunk_point_id(entity, stamp(5), committed.attempt, 1),
        )
        .await;
        assert_eq!(entry(&b, entity).await, None);
    })
    .await
    .unwrap();
    let withdrawn = state(&a, entity).await.unwrap();
    assert_eq!(
        (withdrawn.fence, withdrawn.generation, withdrawn.landed),
        (5, 0, None)
    );
    assert_eq!(entry(&a, entity).await, None);
    assert!(
        scratch
            .chunks(entity)
            .await
            .iter()
            .all(|chunk| chunk.generation == 5),
        "the delayed put left a chunk"
    );

    for generation in [4, 5] {
        a.put(fact(entity), alice, 1, generation, true, &chunks)
            .await
            .unwrap();
        assert_eq!(entry(&a, entity).await, None, "{generation}");
        assert_eq!(
            candidate(&a, alice, entity, SupersessionStatus::IncludeSuperseded).await,
            None,
            "{generation}"
        );
        assert_eq!(state(&a, entity).await.unwrap().fence, 5, "{generation}");
    }

    a.put(fact(entity), alice, 1, 6, true, &chunks)
        .await
        .unwrap();
    assert_eq!(
        entry(&a, entity).await.map(|entry| entry.generation),
        Some(6)
    );
    let ranked = candidate(&a, alice, entity, SupersessionStatus::IncludeSuperseded)
        .await
        .unwrap();
    assert_eq!(ranked.generation, 6);
    assert!((ranked.similarity_score - 1.0).abs() < 1e-5, "{ranked:?}");
    let left = scratch.chunks(entity).await;
    assert!(
        left.len() == 2 && left.iter().all(|chunk| chunk.generation == 6),
        "{left:?}"
    );
}

/// A zero query reads each memory whole as a query along any direction
/// does: a committed publication short of a chunk fails it rather than
/// rank at zero, and every whole one ranks at zero.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_zero_query_never_ranks_a_publication_short_of_a_chunk() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let alice = owner(10);
    let (whole, short) = (id(1), id(2));
    let chunks = [at(&space(), 0.0), at(&space(), 1.0)];
    for entity in [whole, short] {
        index
            .put(fact(entity), alice, 1, 1, true, &chunks)
            .await
            .unwrap();
    }
    let zero = SpaceVector::new(space(), vec![0.0; space().dim().width()]).unwrap();
    let filter = VectorCandidateFilter {
        owners: vec![alice],
        supersession: SupersessionStatus::IncludeSuperseded,
        ..VectorCandidateFilter::default()
    };
    let page = index.nearest(&filter, &zero, 1000).await.unwrap();
    assert_eq!(
        page.candidates
            .iter()
            .map(|candidate| (candidate.memory_id.into_inner(), candidate.similarity_score))
            .collect::<Vec<_>>(),
        [(short, 0.0), (whole, 0.0)]
    );

    let committed = state(&index, short).await.unwrap().publication().unwrap();
    drop_point(
        &scratch,
        chunk_point_id(short, stamp(1), committed.attempt, 1),
    )
    .await;
    for query in [&zero, &at(&space(), 0.0)] {
        let failed = index.nearest(&filter, query, 1000).await;
        assert!(
            matches!(&failed, Err(StorageError::Unavailable(text)) if text.contains("missing its chunks")),
            "{query:?}: {failed:?}"
        );
    }
}

/// A listing that read a key's publication before a newer one replaced it,
/// and finds the chunks of the one it read gone, never withdraws the newer
/// one: it reads the key again and lists what it now holds, whole.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_listing_never_withdraws_the_publication_that_replaced_the_one_it_read() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let alice = owner(10);
    let entity = id(1);
    let chunks = [at(&space(), 0.0), at(&space(), 1.0)];
    index
        .put(fact(entity), alice, 1, 1, true, &chunks)
        .await
        .unwrap();
    let collection = index.collection(&space());
    let read = state(&index, entity).await.unwrap();
    let stale = index
        .listed(&collection, space().dim(), entity, &read)
        .unwrap()
        .unwrap();
    index
        .put(fact(entity), alice, 1, 2, true, &chunks)
        .await
        .unwrap();
    let replaced = state(&index, entity).await.unwrap();

    let listed = index
        .whole(&collection, space().dim(), vec![stale])
        .await
        .unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|entry| (entry.key.entity_id, entry.generation))
            .collect::<Vec<_>>(),
        [(entity, 2)]
    );
    assert_eq!(state(&index, entity).await, Some(replaced));
    let ranked = candidate(&index, alice, entity, SupersessionStatus::IncludeSuperseded)
        .await
        .unwrap();
    assert_eq!(ranked.generation, 2);
}

/// Every chunk keeps the components it was put with, bit for bit, beside
/// the unit vector the graph searches: a cancelling one, a subnormal one,
/// the largest `f32` and the zero vector alike. A state point holds no
/// vector.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn every_chunk_keeps_the_components_it_was_put_with() {
    use qdrant_client::qdrant::ScrollPointsBuilder;

    let scratch = Scratch::new();
    let index = scratch.index(0);
    let shaped = |head: &[f32]| {
        let mut values = vec![0.0; space().dim().width()];
        values[..head.len()].copy_from_slice(head);
        SpaceVector::new(space(), values).unwrap()
    };
    let chunks = [
        shaped(&[4.0, 1.0, -5.0]),
        shaped(&[1.0, 1e-9, -1.0]),
        shaped(&[1e-40, -f32::MIN_POSITIVE, 0.0]),
        shaped(&[f32::MAX, -f32::MAX]),
        shaped(&[]),
    ];
    let entity = id(1);
    index
        .put(fact(entity), owner(10), 1, 1, true, &chunks)
        .await
        .unwrap();
    let committed = state(&index, entity).await.unwrap().publication().unwrap();
    let response = scratch
        .client
        .scroll(
            ScrollPointsBuilder::new(scratch.only_collection().await)
                .limit(100)
                .with_payload(true)
                .with_vectors(true),
        )
        .await
        .unwrap();
    let mut seen = 0;
    for point in &response.result {
        let id = replies::point_uuid(point.id.as_ref()).unwrap();
        let vectors = point.vectors.as_ref();
        if id == entity {
            assert!(
                vectors.is_none_or(|vectors| vectors.get_vector_by_name("raw").is_none()
                    && vectors.get_vector_by_name("chunk").is_none()),
                "{point:?}"
            );
            continue;
        }
        let ordinal = (0..chunks.len())
            .find(|&ordinal| chunk_point_id(entity, stamp(1), committed.attempt, ordinal) == id)
            .expect("a chunk of the committed attempt");
        let Some(qdrant_client::qdrant::vector_output::Vector::Dense(raw)) =
            vectors.and_then(|vectors| vectors.get_vector_by_name("raw"))
        else {
            panic!("chunk {ordinal} without its components: {point:?}");
        };
        let bits = |values: &[f32]| {
            values
                .iter()
                .map(|value| value.to_bits())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            bits(&raw.data),
            bits(chunks[ordinal].values()),
            "chunk {ordinal}"
        );
        seen += 1;
    }
    assert_eq!(seen, chunks.len());
}

/// Simulate a lost reply after the operation that commits the generation. A retry
/// of that generation does no work, so even this partial delivery must have cleared
/// the old schema.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_commit_landed_in_part_leaves_no_older_class() {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let entity = id(1);
    let vectors = [at(&space(), 0.0)];
    let schema = |name: &str| Some(proxiima_core::SchemaId::new(name.to_owned()));
    index
        .put_batch(&[VectorPut {
            schema_id: schema("s/a"),
            ..entry_put(entity, owner(10), 7, &vectors)
        }])
        .await
        .unwrap();
    // Stop the unlabelled replacement just before commit.
    let put = prepared(entity, owner(10), 8, &vectors);
    put_at(&index, &put, Seam::Commit, Some(Seam::Commit), || async {})
        .await
        .unwrap();
    let collection = index.collection(&space());
    let states = index.states(&collection, "test", [entity]).await.unwrap();
    let commit = commit_operations(&[&put], &states);
    // Only the first operation of the commit lands.
    index
        .update(&collection, "test", commit[..1].to_vec())
        .await
        .unwrap();
    // The retry finds its generation landed and commits nothing again.
    let retry = prepared(entity, owner(10), 8, &vectors);
    put_at(&index, &retry, Seam::Claim, None, || async {})
        .await
        .unwrap();

    let held = state(&index, entity).await.expect("a state");
    assert_eq!(held.generation, 8);
    let landed = held.landed.expect("committed");
    assert_eq!(
        (landed.kind, landed.schema),
        (
            VectorCandidateKind::Memory(proxiima_core::MemoryKind::Fact),
            None
        )
    );
    // A merged null clears the old field. An upsert can store an explicit null.
    // Both represent an unknown schema.
    let payload = state_payload(&scratch, entity).await;
    assert!(
        matches!(
            payload.get(SCHEMA_ID).and_then(|value| value.kind.as_ref()),
            None | Some(qdrant_client::qdrant::value::Kind::NullValue(_))
        ),
        "{payload:?}"
    );
    // The replacement now qualifies for either schema at its new generation.
    for name in ["s/a", "s/b"] {
        let filter = VectorCandidateFilter {
            owners: vec![owner(10)],
            schema_ids: vec![proxiima_core::SchemaId::new(name.to_owned())],
            ..VectorCandidateFilter::default()
        };
        let page = index.nearest(&filter, &vectors[0], 10).await.unwrap();
        let ranked: Vec<(Uuid, i64)> = page
            .candidates
            .iter()
            .map(|candidate| (candidate.memory_id.into_inner(), candidate.generation))
            .collect();
        assert_eq!(ranked, [(entity, 8)], "{name}");
    }
}
