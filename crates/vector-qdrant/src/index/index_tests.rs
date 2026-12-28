use proxiima_core::storage_ports::{CandidateBound, VectorCandidateKind, VectorEntry};
use proxiima_core::{EmbeddableEntityRef, GoalId, MemoryId, MemoryKind, UserId};

use super::entries::{abandoned, merge_into, merged_page};
use qdrant_client::qdrant::condition::ConditionOneOf;

use super::search::{PageFill, ZeroBand, candidate_filter, candidate_page, next_band, rank};
use super::write::{PreparedPut, commit_operations, slices, unsent};
use super::*;
use crate::layout::{CHUNK_KIND, IS_MEMORY, MEMORY_KIND, SCHEMA_ID};
use crate::replies::{Hit, Landed, Publication, Shortlisted};

fn space(width: EmbeddingDim) -> EmbeddingSpace {
    EmbeddingSpace::new("m", width)
}

fn vector(space: &EmbeddingSpace, head: f32) -> SpaceVector {
    let mut values = vec![0.0; space.dim().width()];
    values[0] = head;
    SpaceVector::new(space.clone(), values).unwrap()
}

fn memory(id: u128) -> EmbeddableEntityRef {
    EmbeddableEntityRef::Memory {
        kind: MemoryKind::Fact,
        memory_id: MemoryId::new(Uuid::from_u128(id)),
    }
}

fn put(entity: EmbeddableEntityRef, generation: i64, vectors: &[SpaceVector]) -> VectorPut<'_> {
    VectorPut {
        schema_id: None,
        entity,
        owner: OwnerId::from(UserId::new(Uuid::from_u128(10))),
        version: 1,
        generation,
        is_head: true,
        vectors,
    }
}

fn refusal(entries: &[VectorPut<'_>]) -> String {
    match prepare(entries) {
        Err(StorageError::ConstraintViolation(text)) => text,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_batch_is_refused_whole_for_any_bad_entry() {
    let narrow = space(EmbeddingDim::D384);
    let wide = space(EmbeddingDim::D768);
    let good = [vector(&narrow, 1.0)];
    let mixed = [vector(&narrow, 1.0), vector(&wide, 1.0)];
    let mut nan = vector(&narrow, 1.0).values().to_vec();
    nan[3] = f32::NAN;
    let nan = [SpaceVector::new(narrow.clone(), nan).unwrap()];
    let mut infinite = vector(&narrow, 1.0).values().to_vec();
    infinite[0] = f32::INFINITY;
    let infinite = [SpaceVector::new(narrow.clone(), infinite).unwrap()];

    assert!(prepare(&[put(memory(1), 1, &good)]).is_ok());
    assert_eq!(
        refusal(&[put(memory(1), 1, &good), put(memory(2), 0, &good)]),
        "embedding generation must be positive"
    );
    assert!(refusal(&[put(memory(1), STAMP_LIMIT_PLUS_ONE, &good)]).contains("2^53"));
    assert_eq!(
        refusal(&[put(memory(1), 1, &[])]),
        "embedding must contain at least one chunk"
    );
    assert_eq!(
        refusal(&[put(memory(1), 1, &mixed)]),
        "embedding chunks must use one space"
    );
    assert_eq!(
        refusal(&[put(memory(1), 1, &nan)]),
        "embedding chunks must contain finite values"
    );
    assert_eq!(
        refusal(&[put(memory(1), 1, &infinite)]),
        "embedding chunks must contain finite values"
    );
}

const STAMP_LIMIT_PLUS_ONE: i64 = (1 << 53) + 1;

#[test]
fn an_entry_too_large_for_one_request_is_refused_before_any_debt() {
    let narrow = space(EmbeddingDim::D384);
    let most = MAX_UPSERT_COMPONENTS / narrow.dim().width();
    let chunks = vec![vector(&narrow, 1.0); most + 1];
    let small = [vector(&narrow, 1.0)];
    assert_eq!(most + 1, 5_462);
    assert!(
        refusal(&[put(memory(2), 1, &small), put(memory(1), 1, &chunks)]).contains("components")
    );
    assert!(
        unreachable_index()
            .validate_put_batch(&[put(memory(1), 1, &chunks)])
            .is_err()
    );
    assert!(prepare(&[put(memory(1), 1, &chunks[..most])]).is_ok());
}

/// Each slice holds at most [`MAX_SLICE_ENTRIES`] puts whose costs fit one
/// request, and ends only where the next put would break a budget.
fn assert_sliced_within_budgets(puts: &[PreparedPut<'_>]) {
    let budget = MAX_REQUEST_BYTES - REQUEST_FRAME_BYTES;
    let cut = slices(puts);
    assert_eq!(
        cut.iter().flat_map(Clone::clone).collect::<Vec<_>>(),
        (0..puts.len()).collect::<Vec<_>>()
    );
    for range in &cut {
        let cost: usize = puts[range.clone()].iter().map(|put| put.cost).sum();
        assert!(
            range.len() <= MAX_SLICE_ENTRIES && cost <= budget,
            "{range:?}"
        );
        if range.end < puts.len() {
            assert!(
                range.len() == MAX_SLICE_ENTRIES || cost + puts[range.end].cost > budget,
                "{range:?} ends early"
            );
        }
    }
}

#[test]
fn slices_stay_inside_the_request_budgets() {
    let narrow = space(EmbeddingDim::D384);
    let one = [vector(&narrow, 1.0)];
    let count = MAX_SLICE_ENTRIES * 2 + 22;
    let many: Vec<VectorPut<'_>> = (0..count as u128)
        .map(|n| put(memory(n), 1, &one))
        .collect();
    let spaces = prepare(&many).unwrap();
    let puts = &spaces.values().next().unwrap().1;
    assert_eq!(
        slices(puts),
        [
            0..MAX_SLICE_ENTRIES,
            MAX_SLICE_ENTRIES..MAX_SLICE_ENTRIES * 2,
            MAX_SLICE_ENTRIES * 2..count,
        ]
    );

    let half = vec![vector(&narrow, 1.0); MAX_UPSERT_COMPONENTS / 384 / 2];
    let whole = vec![vector(&narrow, 1.0); MAX_UPSERT_COMPONENTS / 384];
    let spaces = prepare(&[
        put(memory(1), 1, &half),
        put(memory(2), 1, &half),
        put(memory(3), 1, &one),
        put(memory(4), 1, &whole),
        put(memory(5), 1, &one),
        put(memory(6), 1, &whole),
    ])
    .unwrap();
    let puts = &spaces.values().next().unwrap().1;
    assert!(slices(puts).len() > 1);
    assert_sliced_within_budgets(puts);
    assert!(slices(&[]).is_empty());
}

#[test]
fn a_model_id_past_its_bound_in_bytes_is_refused_before_any_debt() {
    // Two bytes a character: the bound counts bytes.
    let longest = "é".repeat(MAX_MODEL_ID_BYTES / 2);
    let at_bound = EmbeddingSpace::new(longest.clone(), EmbeddingDim::D384);
    let chunk = [vector(&at_bound, 1.0)];
    assert!(prepare(&[put(memory(1), 1, &chunk)]).is_ok());

    let over = EmbeddingSpace::new(format!("{longest}m"), EmbeddingDim::D384);
    let chunk = [vector(&over, 1.0)];
    let error = unreachable_index()
        .validate_put_batch(&[put(memory(1), 1, &chunk)])
        .unwrap_err();
    assert!(
        matches!(&error, StorageError::ConstraintViolation(text) if text.contains("model id")),
        "{error:?}"
    );
}

#[test]
fn every_request_is_held_to_its_budget() {
    let small = UpdateBatchPointsBuilder::new("c", vec![delete_points(Filter::default())]).build();
    assert!(within_budget(&small).is_ok());
    let filter = Filter::must([Condition::matches(
        ENTITY_ID,
        vec!["x".repeat(1 << 10); MAX_REQUEST_BYTES >> 10],
    )]);
    let large = UpdateBatchPointsBuilder::new("c", vec![delete_points(filter)]).build();
    assert!(matches!(
        within_budget(&large),
        Err(StorageError::ConstraintViolation(_))
    ));
}

#[test]
fn a_failed_batch_names_every_entry_no_request_carried() {
    assert_eq!(unsent(5, &BTreeSet::from([1, 3])), [0, 2, 4]);
    assert_eq!(unsent(2, &BTreeSet::new()), [0, 1]);
    assert!(unsent(2, &BTreeSet::from([0, 1])).is_empty());
}

#[test]
fn a_zero_vector_is_a_valid_chunk() {
    let narrow = space(EmbeddingDim::D384);
    let zero = [vector(&narrow, 0.0)];
    assert!(prepare(&[put(memory(1), 1, &zero)]).is_ok());
}

/// A folded put: entity, generation, the batch index it is sent as, memory.
type Folded = (u128, i64, usize, bool);

#[test]
fn puts_of_one_key_fold_into_the_newest_and_spaces_group_apart() {
    let narrow = space(EmbeddingDim::D384);
    let wide = space(EmbeddingDim::D768);
    let a = [vector(&narrow, 1.0)];
    let b = [vector(&narrow, 0.5)];
    let c = [vector(&wide, 1.0)];
    let goal = EmbeddableEntityRef::Goal(GoalId::new(Uuid::from_u128(3)));
    let spaces = prepare(&[
        put(memory(1), 7, &a),
        put(memory(2), 2, &a),
        put(memory(1), 9, &b),
        put(memory(1), 8, &a),
        put(memory(1), 4, &c),
        put(goal, 5, &c),
    ])
    .unwrap();
    let grouped: Vec<(EmbeddingDim, Vec<Folded>)> = spaces
        .values()
        .map(|(space, puts)| {
            (
                space.dim(),
                puts.iter()
                    .map(|put| {
                        (
                            put.entity.as_u128(),
                            put.generation.get(),
                            put.index,
                            put.is_memory(),
                        )
                    })
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        grouped,
        [
            (EmbeddingDim::D384, vec![(1, 9, 2, true), (2, 2, 1, true)]),
            (EmbeddingDim::D768, vec![(1, 4, 4, true), (3, 5, 5, false)]),
        ]
    );
    let newest = &spaces.values().next().unwrap().1[0];
    assert!((newest.vectors[0].values()[0] - 0.5).abs() < f32::EPSILON);
}

/// A memory the graph shortlisted at the score it is ranked by.
fn hit(id: u128, score: f32, generation: i64) -> Hit {
    Hit {
        entity: Uuid::from_u128(id),
        score,
        publication: Publication {
            generation,
            attempt: Uuid::nil(),
        },
        graph_score: Some(score),
    }
}

fn ranked(page: &VectorCandidatePage) -> Vec<(u128, f32, i64)> {
    page.candidates
        .iter()
        .map(|c| {
            (
                c.memory_id.into_inner().as_u128(),
                c.similarity_score,
                c.generation,
            )
        })
        .collect()
}

#[test]
fn a_search_reads_wider_until_the_window_outscores_what_is_left() {
    let ranked = |hits: &[Hit]| {
        let mut hits = hits.to_vec();
        rank(&mut hits);
        hits
    };
    let full = |floor| PageFill::Full { floor };
    // Two resolved memories outscore the full page's floor.
    let two = ranked(&[hit(1, 0.9, 1), hit(2, 0.8, 1), hit(3, 0.7, 1)]);
    assert_eq!(next_band(&two, 2, full(0.7), 3, 3).unwrap(), None);
    // Memories tied at the floor may be outranked by unread ones of a larger id.
    let tied = ranked(&[hit(1, 0.9, 1), hit(2, 0.7, 1), hit(3, 0.7, 1)]);
    assert_eq!(next_band(&tied, 2, full(0.7), 3, 3).unwrap(), Some(6));
    // A resolved memory scored below its chunk's rank still waits for the floor.
    let rescored = ranked(&[hit(1, 0.9, 1), hit(2, 0.2, 1)]);
    assert_eq!(next_band(&rescored, 2, full(0.6), 3, 3).unwrap(), Some(6));
    // Wider pages stop at the cap.
    assert_eq!(
        next_band(&tied, 2, full(0.7), 1 << 14, MAX_TIE_GROUPS - 100).unwrap(),
        Some(100)
    );
}

/// Qdrant scores a chunk in `f32` against the query scaled to unit length,
/// a rounding below the exact cosine: memories at `[1, 1, 0, …]` score 1
/// exactly and the largest `f32` below 1 on the graph. A full page whose
/// floor is that score may leave more of them unread, so a window whose
/// memories reach the floor in Qdrant's own score reads on, as does one
/// whose memory the graph shortlisted by a weaker chunk.
#[test]
fn a_window_settles_only_above_the_floor_in_qdrants_own_score() {
    let full = |floor| PageFill::Full { floor };
    let shortlisted_at = |id, score, graph| Hit {
        graph_score: Some(graph),
        ..hit(id, score, 1)
    };
    let floor = 1.0 - f32::EPSILON / 2.0;
    let tied = [shortlisted_at(2, 1.0, floor), shortlisted_at(1, 1.0, floor)];
    assert_eq!(next_band(&tied, 1, full(floor), 2, 2).unwrap(), Some(4));
    let weaker = [shortlisted_at(1, 0.9, 0.2)];
    assert_eq!(next_band(&weaker, 1, full(0.2), 1, 1).unwrap(), Some(2));
    let apart = [shortlisted_at(1, 0.85, 0.85)];
    assert_eq!(next_band(&apart, 1, full(0.7), 1, 1).unwrap(), None);
    // A memory scored apart from the shortlist is held by its exact score.
    let unsynced = [Hit {
        graph_score: None,
        ..hit(1, 0.85, 1)
    }];
    assert_eq!(next_band(&unsynced, 1, full(0.7), 1, 1).unwrap(), None);
}

/// Qdrant answers fewer groups than asked while more remain, so a short
/// page bounds nothing: a window of one asks for two groups, the graph
/// answers one memory at 0.2, and another of its chunks scores it 0.8. That
/// outscores the page's weakest, and the search still reads the next page.
#[test]
fn a_short_page_reads_on_whatever_the_memories_read_score() {
    assert_eq!(PageFill::of(&[], 2), None);
    let answered = [Shortlisted {
        entity: Uuid::from_u128(1),
        score: 0.2,
    }];
    let fill = PageFill::of(&answered, 2).unwrap();
    assert_eq!(fill, PageFill::Short);
    assert_eq!(
        next_band(&[hit(1, 0.8, 1)], 1, fill, 2, 1).unwrap(),
        Some(4)
    );
    // Answered in full, the same page settles the window.
    let fill = PageFill::of(&answered, 1).unwrap();
    assert_eq!(fill, PageFill::Full { floor: 0.2 });
    assert_eq!(next_band(&[hit(1, 0.8, 1)], 1, fill, 1, 1).unwrap(), None);
}

#[test]
fn a_tie_wider_than_the_cap_fails_closed_rather_than_truncating() {
    let tied: Vec<Hit> = (0..u128::from(MAX_TIE_GROUPS))
        .map(|n| hit(n, 0.75, 1))
        .collect();
    let mut ranked = tied.clone();
    rank(&mut ranked);
    let full = PageFill::Full { floor: 0.75 };
    assert!(matches!(
        next_band(&ranked, 1, full, MAX_TIE_GROUPS, MAX_TIE_GROUPS),
        Err(StorageError::Unavailable(_))
    ));
    // Short pages read on only up to the same cap.
    assert!(matches!(
        next_band(&ranked, 1, PageFill::Short, MAX_TIE_GROUPS, MAX_TIE_GROUPS),
        Err(StorageError::Unavailable(_))
    ));
    // Settled at the same cap, it answers.
    assert_eq!(
        next_band(&[hit(1, 0.9, 1)], 1, full, MAX_TIE_GROUPS, MAX_TIE_GROUPS).unwrap(),
        None
    );
}

#[test]
fn hits_rank_by_clamped_score_then_id() {
    let mut hits = vec![
        hit(1, 0.5, 3),
        hit(2, 0.5, 4),
        hit(4, 1.000_001, 6),
        hit(6, 1.0, 9),
        hit(3, 0.7, 5),
    ];
    rank(&mut hits);
    let order: Vec<u128> = hits.iter().map(|hit| hit.entity.as_u128()).collect();
    assert_eq!(order, [6, 4, 3, 2, 1], "1.000001 and 1.0 tie at 1");
}

#[test]
fn the_zero_band_follows_the_positive_band_and_both_fill_the_window() {
    let positive = [hit(4, 1.000_001, 6), hit(2, 0.5, 4)];
    let zero = [(Uuid::from_u128(9), 7), (Uuid::from_u128(3), 5)];
    let page = candidate_page(&positive, &zero, 5, false);
    assert_eq!(
        ranked(&page),
        [(4, 1.0, 6), (2, 0.5, 4), (9, 0.0, 7), (3, 0.0, 5)]
    );
    assert_eq!(page.bound, CandidateBound::Unknown);
    let full = candidate_page(&positive, &zero, 4, false);
    assert_eq!(full.bound, CandidateBound::Bounded);
    let cut = candidate_page(&positive, &zero, 3, true);
    assert_eq!(ranked(&cut).len(), 3);
    assert_eq!(cut.bound, CandidateBound::Bounded);
    let empty = candidate_page(&[], &[], 5, false);
    assert_eq!(empty.bound, CandidateBound::Complete);
}

/// The bound replays `Proxiima.Search.chunkCandidateBound`.
#[test]
fn the_bound_follows_the_ledger() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json")).unwrap();
    let rows = vectors["Proxiima.Search.chunkCandidateBound"]
        .as_array()
        .unwrap();
    assert!(!rows.is_empty());
    for row in rows {
        let empty = row["in"][0].as_bool().unwrap();
        let reached_cap = row["in"][1].as_bool().unwrap();
        let found = if empty {
            Vec::new()
        } else {
            vec![hit(1, 0.5, 1)]
        };
        let window = if reached_cap { 1 } else { 2 };
        let bound = candidate_page(&found, &[], window, false).bound;
        let expected = match row["out"].as_str().unwrap() {
            "complete" => CandidateBound::Complete,
            "bounded" => CandidateBound::Bounded,
            "unknown" => CandidateBound::Unknown,
            other => panic!("{other}"),
        };
        assert_eq!(bound, expected, "{row}");
    }
}

fn entry(entity: u128, model: &str, width: EmbeddingDim) -> VectorEntry {
    VectorEntry {
        key: VectorKey {
            entity_id: Uuid::from_u128(entity),
            space: EmbeddingSpace::new(model, width),
        },
        owner: OwnerId::from(UserId::new(Uuid::from_u128(10))),
        version: 1,
        generation: 1,
        is_head: true,
    }
}

#[test]
fn spaces_merge_in_key_order_and_say_whether_more_remain() {
    let found = vec![
        entry(2, "b", EmbeddingDim::D384),
        entry(1, "b", EmbeddingDim::D384),
        entry(2, "a", EmbeddingDim::D768),
        entry(2, "a", EmbeddingDim::D384),
    ];
    let page = merged_page(found.clone(), 3);
    let keys: Vec<(u128, &str, usize)> = page
        .entries
        .iter()
        .map(|e| {
            let (id, model, width) = e.key.order();
            (id.as_u128(), model, width)
        })
        .collect();
    assert_eq!(keys, [(1, "b", 384), (2, "a", 384), (2, "a", 768)]);
    assert!(page.has_more);
    assert!(!merged_page(found.clone(), 4).has_more);
    let none = merged_page(found, 0);
    assert!(none.entries.is_empty());
    assert!(none.has_more);
    assert!(!merged_page(Vec::new(), 0).has_more);
}

#[test]
fn spaces_merge_one_page_at_a_time_as_they_would_all_at_once() {
    let models = ["a", "b", "c"];
    let widths = [EmbeddingDim::D384, EmbeddingDim::D768];
    // Each space answers its first entries strictly after nothing, in id
    // order, up to `limit + 1`, as `space_entries` does.
    let spaces: Vec<Vec<VectorEntry>> = models
        .iter()
        .flat_map(|model| widths.map(|width| (*model, width)))
        .enumerate()
        .map(|(n, (model, width))| {
            (0..20_u128)
                .map(|id| entry(id * 7 % 23 + n as u128, model, width))
                .collect::<Vec<_>>()
        })
        .collect();
    for limit in [0_usize, 1, 3, 10, 200] {
        let keep = limit + 1;
        let mut found = Vec::new();
        let mut peak = 0;
        let mut all = Vec::new();
        for space in &spaces {
            let mut page = space.clone();
            page.sort_by(|a, b| a.key.order().cmp(&b.key.order()));
            page.truncate(keep);
            all.extend(page.clone());
            peak = peak.max(found.len() + page.len());
            merge_into(&mut found, page, keep);
        }
        assert!(peak <= 2 * keep, "{limit}: {peak}");
        let merged = merged_page(found, limit);
        let whole = merged_page(all, limit);
        assert_eq!(merged.has_more, whole.has_more, "{limit}");
        let keys = |page: &VectorEntryPage| {
            page.entries
                .iter()
                .map(|e| e.key.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&merged), keys(&whole), "{limit}");
    }
}

#[test]
fn the_zero_band_holds_its_late_positives_to_the_window_and_its_reads_to_a_budget() {
    let mut band = ZeroBand::new(2, 3);
    for id in 1..=100_u16 {
        let score = if id % 2 == 0 {
            f32::from(id) / 1000.0
        } else {
            0.0
        };
        band.push(hit(u128::from(id), score, 1));
        assert!(band.late.len() < 6, "{}", band.late.len());
    }
    let mut late = band.late.clone();
    rank(&mut late);
    late.truncate(3);
    assert_eq!(
        late.iter()
            .map(|hit| hit.entity.as_u128())
            .collect::<Vec<_>>(),
        [100, 98, 96]
    );
    assert!(band.more_late);
    assert_eq!(
        band.zero
            .iter()
            .map(|(id, _)| id.as_u128())
            .collect::<Vec<_>>(),
        [97, 99]
    );
    assert!(band.more);

    // Few late positives are all kept, and none is said to be left out.
    let mut few = ZeroBand::new(2, 3);
    few.push(hit(1, 0.5, 1));
    few.push(hit(2, 0.4, 1));
    assert_eq!(few.late.len(), 2);
    assert!(!few.more_late);

    let over = |result: Result<(), StorageError>| matches!(result, Err(StorageError::Unavailable(text)) if text.contains("work budget"));
    let mut budget = ZeroBand::new(1, 1);
    assert!(budget.read(MAX_ZERO_BAND_SCANNED).is_ok());
    assert!(over(budget.read(1)));
}

#[test]
fn a_chunk_is_abandoned_once_its_attempt_neither_committed_nor_can() {
    let (mine, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let reserved = Publication {
        generation: 9,
        attempt: mine,
    };
    let state =
        |generation: i64, fence: i64, committed: Option<Uuid>, active: Option<Uuid>| KeyState {
            generation,
            active,
            claim_seq: 1,
            fence,
            unsynced: false,
            landed: committed.map(|attempt| Landed {
                attempt,
                chunks: std::num::NonZeroU32::MIN,
                model_id: "m".into(),
                dim: 384,
                owner: Uuid::from_u128(10),
                version: 1,
                is_head: true,
                kind: VectorCandidateKind::Memory(MemoryKind::Fact),
                schema: None,
                owner_revision: 0,
                head_revision: 0,
            }),
        };
    for (held, dropped) in [
        // A fence reaches its generation.
        (state(0, 10, None, None), true),
        (state(0, 9, None, Some(mine)), true),
        // Another attempt committed its generation or a newer one.
        (state(10, 0, Some(other), None), true),
        (state(9, 0, Some(other), None), true),
        // Another attempt took its claim and committed an older generation,
        // or holds the claim still: it never takes it back.
        (state(8, 0, Some(other), None), true),
        (state(7, 0, Some(other), Some(other)), true),
        (state(7, 8, Some(other), Some(other)), true),
        (state(0, 0, None, Some(other)), true),
        // No claim and no commit: one was released for good.
        (state(0, 0, None, None), true),
        // Its attempt is committed, or holds the claim.
        (state(9, 0, Some(mine), None), false),
        (state(7, 0, Some(other), Some(mine)), false),
        (state(0, 0, None, Some(mine)), false),
        (state(7, 8, Some(other), Some(mine)), false),
    ] {
        assert_eq!(abandoned(Some(&held), reserved), dropped, "{held:?}");
    }
    // An attempt claims its key before it reserves: a chunk without a state
    // is left over.
    assert!(abandoned(None, reserved));
}

/// An index whose server is never reached: every call below is refused
/// before a request.
fn unreachable_index() -> QdrantVectorIndex {
    let config =
        QdrantVectorIndexConfig::new("http://127.0.0.1:9", &proxiima_core::PlaintextHosts::none())
            .unwrap();
    QdrantVectorIndex::new(&config, 0).unwrap()
}

#[test]
fn a_schema_id_past_its_bound_in_bytes_is_refused_before_any_debt() {
    let chunk = [vector(&space(EmbeddingDim::D384), 1.0)];
    let classed = |schema: String| VectorPut {
        schema_id: Some(proxiima_core::SchemaId::new(schema)),
        ..put(memory(1), 1, &chunk)
    };
    // Two bytes a character: the bound counts bytes.
    let longest = "é".repeat(MAX_SCHEMA_ID_BYTES / 2);
    assert!(prepare(&[classed(longest.clone())]).is_ok());
    let error = unreachable_index()
        .validate_put_batch(&[classed(format!("{longest}s"))])
        .unwrap_err();
    assert!(
        matches!(&error, StorageError::ConstraintViolation(text) if text.contains("schema id")),
        "{error:?}"
    );
}

/// Decode the kind, schema and cleared fields from a single merged state update.
type ClassFields = (Option<String>, Option<String>, Vec<String>);

fn class_fields(operation: &PointsUpdateOperation) -> ClassFields {
    let Some(Operation::SetPayload(set)) = operation.operation.as_ref() else {
        panic!("a commit is one SetPayload per group: {operation:?}");
    };
    let text = |key: &str| crate::replies::text(&set.payload, key).map(str::to_owned);
    let nulls = [MEMORY_KIND, SCHEMA_ID]
        .into_iter()
        .filter(|field| {
            matches!(
                set.payload
                    .get(*field)
                    .and_then(|value| value.kind.as_ref()),
                Some(qdrant_client::qdrant::value::Kind::NullValue(_))
            )
        })
        .map(str::to_owned)
        .collect();
    (text(MEMORY_KIND), text(SCHEMA_ID), nulls)
}

/// Different schemas or kinds must never share one commit payload. Replacements
/// clear omitted fields in the same operation as the generation change.
#[test]
fn a_commit_names_each_puts_class_and_drops_what_it_does_not_name() {
    let chunk = [vector(&space(EmbeddingDim::D384), 1.0)];
    let schema = |name: &str| Some(proxiima_core::SchemaId::new(name.to_owned()));
    let view = EmbeddableEntityRef::Memory {
        kind: MemoryKind::Perspective,
        memory_id: MemoryId::new(Uuid::from_u128(4)),
    };
    let goal = EmbeddableEntityRef::Goal(GoalId::new(Uuid::from_u128(5)));
    let entries = [
        VectorPut {
            schema_id: schema("s/a"),
            ..put(memory(1), 5, &chunk)
        },
        VectorPut {
            schema_id: schema("s/b"),
            ..put(memory(2), 5, &chunk)
        },
        put(memory(3), 5, &chunk),
        VectorPut {
            schema_id: schema("s/a"),
            ..put(view, 5, &chunk)
        },
        VectorPut {
            schema_id: schema("g/a"),
            ..put(goal, 5, &chunk)
        },
    ];
    let mut spaces = prepare(&entries).unwrap();
    let puts = spaces.pop_first().unwrap().1.1;
    let holding: Vec<&PreparedPut<'_>> = puts.iter().collect();
    // Every key was claimed before: the merging path, as over an older
    // publication.
    let states: HashMap<Uuid, KeyState> = puts
        .iter()
        .map(|put| {
            let state = KeyState {
                generation: 1,
                active: Some(put.attempt),
                claim_seq: 2,
                fence: 0,
                unsynced: false,
                landed: None,
            };
            (put.entity, state)
        })
        .collect();
    let mut found: Vec<ClassFields> = commit_operations(&holding, &states)
        .iter()
        .map(class_fields)
        .collect();
    found.sort();
    let some = |text: &str| Some(text.to_owned());
    let mut expected: Vec<ClassFields> = vec![
        (some("Fact"), some("s/a"), Vec::new()),
        (some("Fact"), some("s/b"), Vec::new()),
        (some("Fact"), None, vec![SCHEMA_ID.to_owned()]),
        (some("Perspective"), some("s/a"), Vec::new()),
        (None, some("g/a"), vec![MEMORY_KIND.to_owned()]),
    ];
    expected.sort();
    assert_eq!(found, expected);
    // A chunk carries its memory's class as the state does.
    let chunk_of = |entity: u128| {
        let put = puts
            .iter()
            .find(|put| put.entity == Uuid::from_u128(entity))
            .unwrap();
        let payload = put.chunk_payload();
        (
            crate::replies::text(&payload, MEMORY_KIND).map(str::to_owned),
            crate::replies::text(&payload, SCHEMA_ID).map(str::to_owned),
        )
    };
    assert_eq!(chunk_of(1), (some("Fact"), some("s/a")));
    assert_eq!(chunk_of(3), (some("Fact"), None));
    assert_eq!(chunk_of(5), (None, some("g/a")));
}

/// Each requested label adds one condition that also permits unlabelled points.
#[test]
fn a_class_filter_adds_one_condition_per_field_that_unknown_passes() {
    let owner = OwnerId::from(UserId::new(Uuid::from_u128(10)));
    let plain = VectorCandidateFilter {
        owners: vec![owner],
        ..VectorCandidateFilter::default()
    };
    let classed = VectorCandidateFilter {
        schema_ids: vec![
            proxiima_core::SchemaId::new("s/a".into()),
            proxiima_core::SchemaId::new("s/b".into()),
        ],
        kind: VectorCandidateKind::Memory(MemoryKind::Abstraction),
        ..plain.clone()
    };
    for point_kind in [CHUNK_KIND, STATE_KIND] {
        let before = candidate_filter(&plain, point_kind);
        let after = candidate_filter(&classed, point_kind);
        assert_eq!(after.should, before.should);
        let (added, kept): (Vec<&Condition>, Vec<&Condition>) =
            after.must.iter().partition(|condition| {
                matches!(condition.condition_one_of, Some(ConditionOneOf::Filter(_)))
            });
        assert_eq!(kept, before.must.iter().collect::<Vec<_>>());
        let added: Vec<Filter> = added
            .into_iter()
            .map(|condition| match &condition.condition_one_of {
                Some(ConditionOneOf::Filter(nested)) => nested.clone(),
                other => panic!("expected a nested filter, got {other:?}"),
            })
            .collect();
        assert_eq!(
            added,
            [
                Filter::should([
                    Condition::is_empty(MEMORY_KIND),
                    Condition::matches(MEMORY_KIND, "Abstraction".to_owned()),
                ]),
                Filter::should([
                    Condition::is_empty(SCHEMA_ID),
                    Condition::matches(SCHEMA_ID, vec!["s/a".to_owned(), "s/b".to_owned()]),
                ]),
            ]
        );
    }
}

/// A search of Goals asks Qdrant for the points that say they are no memory's,
/// one of memories for the others, before any window.
#[test]
fn a_search_asks_for_memories_or_goals_alone() {
    let owner = OwnerId::from(UserId::new(Uuid::from_u128(10)));
    let asked = |kind, point_kind| {
        let filter = VectorCandidateFilter {
            owners: vec![owner],
            schema_ids: vec![proxiima_core::SchemaId::new("s/a".into())],
            kind,
            ..VectorCandidateFilter::default()
        };
        candidate_filter(&filter, point_kind).must
    };
    for point_kind in [CHUNK_KIND, STATE_KIND] {
        let memories = asked(VectorCandidateKind::AnyMemory, point_kind);
        let goals = asked(VectorCandidateKind::Goal, point_kind);
        let only_in = |these: &[Condition], those: &[Condition]| -> Vec<Condition> {
            let left = these.iter().filter(|asked| !those.contains(asked));
            left.cloned().collect()
        };
        let is_memory = |value: bool| vec![Condition::matches(IS_MEMORY, value)];
        assert_eq!(only_in(&memories, &goals), is_memory(true));
        assert_eq!(only_in(&goals, &memories), is_memory(false));
    }
}

fn refused<T: std::fmt::Debug>(result: Result<T, StorageError>) -> String {
    match result {
        Err(StorageError::ConstraintViolation(text)) => text,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn bad_calls_are_refused_before_any_request() {
    let index = unreachable_index();
    let narrow = space(EmbeddingDim::D384);
    let good = [vector(&narrow, 1.0)];
    let failed = index
        .put_batch(&[put(memory(1), 1, &good), put(memory(2), -3, &good)])
        .await
        .unwrap_err();
    assert!(matches!(failed.error, StorageError::ConstraintViolation(_)));
    assert_eq!(failed.unsent_indices, [0, 1], "nothing was sent");
    assert!(
        index
            .validate_put_batch(&[put(memory(2), 0, &good)])
            .is_err()
    );

    let key = VectorKey {
        entity_id: Uuid::from_u128(1),
        space: narrow.clone(),
    };
    assert_eq!(
        refused(index.delete(std::slice::from_ref(&key), 0).await),
        "delete fence must be positive"
    );
    let at = |generation| {
        [VectorMetadataTarget {
            key: key.clone(),
            generation,
        }]
    };
    let owner = OwnerId::from(UserId::new(Uuid::from_u128(10)));
    assert_eq!(
        refused(index.set_owner(&at(1), owner, 0).await),
        "metadata revision must be positive"
    );
    assert_eq!(
        refused(index.set_head(&at(0), true, 1).await),
        "metadata target generation must be positive"
    );
    assert!(refused(index.set_head(&at(1), true, (1 << 53) + 1).await).contains("2^53"));

    let mut nan = vector(&narrow, 1.0).values().to_vec();
    nan[1] = f32::NAN;
    let query = SpaceVector::new(narrow.clone(), nan).unwrap();
    let filter = VectorCandidateFilter {
        owners: vec![owner],
        ..VectorCandidateFilter::default()
    };
    refused(index.nearest(&filter, &query, 10).await);
    assert_eq!(
        refused(index.nearest(&filter, &vector(&narrow, 1.0), 1001).await),
        "a semantic window is at most 1000"
    );
    // A filter no request can carry is refused before any request.
    let owners: Vec<OwnerId> = (0..400_000_u128)
        .map(|n| OwnerId::from(UserId::new(Uuid::from_u128(n))))
        .collect();
    let crowded = VectorCandidateFilter {
        owners,
        ..VectorCandidateFilter::default()
    };
    assert!(refused(index.nearest(&crowded, &vector(&narrow, 1.0), 10).await).contains("filter"));
    // Nothing to rank is answered without a request.
    let query = vector(&narrow, 1.0);
    for (filter, window) in [(VectorCandidateFilter::default(), 10), (filter, 0)] {
        let page = index.nearest(&filter, &query, window).await.unwrap();
        assert_eq!(
            page,
            VectorCandidatePage::new(Vec::new(), CandidateBound::Complete)
        );
    }
}

#[test]
fn the_index_debug_output_names_no_secret() {
    let config =
        QdrantVectorIndexConfig::new("http://127.0.0.1:9", &proxiima_core::PlaintextHosts::none())
            .unwrap()
            .with_api_key("key-material")
            .unwrap();
    let debug = format!("{:?}", QdrantVectorIndex::new(&config, 4).unwrap());
    assert!(
        !debug.contains("key-material"),
        "api key leaked into Debug output"
    );
    assert!(
        debug.contains("store_number: 4"),
        "expected the store number in Debug output"
    );
}

/// A gRPC server that answers every request `Unavailable`, as a Qdrant
/// that went away mid-request does, and records the API key each carried.
#[derive(Clone, Default)]
struct Refusing {
    calls: std::sync::Arc<Mutex<Vec<Option<String>>>>,
}

impl tonic::server::NamedService for Refusing {
    const NAME: &'static str = "qdrant.Points";
}

impl tonic::codegen::Service<tonic::codegen::http::Request<tonic::body::Body>> for Refusing {
    type Response = tonic::codegen::http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: tonic::codegen::http::Request<tonic::body::Body>) -> Self::Future {
        let key = request
            .headers()
            .get("api-key")
            .and_then(|key| key.to_str().ok())
            .map(str::to_owned);
        self.calls.lock().unwrap().push(key);
        std::future::ready(Ok(tonic::Status::unavailable("gone").into_http()))
    }
}

/// A point update is sent once: a failure Qdrant may still apply later is
/// the caller's to retry, as a new attempt, never the client's, which
/// would send the same request again. The configured API key goes with it.
#[tokio::test]
async fn a_point_update_is_sent_once_with_the_api_key() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let refusing = Refusing::default();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(refusing.clone())
            .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener)),
    );
    let config = QdrantVectorIndexConfig::new(
        &format!("http://{address}"),
        &proxiima_core::PlaintextHosts::none(),
    )
    .unwrap()
    .with_api_key("test-key")
    .unwrap();
    let index = QdrantVectorIndex::new(&config, 0).unwrap();
    let failed = index
        .update(
            "c",
            "put",
            vec![delete_points(Filter::must([is_kind(CHUNK_KIND)]))],
        )
        .await;
    assert!(
        matches!(&failed, Err(StorageError::Unavailable(text)) if text == "qdrant put: gRPC Unavailable"),
        "{failed:?}"
    );
    assert_eq!(
        *refusing.calls.lock().unwrap(),
        [Some("test-key".to_owned())]
    );
    server.abort();
}

/// A gRPC server that answers every point lookup with one point larger than
/// any reply the index reads, as a collection made another way may hold.
#[derive(Clone, Copy)]
struct Oversized;

impl tonic::server::NamedService for Oversized {
    const NAME: &'static str = "qdrant.Points";
}

impl tonic::server::UnaryService<qdrant_client::qdrant::GetPoints> for Oversized {
    type Response = qdrant_client::qdrant::GetResponse;
    type Future = std::future::Ready<Result<tonic::Response<Self::Response>, tonic::Status>>;

    fn call(&mut self, _: tonic::Request<qdrant_client::qdrant::GetPoints>) -> Self::Future {
        let bulk = "x".repeat(MAX_RESPONSE_BYTES);
        let point = RetrievedPoint {
            payload: HashMap::from([("bulk".to_owned(), Value::from(bulk))]),
            ..RetrievedPoint::default()
        };
        std::future::ready(Ok(tonic::Response::new(
            qdrant_client::qdrant::GetResponse {
                result: vec![point],
                ..Default::default()
            },
        )))
    }
}

impl tonic::codegen::Service<tonic::codegen::http::Request<tonic::body::Body>> for Oversized {
    type Response = tonic::codegen::http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = tonic::codegen::BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: tonic::codegen::http::Request<tonic::body::Body>) -> Self::Future {
        Box::pin(async move {
            let mut grpc = tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
                .max_encoding_message_size(usize::MAX);
            Ok(grpc.unary(Oversized, request).await)
        })
    }
}

/// A point reply past what the index reads is refused as it is decoded,
/// before any of it is parsed, and names only its gRPC code.
#[tokio::test]
async fn a_point_reply_past_the_budget_is_refused_as_it_is_decoded() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(Oversized)
            .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener)),
    );
    let config = QdrantVectorIndexConfig::new(
        &format!("http://{address}"),
        &proxiima_core::PlaintextHosts::none(),
    )
    .unwrap();
    let index = QdrantVectorIndex::new(&config, 0).unwrap();
    let read = index.states("c", "entries", [Uuid::from_u128(1)]).await;
    assert!(
        matches!(&read, Err(StorageError::Unavailable(text)) if text == "qdrant entries: gRPC OutOfRange"),
        "{read:?}"
    );
    server.abort();
}

/// A Qdrant that describes collection `c` but lists only another name, as
/// it does where `c` is an alias, and never says where `c`'s shards are.
#[derive(Clone, Copy)]
struct AliasWithoutPlacement;

impl tonic::server::NamedService for AliasWithoutPlacement {
    const NAME: &'static str = "qdrant.Collections";
}

impl tonic::server::UnaryService<qdrant_client::qdrant::GetCollectionInfoRequest>
    for AliasWithoutPlacement
{
    type Response = qdrant_client::qdrant::GetCollectionInfoResponse;
    type Future = std::future::Ready<Result<tonic::Response<Self::Response>, tonic::Status>>;

    fn call(
        &mut self,
        _: tonic::Request<qdrant_client::qdrant::GetCollectionInfoRequest>,
    ) -> Self::Future {
        std::future::ready(Ok(tonic::Response::new(Self::Response {
            result: Some(CollectionInfo::default()),
            ..Default::default()
        })))
    }
}

impl tonic::server::UnaryService<qdrant_client::qdrant::ListCollectionsRequest>
    for AliasWithoutPlacement
{
    type Response = qdrant_client::qdrant::ListCollectionsResponse;
    type Future = std::future::Ready<Result<tonic::Response<Self::Response>, tonic::Status>>;

    fn call(
        &mut self,
        _: tonic::Request<qdrant_client::qdrant::ListCollectionsRequest>,
    ) -> Self::Future {
        std::future::ready(Ok(tonic::Response::new(Self::Response {
            collections: vec![qdrant_client::qdrant::CollectionDescription {
                name: "d".to_owned(),
            }],
            ..Default::default()
        })))
    }
}

impl tonic::codegen::Service<tonic::codegen::http::Request<tonic::body::Body>>
    for AliasWithoutPlacement
{
    type Response = tonic::codegen::http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = tonic::codegen::BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: tonic::codegen::http::Request<tonic::body::Body>) -> Self::Future {
        use qdrant_client::qdrant::{
            GetCollectionInfoRequest, GetCollectionInfoResponse, ListCollectionsRequest,
            ListCollectionsResponse,
        };
        Box::pin(async move {
            Ok(match request.uri().path() {
                "/qdrant.Collections/Get" => {
                    tonic::server::Grpc::new(tonic_prost::ProstCodec::<
                        GetCollectionInfoResponse,
                        GetCollectionInfoRequest,
                    >::default())
                    .unary(AliasWithoutPlacement, request)
                    .await
                }
                "/qdrant.Collections/List" => {
                    tonic::server::Grpc::new(tonic_prost::ProstCodec::<
                        ListCollectionsResponse,
                        ListCollectionsRequest,
                    >::default())
                    .unary(AliasWithoutPlacement, request)
                    .await
                }
                // Where the shards are is never answered.
                _ => std::future::pending().await,
            })
        })
    }
}

/// A refusal of the collection answers at once and does not wait for where
/// its shards are: here its name is an alias, and the placement never comes.
#[tokio::test]
async fn an_alias_is_refused_without_waiting_for_its_placement() {
    const PATIENCE: Duration = Duration::from_secs(30);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(AliasWithoutPlacement)
            .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener)),
    );
    let config = QdrantVectorIndexConfig::new(
        &format!("http://{address}"),
        &proxiima_core::PlaintextHosts::none(),
    )
    .unwrap()
    .with_timeout(Duration::from_secs(3600))
    .unwrap();
    let index = QdrantVectorIndex::new(&config, 0).unwrap();
    // The stand-in serves collections alone; the version check is not
    // what this test reads.
    index.server_checked.store(true, Ordering::Release);
    let inspected = tokio::time::timeout(PATIENCE, index.inspect("c", EmbeddingDim::D384))
        .await
        .expect("the refusal does not wait for the placement");
    assert!(
        matches!(&inspected, Err(StorageError::Unavailable(text)) if text == "qdrant collection name is an alias of another collection"),
        "{inspected:?}"
    );
    server.abort();
}
