//! The Qdrant index against a live server, held to the reference index
//! ([`InMemoryVectorIndex`]) and to the ledger's write rules.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Scratch, at, fact, id, space};
use proxiima_core::storage_ports::{
    CandidateBound, InMemoryVectorIndex, VectorCandidateFilter, VectorCandidateKind,
    VectorCandidatePage, VectorIndex, VectorKey, VectorMetadataTarget, VectorPut,
};
use proxiima_core::verbs::query::SupersessionStatus;
use proxiima_core::{
    EmbeddableEntityRef, EmbeddingDim, EmbeddingSpace, GoalId, MemoryId, MemoryKind, OwnerId,
    SchemaId, SpaceVector, StorageError, UserId,
};
use qdrant_client::qdrant::value::Kind;
use qdrant_client::qdrant::{
    BoolIndexParamsBuilder, CollectionStatus, Condition, CreateCollectionBuilder,
    CreateFieldIndexCollectionBuilder, DeleteFieldIndexCollectionBuilder,
    DeletePayloadPointsBuilder, Distance, FieldType, Filter, HnswConfigDiffBuilder,
    IntegerIndexParamsBuilder, KeywordIndexParamsBuilder, OptimizersConfigDiffBuilder,
    PayloadSchemaType, QuantizationType, ScalarQuantizationBuilder, ScrollPointsBuilder,
    SparseVectorParamsBuilder, SparseVectorsConfigBuilder, StrictModeConfigBuilder,
    UpdateCollectionBuilder, VectorParamsBuilder, VectorsConfigBuilder,
};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn owner(n: u128) -> OwnerId {
    OwnerId::from(UserId::new(Uuid::from_u128(n)))
}

fn key(entity: Uuid, space: &EmbeddingSpace) -> VectorKey {
    VectorKey {
        entity_id: entity,
        space: space.clone(),
    }
}

fn target(entity: Uuid, space: &EmbeddingSpace, generation: i64) -> [VectorMetadataTarget; 1] {
    [VectorMetadataTarget {
        key: key(entity, space),
        generation,
    }]
}

/// The same calls against the reference and the Qdrant index.
struct Twin {
    reference: InMemoryVectorIndex,
    qdrant: proxiima_vector_qdrant::QdrantVectorIndex,
}

impl Twin {
    async fn put(
        &self,
        entity: EmbeddableEntityRef,
        owner: OwnerId,
        generation: i64,
        is_head: bool,
        vectors: &[SpaceVector],
    ) {
        let put = [VectorPut {
            schema_id: None,
            entity,
            owner,
            version: i32::try_from(generation).unwrap_or(i32::MAX),
            generation,
            is_head,
            vectors,
        }];
        self.reference.put_batch(&put).await.unwrap();
        self.qdrant.put_batch(&put).await.unwrap();
    }

    async fn delete(&self, keys: &[VectorKey], fence: i64) {
        self.reference.delete(keys, fence).await.unwrap();
        self.qdrant.delete(keys, fence).await.unwrap();
    }

    async fn set_owner(&self, targets: &[VectorMetadataTarget], owner: OwnerId, revision: i64) {
        self.reference
            .set_owner(targets, owner, revision)
            .await
            .unwrap();
        self.qdrant
            .set_owner(targets, owner, revision)
            .await
            .unwrap();
    }

    async fn set_head(&self, targets: &[VectorMetadataTarget], is_head: bool, revision: i64) {
        self.reference
            .set_head(targets, is_head, revision)
            .await
            .unwrap();
        self.qdrant
            .set_head(targets, is_head, revision)
            .await
            .unwrap();
    }

    /// Both indexes hold the same entries and rank the same candidates.
    async fn agree(&self, queries: &[(VectorCandidateFilter, SpaceVector, u32)], step: &str) {
        assert_eq!(
            self.qdrant.entries(None, 1000).await.unwrap(),
            self.reference.entries(None, 1000).await.unwrap(),
            "entries after {step}"
        );
        for (filter, query, window) in queries {
            let expected = self
                .reference
                .nearest(filter, query, *window)
                .await
                .unwrap();
            let found = self.qdrant.nearest(filter, query, *window).await.unwrap();
            same_page(&found, &expected, &format!("{step}: {filter:?} {window}"));
        }
    }
}

fn same_page(found: &VectorCandidatePage, expected: &VectorCandidatePage, context: &str) {
    let ids = |page: &VectorCandidatePage| {
        page.candidates
            .iter()
            .map(|c| (c.memory_id, c.generation))
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(found), ids(expected), "{context}");
    for (found, expected) in found.candidates.iter().zip(&expected.candidates) {
        assert!(
            (found.similarity_score - expected.similarity_score).abs() < 1e-4,
            "{context}: {} vs {}",
            found.similarity_score,
            expected.similarity_score
        );
    }
    // The reference sees every candidate; an approximate search does not
    // claim a short page complete.
    let expected_bound = match expected.bound {
        CandidateBound::Complete if !expected.candidates.is_empty() => CandidateBound::Unknown,
        bound => bound,
    };
    assert_eq!(found.bound, expected_bound, "{context}");
}

fn filter(
    owners: &[OwnerId],
    memories: &[Uuid],
    supersession: SupersessionStatus,
) -> VectorCandidateFilter {
    VectorCandidateFilter {
        owners: owners.to_vec(),
        memories: memories.iter().copied().map(MemoryId::new).collect(),
        supersession,
        ..VectorCandidateFilter::default()
    }
}

/// Puts, fences, metadata and searches across two spaces, step by step as
/// the reference index answers them.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
#[allow(clippy::too_many_lines)] // One scenario, read top to bottom.
async fn the_index_answers_as_the_reference_does() -> TestResult {
    let scratch = Scratch::new();
    let twin = Twin {
        reference: InMemoryVectorIndex::default(),
        qdrant: scratch.index(3),
    };
    let narrow = space("m", EmbeddingDim::D384);
    let wide = space("m", EmbeddingDim::D768);
    let (alice, bob) = (owner(10), owner(11));
    let query = at(&narrow, 0.0);
    let queries = |memories: &[Uuid]| {
        let mut queries = Vec::new();
        for supersession in [
            SupersessionStatus::HeadsOnly,
            SupersessionStatus::IncludeSuperseded,
        ] {
            for window in [1, 2, 10] {
                queries.push((filter(&[alice], &[], supersession), query.clone(), window));
                queries.push((
                    filter(&[alice, bob], &[], supersession),
                    query.clone(),
                    window,
                ));
                queries.push((filter(&[], memories, supersession), query.clone(), window));
                queries.push((
                    filter(&[bob], memories, supersession),
                    query.clone(),
                    window,
                ));
            }
        }
        queries.push((
            filter(&[], &[], SupersessionStatus::IncludeSuperseded),
            query.clone(),
            10,
        ));
        queries.push((
            filter(&[alice], &[], SupersessionStatus::IncludeSuperseded),
            at(&wide, 0.0),
            10,
        ));
        queries
    };
    let picked = [id(2), id(6)];
    let queries = queries(&picked);

    // A memory's best chunk ranks it: id 1's second chunk is nearest.
    twin.put(
        fact(id(1)),
        alice,
        1,
        true,
        &[at(&narrow, 1.4), at(&narrow, 0.1), at(&narrow, 0.9)],
    )
    .await;
    twin.put(fact(id(2)), alice, 2, true, &[at(&narrow, 0.3)])
        .await;
    twin.put(fact(id(3)), bob, 3, true, &[at(&narrow, 0.2)])
        .await;
    twin.put(fact(id(6)), bob, 4, true, &[at(&narrow, 1.2)])
        .await;
    twin.put(fact(id(4)), alice, 5, true, &[at(&wide, 0.0)])
        .await;
    // A Goal is never among the memories.
    twin.put(
        EmbeddableEntityRef::Goal(GoalId::new(id(5))),
        alice,
        6,
        true,
        &[at(&narrow, 0.0)],
    )
    .await;
    // Opposite and zero vectors score zero.
    twin.put(
        fact(id(7)),
        alice,
        7,
        true,
        &[at(&narrow, std::f32::consts::PI)],
    )
    .await;
    let zero = SpaceVector::new(narrow.clone(), vec![0.0; 384])?;
    twin.put(fact(id(8)), alice, 8, true, &[zero]).await;
    twin.agree(&queries, "the first puts").await;
    // A zero window finds nothing, which is complete
    // (`Proxiima.Search.chunkCandidateBound`); the reference reports the cap
    // it reached instead.
    let none = twin
        .qdrant
        .nearest(
            &filter(&[alice], &[], SupersessionStatus::IncludeSuperseded),
            &query,
            0,
        )
        .await?;
    assert_eq!(
        none,
        VectorCandidatePage::new(Vec::new(), CandidateBound::Complete)
    );

    // A newer publication with fewer chunks replaces every old chunk.
    twin.put(fact(id(1)), alice, 9, true, &[at(&narrow, 1.0)])
        .await;
    assert_eq!(scratch.chunk_points(id(1)).await, 1);
    // A stale publication changes nothing.
    twin.put(fact(id(2)), alice, 1, true, &[at(&narrow, 0.0)])
        .await;
    twin.agree(&queries, "a newer and a stale put").await;

    // Owner and head move under their own revisions on the exact generation.
    twin.set_owner(&target(id(2), &narrow, 2), bob, 10).await;
    twin.set_owner(&target(id(2), &narrow, 2), alice, 9).await;
    twin.set_head(&target(id(3), &narrow, 3), false, 10).await;
    twin.set_head(&target(id(3), &narrow, 3), true, 4).await;
    twin.set_head(&target(id(1), &narrow, 1), false, 11).await;
    twin.set_owner(&target(id(6), &narrow, 99), alice, 12).await;
    twin.agree(&queries, "metadata").await;

    // A fence removes what it covers and keeps a newer generation.
    twin.delete(&[key(id(2), &narrow), key(id(6), &narrow)], 3)
        .await;
    twin.delete(&[key(id(4), &wide), key(id(9), &narrow)], 20)
        .await;
    assert_eq!(scratch.chunk_points(id(2)).await, 0);
    twin.agree(&queries, "fences").await;

    // A late put at or under a fence is refused; one above it lands.
    twin.put(fact(id(2)), alice, 3, true, &[at(&narrow, 0.0)])
        .await;
    twin.put(fact(id(9)), alice, 20, true, &[at(&narrow, 0.0)])
        .await;
    twin.put(fact(id(4)), alice, 21, true, &[at(&wide, 0.5)])
        .await;
    twin.put(fact(id(2)), bob, 22, false, &[at(&narrow, 0.05)])
        .await;
    twin.agree(&queries, "late puts").await;
    Ok(())
}

fn ledger_rows(decision: &str) -> Vec<serde_json::Value> {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../core/tests/ledger_vectors.json")).unwrap();
    let rows = vectors[decision].as_array().unwrap().clone();
    assert!(!rows.is_empty(), "{decision}");
    rows
}

/// The generation or revision `compared` with a stored `5`.
fn against_five(compared: &serde_json::Value) -> i64 {
    match compared.as_str() {
        Some("older") => 4,
        Some("same") => 5,
        Some("newer") => 6,
        _ => panic!("invalid comparison: {compared}"),
    }
}

/// Puts, deletes and metadata updates land as the ledger decides, each row
/// on its own key.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
#[allow(clippy::too_many_lines)] // One scenario, read top to bottom.
async fn writes_land_as_the_ledger_decides() -> TestResult {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let narrow = space("m", EmbeddingDim::D384);
    let vectors = [at(&narrow, 0.0)];
    let (stored_owner, incoming_owner) = (owner(10), owner(11));
    let mut next = 0;
    let mut fresh = || {
        next += 1;
        id(next)
    };
    let entry = |entity: Uuid| {
        let index = &index;
        async move {
            index
                .entries(None, 1000)
                .await
                .unwrap()
                .entries
                .into_iter()
                .find(|entry| entry.key.entity_id == entity)
                .map(|entry| (entry.owner, entry.generation, entry.is_head))
        }
    };

    for row in ledger_rows("Proxiima.Search.putLands") {
        let generation = against_five(&row["in"][0]);
        let lands = row["out"].as_bool().unwrap();
        let over_stored = fresh();
        index
            .put(fact(over_stored), stored_owner, 1, 5, true, &vectors)
            .await?;
        index
            .put(
                fact(over_stored),
                incoming_owner,
                2,
                generation,
                true,
                &vectors,
            )
            .await?;
        assert_eq!(
            entry(over_stored).await == Some((incoming_owner, generation, true)),
            lands,
            "over a stored generation: {row}"
        );
        let over_fence = fresh();
        index.delete(&[key(over_fence, &narrow)], 5).await?;
        index
            .put(
                fact(over_fence),
                incoming_owner,
                2,
                generation,
                true,
                &vectors,
            )
            .await?;
        assert_eq!(
            entry(over_fence).await.is_some(),
            lands,
            "over a fence: {row}"
        );
        assert_eq!(
            scratch.chunk_points(over_fence).await,
            u64::from(lands),
            "{row}"
        );
    }

    for row in ledger_rows("Proxiima.Search.deleteRemoves") {
        let fence = 10 - against_five(&row["in"][0]);
        let entity = fresh();
        index
            .put(fact(entity), stored_owner, 1, 5, true, &vectors)
            .await?;
        index.delete(&[key(entity, &narrow)], fence).await?;
        let removed = row["out"].as_bool().unwrap();
        assert_eq!(entry(entity).await.is_none(), removed, "{row}");
        assert_eq!(
            scratch.chunk_points(entity).await,
            u64::from(!removed),
            "{row}"
        );
    }

    for row in ledger_rows("Proxiima.Search.metadataLands") {
        let entity = fresh();
        index
            .put(fact(entity), stored_owner, 1, 5, true, &vectors)
            .await?;
        let at_five = target(entity, &narrow, 5);
        index.set_owner(&at_five, stored_owner, 5).await?;
        index.set_head(&at_five, true, 5).await?;
        let aimed = target(entity, &narrow, against_five(&row["in"][0]));
        let revision = against_five(&row["in"][1]);
        index.set_owner(&aimed, incoming_owner, revision).await?;
        index.set_head(&aimed, false, revision).await?;
        let lands = row["out"].as_bool().unwrap();
        let (owner, _, is_head) = entry(entity).await.unwrap();
        assert_eq!(owner == incoming_owner, lands, "owner: {row}");
        assert_eq!(!is_head, lands, "head: {row}");
        // The chunks follow the state: a search sees what `entries` lists.
        let heads_only = index
            .nearest(
                &filter(
                    &[incoming_owner],
                    &[],
                    SupersessionStatus::IncludeSuperseded,
                ),
                &vectors[0],
                1000,
            )
            .await?;
        assert_eq!(
            heads_only
                .candidates
                .iter()
                .any(|c| c.memory_id.into_inner() == entity),
            lands,
            "chunk owner: {row}"
        );
    }
    Ok(())
}

/// `entries` pages every space of the store, and no other store's, in key
/// order, exactly as the reference does.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn entries_page_across_spaces_in_key_order() -> TestResult {
    let scratch = Scratch::new();
    let index = scratch.index(1);
    let neighbour = scratch.index(2);
    let reference = InMemoryVectorIndex::default();
    let spaces = [
        space("b", EmbeddingDim::D384),
        space("a", EmbeddingDim::D768),
        space("a", EmbeddingDim::D384),
    ];
    let mut entities: Vec<Uuid> = (0..25).map(|_| Uuid::new_v4()).collect();
    // Ids that share every byte but the last and the first, to hold Qdrant's
    // id order to the reference's.
    entities.extend([
        Uuid::from_u128(u128::MAX - 1),
        Uuid::from_u128(1),
        Uuid::from_u128(1 << 127),
    ]);
    let mut generation = 0;
    for (n, entity) in entities.iter().enumerate() {
        for space in spaces.iter().take(1 + n % 3) {
            generation += 1;
            let vectors = [at(space, 0.0)];
            let put = [VectorPut {
                schema_id: None,
                entity: fact(*entity),
                owner: owner(10),
                version: 1,
                generation,
                is_head: n % 2 == 0,
                vectors: &vectors,
            }];
            index.put_batch(&put).await?;
            reference.put_batch(&put).await?;
        }
    }
    // Fenced keys and another store's keys are not entries.
    let fenced = [key(entities[0], &spaces[0]), key(entities[1], &spaces[1])];
    index.delete(&fenced, generation + 1).await?;
    reference.delete(&fenced, generation + 1).await?;
    neighbour
        .put(
            fact(Uuid::new_v4()),
            owner(10),
            1,
            1,
            true,
            &[at(&spaces[0], 0.0)],
        )
        .await?;

    for limit in [1, 7, 100] {
        let mut after: Option<VectorKey> = None;
        let mut pages = 0;
        loop {
            let found = index.entries(after.as_ref(), limit).await?;
            let expected = reference.entries(after.as_ref(), limit).await?;
            assert_eq!(found, expected, "limit {limit} after {after:?}");
            assert_eq!(
                index.entries(after.as_ref(), 0).await?,
                reference.entries(after.as_ref(), 0).await?,
                "an empty page still says whether more remain"
            );
            pages += 1;
            if !found.has_more {
                break;
            }
            after = found.entries.last().map(|entry| entry.key.clone());
        }
        assert!(pages >= 1);
    }
    Ok(())
}

/// A search over a space no write reached is complete and empty; so is the
/// listing of an empty store.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn an_untouched_store_holds_nothing() -> TestResult {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let narrow = space("m", EmbeddingDim::D384);
    let page = index
        .nearest(
            &filter(&[owner(1)], &[], SupersessionStatus::HeadsOnly),
            &at(&narrow, 0.0),
            10,
        )
        .await?;
    assert!(page.candidates.is_empty());
    assert_eq!(page.bound, CandidateBound::Complete);
    let entries = index.entries(None, 10).await?;
    assert!(entries.entries.is_empty() && !entries.has_more);
    index
        .set_owner(&target(id(1), &narrow, 1), owner(2), 1)
        .await?;
    index.set_head(&target(id(1), &narrow, 1), false, 1).await?;
    assert!(
        scratch.collections().await.is_empty(),
        "metadata makes no collection"
    );
    Ok(())
}

/// A batch failing in one space names the entries no request carried: the
/// spaces after it. The space before it landed; once the space's collection
/// is whole again, `entries` lists again and the retry lands the rest.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_failed_batch_names_the_entries_it_never_sent() -> TestResult {
    let scratch = Scratch::new();
    let index = scratch.index(0);
    let (a, b, c) = (
        space("a", EmbeddingDim::D384),
        space("b", EmbeddingDim::D384),
        space("c", EmbeddingDim::D384),
    );
    index
        .put(fact(id(1)), owner(10), 1, 1, true, &[at(&b, 0.0)])
        .await?;
    // `b`'s collection comes back holding another vector, so its first
    // write is refused before any request carries an entry.
    let collection = scratch.only_collection().await;
    scratch.drop_collection(&collection).await;
    let mut dot = VectorsConfigBuilder::default();
    dot.add_named_vector_params("chunk", VectorParamsBuilder::new(384, Distance::Dot));
    scratch
        .client
        .create_collection(CreateCollectionBuilder::new(&collection).vectors_config(dot))
        .await?;

    let (va, vb, vc) = ([at(&a, 0.0)], [at(&b, 0.0)], [at(&c, 0.0)]);
    let put = |entity, generation, vectors| VectorPut {
        schema_id: None,
        entity: fact(entity),
        owner: owner(10),
        version: 1,
        generation,
        is_head: true,
        vectors,
    };
    let batch = [put(id(3), 4, &vc), put(id(2), 3, &vb), put(id(1), 2, &va)];
    let failed = index.put_batch(&batch).await.unwrap_err();
    assert!(
        matches!(failed.error, StorageError::Unavailable(_)),
        "{failed}"
    );
    assert_eq!(failed.unsent_indices, [0, 1]);
    // `a` landed; `entries` refuses to read past `b`'s collection, which it
    // would sweep, until that is whole again.
    assert_eq!(scratch.chunk_points(id(1)).await, 1);
    assert_eq!(scratch.collections().await.len(), 2);
    let refused = index.entries(None, 10).await;
    assert!(
        matches!(&refused, Err(StorageError::Unavailable(_))),
        "{refused:?}"
    );

    scratch.drop_collection(&collection).await;
    index.put_batch(&batch).await?;
    let held: Vec<(Uuid, String)> = index
        .entries(None, 10)
        .await?
        .entries
        .into_iter()
        .map(|entry| (entry.key.entity_id, entry.key.space.model_id().to_owned()))
        .collect();
    assert_eq!(
        held,
        [
            (id(1), "a".into()),
            (id(2), "b".into()),
            (id(3), "c".into())
        ]
    );
    Ok(())
}

/// Racing puts and deletes of one key end where any order of them ends: the
/// newest put lands when it is above every fence, and only its chunks stay.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn racing_puts_and_deletes_settle_on_the_ledger_floor() -> TestResult {
    let scratch = Scratch::new();
    let index = Arc::new(scratch.index(0));
    let narrow = space("m", EmbeddingDim::D384);
    for (round, fences) in [[7_i64, 12], [30, 2], [40, 41]].into_iter().enumerate() {
        let entity = id(100 + u128::try_from(round)?);
        let mut tasks = Vec::new();
        for generation in 1..=24_i64 {
            let index = Arc::clone(&index);
            let narrow = narrow.clone();
            tasks.push(tokio::spawn(async move {
                let chunks: Vec<SpaceVector> = (0..=generation % 3)
                    .map(|n| at(&narrow, f32::from(u8::try_from(n).unwrap()) / 4.0))
                    .collect();
                index
                    .put(fact(entity), owner(10), 1, generation, true, &chunks)
                    .await
            }));
        }
        for fence in fences {
            let index = Arc::clone(&index);
            let key = key(entity, &narrow);
            tasks.push(tokio::spawn(
                async move { index.delete(&[key], fence).await },
            ));
        }
        for task in tasks {
            task.await??;
        }
        let fence = fences.into_iter().max().unwrap_or(0);
        let held = index.entries(None, 1000).await?.entries;
        let held = held.iter().find(|entry| entry.key.entity_id == entity);
        if fence < 24 {
            assert_eq!(
                held.map(|entry| entry.generation),
                Some(24),
                "round {round}"
            );
            assert_eq!(
                scratch.chunk_points(entity).await,
                1,
                "round {round}: 24 % 3 + 1 chunks"
            );
        } else {
            assert!(held.is_none(), "round {round}");
            assert_eq!(scratch.chunk_points(entity).await, 0, "round {round}");
        }
    }
    Ok(())
}

/// A vector of `space` whose cosine with [`at`]`(space, 0.0)` is `cosine`.
fn cosine(space: &EmbeddingSpace, cosine: f32) -> SpaceVector {
    at(space, cosine.acos())
}

/// A vector of `space` with `head` first and zeros after it.
fn headed(space: &EmbeddingSpace, head: f32) -> SpaceVector {
    let mut values = vec![0.0; space.dim().width()];
    values[0] = head;
    SpaceVector::new(space.clone(), values).unwrap()
}

/// At a window's cutoff, memories that score alike rank by id, descending,
/// as the reference ranks them: negative cosines all score zero, and equal
/// positive ones tie.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn ties_at_the_cutoff_rank_by_memory_id() -> TestResult {
    let scratch = Scratch::new();
    let twin = Twin {
        reference: InMemoryVectorIndex::default(),
        qdrant: scratch.index(0),
    };
    let narrow = space("m", EmbeddingDim::D384);
    let (negative, tied, mixed) = (owner(10), owner(11), owner(12));
    // The smaller id is the less negative: raw cosine would rank it first.
    twin.put(fact(id(1)), negative, 1, true, &[cosine(&narrow, -0.2)])
        .await;
    twin.put(fact(id(2)), negative, 2, true, &[cosine(&narrow, -0.8)])
        .await;
    twin.put(fact(id(3)), tied, 3, true, &[cosine(&narrow, 0.75)])
        .await;
    twin.put(fact(id(4)), tied, 4, true, &[cosine(&narrow, 0.75)])
        .await;
    twin.put(fact(id(5)), tied, 5, true, &[cosine(&narrow, 0.75)])
        .await;
    twin.put(fact(id(6)), mixed, 6, true, &[cosine(&narrow, 0.5)])
        .await;
    twin.put(fact(id(7)), mixed, 7, true, &[cosine(&narrow, -0.5)])
        .await;
    let zero = SpaceVector::new(narrow.clone(), vec![0.0; 384])?;
    twin.put(fact(id(8)), mixed, 8, true, std::slice::from_ref(&zero))
        .await;
    twin.put(fact(id(9)), mixed, 9, true, &[cosine(&narrow, 0.5)])
        .await;

    let query = at(&narrow, 0.0);
    let first = |owner| {
        let twin = &twin;
        let query = &query;
        async move {
            twin.qdrant
                .nearest(
                    &filter(&[owner], &[], SupersessionStatus::HeadsOnly),
                    query,
                    1,
                )
                .await
                .unwrap()
        }
    };
    let negative_first = first(negative).await;
    assert_eq!(negative_first.candidates[0].memory_id.into_inner(), id(2));
    assert!(negative_first.candidates[0].similarity_score.abs() < f32::EPSILON);
    assert_eq!(negative_first.bound, CandidateBound::Bounded);
    let tied_first = first(tied).await;
    assert_eq!(tied_first.candidates[0].memory_id.into_inner(), id(5));
    assert!((tied_first.candidates[0].similarity_score - 0.75).abs() < 1e-5);

    let mut queries = Vec::new();
    for owners in [
        vec![negative],
        vec![tied],
        vec![mixed],
        vec![negative, mixed],
    ] {
        for window in 1..=5 {
            for query in [query.clone(), zero.clone()] {
                queries.push((
                    filter(&owners, &[], SupersessionStatus::HeadsOnly),
                    query,
                    window,
                ));
            }
        }
    }
    twin.agree(&queries, "ties").await;
    Ok(())
}

/// A vector at the edge of `f32`, huge or subnormal, compares by its
/// direction: it scores one against itself.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn extreme_magnitudes_score_by_direction() -> TestResult {
    let scratch = Scratch::new();
    let twin = Twin {
        reference: InMemoryVectorIndex::default(),
        qdrant: scratch.index(0),
    };
    let narrow = space("m", EmbeddingDim::D384);
    for (n, head) in [(1, f32::MAX), (2, 1e-40_f32), (3, -f32::MAX)] {
        let vector = headed(&narrow, head);
        twin.put(
            fact(id(n)),
            owner(n),
            1,
            true,
            std::slice::from_ref(&vector),
        )
        .await;
        let page = twin
            .qdrant
            .nearest(
                &filter(&[owner(n)], &[], SupersessionStatus::HeadsOnly),
                &vector,
                10,
            )
            .await?;
        assert_eq!(page.candidates.len(), 1, "{head}");
        assert!(
            (page.candidates[0].similarity_score - 1.0).abs() < 1e-6,
            "{head}: {}",
            page.candidates[0].similarity_score
        );
        let queries = [
            (
                filter(&[owner(n)], &[], SupersessionStatus::HeadsOnly),
                vector,
                10,
            ),
            (
                filter(&[owner(n)], &[], SupersessionStatus::HeadsOnly),
                headed(&narrow, 1.0),
                10,
            ),
        ];
        twin.agree(&queries, &format!("head {head}")).await;
    }
    Ok(())
}

/// Generations, fences and revisions compare exactly at `2^53 - 1` and
/// `2^53`, the largest stamps Qdrant's double ranges hold.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn stamps_compare_exactly_up_to_two_to_the_53() -> TestResult {
    const TOP: i64 = 1 << 53;
    const BELOW: i64 = TOP - 1;
    let scratch = Scratch::new();
    let twin = Twin {
        reference: InMemoryVectorIndex::default(),
        qdrant: scratch.index(0),
    };
    let narrow = space("m", EmbeddingDim::D384);
    let vectors = [at(&narrow, 0.0)];
    let (alice, bob) = (owner(10), owner(11));
    let queries = [(
        filter(&[alice, bob], &[], SupersessionStatus::HeadsOnly),
        at(&narrow, 0.0),
        10,
    )];

    // A put at a stored generation is a duplicate; one above it lands.
    twin.put(fact(id(1)), alice, BELOW, true, &vectors).await;
    twin.put(fact(id(1)), bob, BELOW, true, &vectors).await;
    twin.agree(&queries, "a duplicate put at 2^53 - 1").await;
    twin.put(fact(id(1)), bob, TOP, true, &vectors).await;
    twin.agree(&queries, "a put at 2^53").await;

    // A fence below a generation keeps it; one at it removes it, and holds.
    twin.put(fact(id(2)), alice, BELOW, true, &vectors).await;
    twin.delete(&[key(id(2), &narrow)], BELOW - 1).await;
    twin.agree(&queries, "a fence below").await;
    twin.delete(&[key(id(2), &narrow)], BELOW).await;
    twin.put(fact(id(2)), alice, BELOW, true, &vectors).await;
    twin.agree(&queries, "a fence at the generation").await;
    twin.put(fact(id(2)), alice, TOP, true, &vectors).await;
    twin.agree(&queries, "a put above the fence").await;
    twin.delete(&[key(id(2), &narrow)], TOP).await;
    twin.agree(&queries, "a fence at 2^53").await;

    // A revision equal to the stored one lands nothing; a higher one lands.
    twin.put(fact(id(3)), alice, TOP, true, &vectors).await;
    twin.set_owner(&target(id(3), &narrow, TOP), bob, BELOW)
        .await;
    twin.set_owner(&target(id(3), &narrow, TOP), alice, BELOW)
        .await;
    twin.set_head(&target(id(3), &narrow, TOP), false, BELOW)
        .await;
    twin.set_head(&target(id(3), &narrow, TOP), true, BELOW)
        .await;
    twin.agree(&queries, "revisions at 2^53 - 1").await;
    twin.set_owner(&target(id(3), &narrow, TOP), alice, TOP)
        .await;
    twin.set_head(&target(id(3), &narrow, TOP), true, TOP).await;
    twin.agree(&queries, "revisions at 2^53").await;
    assert_eq!(
        scratch.chunks(id(3)).await[0].owner,
        Some(alice.into_inner().to_string())
    );
    Ok(())
}

/// A pseudo-random vector of `space`, the same for the same `seed`.
fn scattered(space: &EmbeddingSpace, seed: u64) -> SpaceVector {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let values = (0..space.dim().width())
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // The top 24 bits as a value in `-1..1`.
            #[allow(clippy::cast_precision_loss)]
            let unit = (state >> 40) as f32 / (1 << 23) as f32 - 1.0;
            unit
        })
        .collect();
    SpaceVector::new(space.clone(), values).unwrap()
}

/// Once Qdrant has built the per-owner graph and its int8 quantization, a
/// search still ranks as the reference does: every memory it admits is
/// scored exactly against its stored `f32` vectors.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_search_through_the_built_quantized_graph_ranks_exactly() -> TestResult {
    let scratch = Scratch::new();
    let twin = Twin {
        reference: InMemoryVectorIndex::default(),
        qdrant: scratch.index(0),
    };
    let narrow = space("m", EmbeddingDim::D384);
    for n in 0..400_u64 {
        twin.put(
            fact(id(u128::from(n))),
            owner(10 + u128::from(n % 2)),
            i64::try_from(n)? + 1,
            true,
            &[scattered(&narrow, n), scattered(&narrow, n + 1000)],
        )
        .await;
    }
    // Index every segment from its first kilobyte instead of the default
    // 10 MB, once every point is in: the graph is built in one pass.
    let collection = scratch.only_collection().await;
    scratch
        .client
        .update_collection(
            UpdateCollectionBuilder::new(&collection)
                .optimizers_config(OptimizersConfigDiffBuilder::default().indexing_threshold(1)),
        )
        .await?;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let info = scratch
            .client
            .collection_info(&collection)
            .await?
            .result
            .expect("collection info");
        if info.status == CollectionStatus::Green as i32
            && info.indexed_vectors_count.unwrap_or(0) > 0
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the graph was not built: {info:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let queries: Vec<_> = (0..8)
        .flat_map(|n| {
            [owner(10), owner(11)].map(|owner| {
                (
                    filter(&[owner], &[], SupersessionStatus::HeadsOnly),
                    scattered(&narrow, 5000 + n),
                    10,
                )
            })
        })
        .collect();
    twin.agree(&queries, "a built graph").await;
    Ok(())
}

/// The raw vector this index makes: as put, on disk, without a graph.
fn raw() -> VectorParamsBuilder {
    VectorParamsBuilder::new(384, Distance::Dot)
        .on_disk(true)
        .hnsw_config(HnswConfigDiffBuilder::default().m(0).payload_m(0))
}

/// The collection this index makes, with `chunk` as its chunk vector,
/// quantized in int8 at `quantile`, `raw` as its raw vector and `extra` as
/// a third named vector.
fn shaped(
    collection: &str,
    chunk: VectorParamsBuilder,
    raw: VectorParamsBuilder,
    extra: Option<&str>,
    quantile: f32,
) -> CreateCollectionBuilder {
    let mut vectors = VectorsConfigBuilder::default();
    vectors.add_named_vector_params(
        "chunk",
        chunk.quantization_config(
            ScalarQuantizationBuilder::default()
                .r#type(QuantizationType::Int8.into())
                .quantile(quantile)
                .always_ram(true),
        ),
    );
    vectors.add_named_vector_params("raw", raw);
    if let Some(extra) = extra {
        vectors.add_named_vector_params(
            extra,
            VectorParamsBuilder::new(384, Distance::Cosine).on_disk(true),
        );
    }
    CreateCollectionBuilder::new(collection)
        .vectors_config(vectors)
        .hnsw_config(
            HnswConfigDiffBuilder::default()
                .m(0)
                .payload_m(16)
                .on_disk(true),
        )
        .on_disk_payload(true)
}

/// The payload indexes a space collection needs but `active_attempt`.
const ALMOST_EVERY_INDEX: [(&str, FieldType); 15] = [
    ("kind", FieldType::Keyword),
    ("published", FieldType::Bool),
    ("present", FieldType::Bool),
    ("has_vector", FieldType::Bool),
    ("metadata_sync_pending", FieldType::Bool),
    ("entity_id", FieldType::Keyword),
    ("owner_id", FieldType::Keyword),
    ("is_head", FieldType::Bool),
    ("is_memory", FieldType::Bool),
    ("generation", FieldType::Integer),
    ("attempt_id", FieldType::Keyword),
    ("delete_fence", FieldType::Integer),
    ("claim_seq", FieldType::Integer),
    ("owner_revision", FieldType::Integer),
    ("head_revision", FieldType::Integer),
];

/// The payload indexes a test adds to a collection before the index reads
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Indexed {
    None,
    /// [`ALMOST_EVERY_INDEX`], the owner index without its tenant flag.
    Shared,
    /// [`ALMOST_EVERY_INDEX`], the owner index a tenant one without a graph.
    Graphless,
    /// [`ALMOST_EVERY_INDEX`], every index but the owner's in memory and with
    /// graph links of its own, as an older release of the index made them.
    InMemory,
    /// One index on a field this index never filters on.
    Unrelated,
}

/// The payload index of `field` on `collection` as the index makes it, but
/// the one `indexed` names.
fn indexed_as(
    collection: &str,
    field: &str,
    kind: FieldType,
    indexed: Indexed,
) -> CreateFieldIndexCollectionBuilder {
    let index = CreateFieldIndexCollectionBuilder::new(collection, field, kind);
    match (field, kind) {
        ("owner_id", _) if indexed == Indexed::Shared => index,
        ("owner_id", _) => index.field_index_params(
            KeywordIndexParamsBuilder::default()
                .is_tenant(true)
                .enable_hnsw(indexed != Indexed::Graphless),
        ),
        _ if indexed == Indexed::InMemory => index,
        (_, FieldType::Keyword) => index.field_index_params(
            KeywordIndexParamsBuilder::default()
                .on_disk(true)
                .enable_hnsw(false),
        ),
        (_, FieldType::Integer) => index.field_index_params(
            IntegerIndexParamsBuilder::default()
                .on_disk(true)
                .enable_hnsw(false),
        ),
        _ => index.field_index_params(BoolIndexParamsBuilder::default().enable_hnsw(false)),
    }
}

/// Collections named `collection` that this index would not make, each
/// with the payload indexes the test adds.
#[expect(clippy::too_many_lines, reason = "one entry per shape")]
fn other_shapes(collection: &str) -> Vec<(&'static str, CreateCollectionBuilder, Indexed)> {
    let chunk = || VectorParamsBuilder::new(384, Distance::Cosine).on_disk(true);
    let mut wide = VectorsConfigBuilder::default();
    wide.add_named_vector_params("chunk", VectorParamsBuilder::new(768, Distance::Cosine));
    let mut dot = VectorsConfigBuilder::default();
    dot.add_named_vector_params("chunk", VectorParamsBuilder::new(384, Distance::Dot));
    vec![
        (
            "unnamed",
            CreateCollectionBuilder::new(collection)
                .vectors_config(VectorParamsBuilder::new(384, Distance::Cosine)),
            Indexed::None,
        ),
        (
            "wide",
            CreateCollectionBuilder::new(collection).vectors_config(wide),
            Indexed::None,
        ),
        (
            "dot",
            CreateCollectionBuilder::new(collection).vectors_config(dot),
            Indexed::None,
        ),
        (
            "a second vector",
            shaped(collection, chunk(), raw(), Some("other"), 0.99),
            Indexed::None,
        ),
        (
            "a raw vector Qdrant scales to unit length",
            shaped(
                collection,
                chunk(),
                VectorParamsBuilder::new(384, Distance::Cosine).on_disk(true),
                None,
                0.99,
            ),
            Indexed::None,
        ),
        (
            "a raw vector with per-owner graphs",
            shaped(
                collection,
                chunk(),
                VectorParamsBuilder::new(384, Distance::Dot).on_disk(true),
                None,
                0.99,
            ),
            Indexed::None,
        ),
        (
            "vectors in memory",
            shaped(
                collection,
                VectorParamsBuilder::new(384, Distance::Cosine).on_disk(false),
                raw(),
                None,
                0.99,
            ),
            Indexed::None,
        ),
        (
            "a graph of its own",
            shaped(
                collection,
                chunk().hnsw_config(HnswConfigDiffBuilder::default().m(16)),
                raw(),
                None,
                0.99,
            ),
            Indexed::None,
        ),
        (
            "another quantile",
            shaped(collection, chunk(), raw(), None, 0.95),
            Indexed::None,
        ),
        (
            "a sparse vector",
            {
                let mut sparse = SparseVectorsConfigBuilder::default();
                sparse.add_named_vector_params("sparse", SparseVectorParamsBuilder::default());
                shaped(collection, chunk(), raw(), None, 0.99).sparse_vectors_config(sparse)
            },
            Indexed::None,
        ),
        (
            "strict mode without exact search",
            shaped(collection, chunk(), raw(), None, 0.99).strict_mode_config(
                StrictModeConfigBuilder::default()
                    .enabled(true)
                    .search_allow_exact(false),
            ),
            Indexed::None,
        ),
        (
            "strict mode one payload index short",
            shaped(collection, chunk(), raw(), None, 0.99).strict_mode_config(
                StrictModeConfigBuilder::default()
                    .enabled(true)
                    .max_payload_index_count(15),
            ),
            Indexed::Unrelated,
        ),
        (
            "two replicas",
            shaped(collection, chunk(), raw(), None, 0.99).replication_factor(2),
            Indexed::None,
        ),
        (
            "a shared owner index",
            shaped(collection, chunk(), raw(), None, 0.99),
            Indexed::Shared,
        ),
        (
            "an owner index without its graph",
            shaped(collection, chunk(), raw(), None, 0.99),
            Indexed::Graphless,
        ),
        (
            "payload indexes in memory",
            shaped(collection, chunk(), raw(), None, 0.99),
            Indexed::InMemory,
        ),
    ]
}

/// The shape every refusal of [`a_collection_of_another_shape_is_never_written`]
/// departs from, made by hand, is the one the index writes into.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn the_shape_the_index_makes_is_written_into() -> TestResult {
    let scratch = Scratch::new();
    let narrow = space("m", EmbeddingDim::D384);
    let index = scratch.index(0);
    index
        .put(fact(id(1)), owner(10), 1, 1, true, &[at(&narrow, 0.0)])
        .await?;
    let collection = scratch.only_collection().await;
    scratch.drop_collection(&collection).await;
    scratch
        .client
        .create_collection(shaped(
            &collection,
            VectorParamsBuilder::new(384, Distance::Cosine).on_disk(true),
            raw(),
            None,
            0.99,
        ))
        .await?;
    index
        .put(fact(id(2)), owner(10), 2, 2, true, &[at(&narrow, 0.0)])
        .await?;
    Ok(())
}

/// A pre-provisioned index makes no collection: a write to a space without
/// one fails and leaves none behind, and one an operator made in the shape
/// the index makes, every shard on the peer the index talks to, is written
/// into and searched.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_pre_provisioned_index_writes_only_into_a_collection_an_operator_made() -> TestResult {
    let scratch = Scratch::new();
    let narrow = space("m", EmbeddingDim::D384);
    // The standalone index names the collection, which is then dropped.
    scratch
        .index(0)
        .put(fact(id(1)), owner(10), 1, 1, true, &[at(&narrow, 0.0)])
        .await?;
    let collection = scratch.only_collection().await;
    scratch.drop_collection(&collection).await;

    let index = scratch.pre_provisioned_index(0);
    let put = index
        .put(fact(id(2)), owner(10), 1, 1, true, &[at(&narrow, 0.0)])
        .await;
    assert!(
        matches!(&put, Err(StorageError::Unavailable(text)) if text.contains("not provisioned")),
        "{put:?}"
    );
    assert_eq!(scratch.collections().await, Vec::<String>::new());

    scratch
        .client
        .create_collection(shaped(
            &collection,
            VectorParamsBuilder::new(384, Distance::Cosine).on_disk(true),
            raw(),
            None,
            0.99,
        ))
        .await?;
    index
        .put(fact(id(2)), owner(10), 1, 1, true, &[at(&narrow, 0.0)])
        .await?;
    let filter = VectorCandidateFilter {
        owners: vec![owner(10)],
        ..VectorCandidateFilter::default()
    };
    let found = index.nearest(&filter, &at(&narrow, 0.0), 1).await?;
    let ids: Vec<Uuid> = found
        .candidates
        .iter()
        .map(|candidate| candidate.memory_id.into_inner())
        .collect();
    assert_eq!(ids, [id(2)]);
    Ok(())
}

/// A standalone server answers each shard of a collection the index made
/// as its own: one active replica, none elsewhere, none moving. That is the
/// placement every write checks before it writes.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_standalone_server_holds_each_shard_alone() -> TestResult {
    let scratch = Scratch::new();
    let narrow = space("m", EmbeddingDim::D384);
    scratch
        .index(0)
        .put(fact(id(1)), owner(10), 1, 1, true, &[at(&narrow, 0.0)])
        .await?;
    let collection = scratch.only_collection().await;
    let cluster = scratch.client.collection_cluster_info(&collection).await?;
    assert!(
        cluster.remote_shards.is_empty()
            && cluster.shard_transfers.is_empty()
            && cluster.resharding_operations.is_empty()
            && cluster.local_shards.len() as u64 == cluster.shard_count
            && cluster
                .local_shards
                .iter()
                .all(|shard| shard.state == qdrant_client::qdrant::ReplicaState::Active as i32),
        "{cluster:?}"
    );
    Ok(())
}

/// A collection under the space's name that this index did not make, or
/// made another way, is refused before anything, a payload index included,
/// is written into it, even by the index that wrote the collection it
/// replaced a moment before.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_collection_of_another_shape_is_never_written() -> TestResult {
    let scratch = Scratch::new();
    let narrow = space("m", EmbeddingDim::D384);
    let index = scratch.index(0);
    index
        .put(fact(id(1)), owner(10), 1, 1, true, &[at(&narrow, 0.0)])
        .await?;
    let collection = scratch.only_collection().await;
    // The index makes its collections with one replica and strict mode off.
    let made = scratch
        .client
        .collection_info(&collection)
        .await?
        .result
        .and_then(|info| info.config)
        .expect("collection config");
    assert_eq!(
        made.params.and_then(|params| params.replication_factor),
        Some(1)
    );
    assert_ne!(
        made.strict_mode_config.and_then(|strict| strict.enabled),
        Some(true)
    );
    for (shape, request, indexed) in other_shapes(&collection) {
        scratch.drop_collection(&collection).await;
        scratch.client.create_collection(request).await?;
        if indexed == Indexed::Unrelated {
            scratch
                .client
                .create_field_index(
                    CreateFieldIndexCollectionBuilder::new(
                        &collection,
                        "unrelated",
                        FieldType::Keyword,
                    )
                    .wait(true),
                )
                .await?;
        } else if indexed != Indexed::None {
            for (field, kind) in ALMOST_EVERY_INDEX {
                let index = indexed_as(&collection, field, kind, indexed);
                scratch.client.create_field_index(index.wait(true)).await?;
            }
        }
        let put = index
            .put(fact(id(2)), owner(10), 2, 2, true, &[at(&narrow, 0.0)])
            .await;
        assert!(
            matches!(put, Err(StorageError::Unavailable(_))),
            "{shape}: {put:?}"
        );
        let delete = index.delete(&[key(id(2), &narrow)], 3).await;
        assert!(
            matches!(delete, Err(StorageError::Unavailable(_))),
            "{shape}"
        );
        let moved = index
            .set_owner(&target(id(1), &narrow, 1), owner(11), 1)
            .await;
        assert!(
            matches!(moved, Err(StorageError::Unavailable(_))),
            "{shape}"
        );
        let info = scratch
            .client
            .collection_info(&collection)
            .await?
            .result
            .expect("collection info");
        let expected = match indexed {
            Indexed::None => 0,
            Indexed::Unrelated => 1,
            Indexed::Shared | Indexed::Graphless | Indexed::InMemory => ALMOST_EVERY_INDEX.len(),
        };
        assert_eq!(
            info.payload_schema.len(),
            expected,
            "{shape}: no index was added"
        );
        assert!(
            !info.payload_schema.contains_key("active_attempt"),
            "{shape}"
        );
        assert_eq!(info.points_count, Some(0), "{shape}: nothing was written");
    }
    Ok(())
}

/// A memory whose cosine is positive but subnormal in `f32` still scores
/// above zero, so it outranks a memory scoring exactly zero whatever their
/// ids, as the reference ranks them.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_subnormal_positive_cosine_outranks_a_zero_one() -> TestResult {
    let scratch = Scratch::new();
    let twin = Twin {
        reference: InMemoryVectorIndex::default(),
        qdrant: scratch.index(0),
    };
    let narrow = space("m", EmbeddingDim::D384);
    let mut faint = vec![0.0; 384];
    faint[0] = 1e-40;
    faint[1] = 1.0;
    let mut orthogonal = vec![0.0; 384];
    orthogonal[1] = 1.0;
    let faint = SpaceVector::new(narrow.clone(), faint)?;
    let orthogonal = SpaceVector::new(narrow.clone(), orthogonal)?;
    twin.put(fact(id(1)), owner(10), 1, true, &[faint]).await;
    twin.put(fact(id(2)), owner(10), 2, true, &[orthogonal])
        .await;
    let filter = filter(&[owner(10)], &[], SupersessionStatus::HeadsOnly);
    let query = headed(&narrow, 1.0);
    let page = twin.qdrant.nearest(&filter, &query, 1).await?;
    assert_eq!(page.candidates.len(), 1);
    assert_eq!(page.candidates[0].memory_id.into_inner(), id(1));
    assert!(page.candidates[0].similarity_score > 0.0, "{page:?}");
    twin.agree(
        &[(filter.clone(), query.clone(), 1), (filter, query, 2)],
        "a subnormal cosine",
    )
    .await;
    Ok(())
}

/// A memory whose cosine is positive only by a term that `f32` sums lose
/// beside two that cancel, as `[1, 1, 1]` against `[1, 1e-9, -1]`, still
/// scores above zero, so it wins a window of one over an orthogonal memory
/// of a larger id, as the reference ranks them, wherever the terms sit.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_positive_cosine_that_f32_sums_cancel_still_outranks_a_zero_one() -> TestResult {
    let scratch = Scratch::new();
    let twin = Twin {
        reference: InMemoryVectorIndex::default(),
        qdrant: scratch.index(0),
    };
    let narrow = space("m", EmbeddingDim::D384);
    let mut ones = vec![0.0; 384];
    ones[..16].fill(1.0);
    let query = SpaceVector::new(narrow.clone(), ones)?;
    // Where the faint term, the positive one and the negative one sit.
    let placements = [
        (1, 0, 2),
        (0, 1, 2),
        (2, 0, 1),
        (0, 4, 8),
        (8, 0, 4),
        (0, 8, 15),
    ];
    let mut searches = Vec::new();
    for (n, &(faint, plus, minus)) in placements.iter().enumerate() {
        let n = n as u128;
        let mut cancelling = vec![0.0; 384];
        cancelling[faint] = 1e-9;
        cancelling[plus] = 1.0;
        cancelling[minus] = -1.0;
        let mut orthogonal = vec![0.0; 384];
        orthogonal[100] = 1.0;
        let (low, high) = (id(10 * n + 1), id(10 * n + 2));
        twin.put(
            fact(low),
            owner(20 + n),
            1,
            true,
            &[SpaceVector::new(narrow.clone(), cancelling)?],
        )
        .await;
        twin.put(
            fact(high),
            owner(20 + n),
            1,
            true,
            &[SpaceVector::new(narrow.clone(), orthogonal)?],
        )
        .await;
        let filter = filter(&[owner(20 + n)], &[], SupersessionStatus::HeadsOnly);
        let page = twin.qdrant.nearest(&filter, &query, 1).await?;
        assert_eq!(
            page.candidates
                .iter()
                .map(|candidate| candidate.memory_id.into_inner())
                .collect::<Vec<_>>(),
            [low],
            "{faint} {plus} {minus}: {page:?}"
        );
        assert!(page.candidates[0].similarity_score > 0.0, "{page:?}");
        searches.push((filter.clone(), query.clone(), 1));
        searches.push((filter, query.clone(), 2));
    }
    twin.agree(&searches, "cancelling terms").await;
    Ok(())
}

/// Memories of many chunks each, which Qdrant may answer fewer groups for
/// than asked while more remain: every one of them ranks at its true score
/// in order, none falls to zero, as the reference ranks them.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn memories_of_many_chunks_rank_whole() -> TestResult {
    const MEMORIES: u32 = 8;
    const CHUNKS: u32 = 128;
    let scratch = Scratch::new();
    let twin = Twin {
        reference: InMemoryVectorIndex::default(),
        qdrant: scratch.index(0),
    };
    let narrow = space("m", EmbeddingDim::D384);
    // Memory `n`'s chunks sit just past angle `n / 10`, all closer to the
    // query than any chunk of the next memory.
    #[allow(clippy::cast_precision_loss)] // Small counts.
    let angle = |memory: u32, chunk: u32| memory as f32 * 0.1 + chunk as f32 * 0.0005;
    for memory in 0..MEMORIES {
        let chunks: Vec<SpaceVector> = (0..CHUNKS)
            .map(|chunk| at(&narrow, angle(memory, chunk)))
            .collect();
        twin.put(
            fact(id(u128::from(memory))),
            owner(10),
            i64::from(memory) + 1,
            true,
            &chunks,
        )
        .await;
    }
    let filter = filter(&[owner(10)], &[], SupersessionStatus::HeadsOnly);
    let query = at(&narrow, 0.0);
    let page = twin.qdrant.nearest(&filter, &query, MEMORIES).await?;
    let ranked: Vec<(Uuid, f32)> = page
        .candidates
        .iter()
        .map(|candidate| (candidate.memory_id.into_inner(), candidate.similarity_score))
        .collect();
    assert_eq!(ranked.len(), MEMORIES as usize, "{ranked:?}");
    for (memory, (entity, score)) in (0..MEMORIES).zip(&ranked) {
        assert_eq!(*entity, id(u128::from(memory)), "{ranked:?}");
        let true_score = angle(memory, 0).cos();
        assert!(
            (score - true_score).abs() < 1e-4 && *score > 0.0,
            "memory {memory} scored {score}, not {true_score}"
        );
    }
    twin.agree(
        &[
            (filter.clone(), query.clone(), MEMORIES),
            (filter.clone(), query.clone(), MEMORIES - 3),
            (filter, query, MEMORIES + 2),
        ],
        "many chunks",
    )
    .await;
    Ok(())
}

/// A memory whose chunk is exactly orthogonal to the query, as `[4, 1, -5]`
/// is to `[1, 1, 1]`, scores exactly zero, as the reference scores it,
/// though the two scaled to unit length in `f32` are not quite orthogonal:
/// an orthogonal memory of a larger id wins a window of one.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn an_exactly_orthogonal_chunk_scores_zero_as_the_reference_scores_it() -> TestResult {
    let scratch = Scratch::new();
    let twin = Twin {
        reference: InMemoryVectorIndex::default(),
        qdrant: scratch.index(0),
    };
    let narrow = space("m", EmbeddingDim::D384);
    let shaped = |head: &[f32]| {
        let mut values = vec![0.0; 384];
        values[..head.len()].copy_from_slice(head);
        SpaceVector::new(narrow.clone(), values)
    };
    let query = shaped(&[1.0, 1.0, 1.0])?;
    twin.put(
        fact(id(1)),
        owner(10),
        1,
        true,
        &[shaped(&[4.0, 1.0, -5.0])?],
    )
    .await;
    twin.put(fact(id(2)), owner(10), 1, true, &[shaped(&[1.0, -1.0])?])
        .await;
    let filter = filter(&[owner(10)], &[], SupersessionStatus::HeadsOnly);
    let page = twin.qdrant.nearest(&filter, &query, 1).await?;
    assert_eq!(
        page.candidates
            .iter()
            .map(|candidate| (candidate.memory_id.into_inner(), candidate.similarity_score))
            .collect::<Vec<_>>(),
        [(id(2), 0.0)],
        "{page:?}"
    );
    twin.agree(
        &[(filter.clone(), query.clone(), 1), (filter, query, 2)],
        "an exact zero",
    )
    .await;
    Ok(())
}

fn memory_of(kind: MemoryKind, entity: Uuid) -> EmbeddableEntityRef {
    EmbeddableEntityRef::Memory {
        kind,
        memory_id: MemoryId::new(entity),
    }
}

/// A put of owner 10's head `entity` at `generation` in `schema_id`.
fn classed_put<'v>(
    entity: EmbeddableEntityRef,
    schema_id: Option<&str>,
    generation: i64,
    vectors: &'v [SpaceVector],
) -> VectorPut<'v> {
    VectorPut {
        schema_id: schema_id.map(|name| SchemaId::new(name.to_owned())),
        entity,
        owner: owner(10),
        version: 1,
        generation,
        is_head: true,
        vectors,
    }
}

/// Owner 10's memories `filter`'s class admits, as `nearest` ranks them.
fn classed_filter(schemas: &[&str], kind: VectorCandidateKind) -> VectorCandidateFilter {
    VectorCandidateFilter {
        owners: vec![owner(10)],
        schema_ids: schemas
            .iter()
            .map(|name| SchemaId::new((*name).to_owned()))
            .collect(),
        kind,
        ..VectorCandidateFilter::default()
    }
}

async fn ranked_ids(
    index: &proxiima_vector_qdrant::QdrantVectorIndex,
    filter: &VectorCandidateFilter,
    query: &SpaceVector,
    window: u32,
) -> Result<(Vec<Uuid>, CandidateBound), StorageError> {
    let page = index.nearest(filter, query, window).await?;
    Ok((
        page.candidates
            .iter()
            .map(|candidate| candidate.memory_id.into_inner())
            .collect(),
        page.bound,
    ))
}

/// What a payload field holds, as a test reads it.
#[derive(Debug, PartialEq, Eq)]
enum Stored {
    Absent,
    Null,
    Text(String),
}

fn stored(
    payload: &std::collections::HashMap<String, qdrant_client::qdrant::Value>,
    field: &str,
) -> Stored {
    match payload.get(field).map(|value| &value.kind) {
        None => Stored::Absent,
        Some(Some(Kind::NullValue(_))) => Stored::Null,
        Some(Some(Kind::StringValue(text))) => Stored::Text(text.clone()),
        Some(other) => panic!("{field} holds {other:?}"),
    }
}

/// The payload of `entity`'s state point and of its chunk points.
async fn raw_points(
    scratch: &Scratch,
    entity: Uuid,
) -> Result<
    Vec<std::collections::HashMap<String, qdrant_client::qdrant::Value>>,
    Box<dyn std::error::Error>,
> {
    let response = scratch
        .client
        .scroll(
            ScrollPointsBuilder::new(scratch.only_collection().await)
                .filter(Filter::must([Condition::matches(
                    "entity_id",
                    entity.to_string(),
                )]))
                .limit(1000)
                .with_payload(true),
        )
        .await?;
    Ok(response
        .result
        .into_iter()
        .map(|point| point.payload)
        .collect())
}

/// `Proxiima.Search.vectorSchemaEligible`: the schemas and the layer a
/// search names narrow the memories Qdrant ranks before the window is read,
/// on the owner route and the exact memory route alike, so memories of a
/// left-out schema nearest the query never take the window's places. A
/// memory whose publication holds no schema, or no layer, passes that
/// field alone. A Goal ranks only where the search asks for Goals, and there
/// it ranks alone.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
#[allow(clippy::too_many_lines)] // One scenario, read top to bottom.
async fn a_class_filter_narrows_the_candidates_before_the_window() -> TestResult {
    let scratch = Scratch::new();
    let narrow = space("m", EmbeddingDim::D384);
    let index = scratch.index(0);
    let turns: Vec<Uuid> = (1..=6).map(id).collect();
    let (note, view, far_note, unschemed, legacy, goal, old_note) =
        (id(10), id(11), id(12), id(13), id(14), id(15), id(16));
    let nearest: Vec<[SpaceVector; 1]> = (0_u16..6)
        .map(|n| [at(&narrow, 0.001 * f32::from(n))])
        .collect();
    let (v_note, v_view, v_far, v_unschemed, v_legacy, v_goal, v_old) = (
        [at(&narrow, 0.3)],
        [at(&narrow, 0.35)],
        [at(&narrow, 0.4)],
        [at(&narrow, 0.5)],
        [at(&narrow, 0.6)],
        [at(&narrow, 0.0)],
        [at(&narrow, 0.2)],
    );
    let mut batch: Vec<VectorPut<'_>> = turns
        .iter()
        .zip(&nearest)
        .map(|(turn, vectors)| classed_put(fact(*turn), Some("core/utterance-v1"), 1, vectors))
        .collect();
    batch.extend([
        classed_put(fact(note), Some("s/note"), 1, &v_note),
        classed_put(
            memory_of(MemoryKind::Perspective, view),
            Some("s/note"),
            1,
            &v_view,
        ),
        classed_put(fact(far_note), Some("s/note"), 1, &v_far),
        // A put that names no schema: its layer is still stored.
        classed_put(fact(unschemed), None, 1, &v_unschemed),
        classed_put(
            memory_of(MemoryKind::Perspective, legacy),
            Some("s/note"),
            1,
            &v_legacy,
        ),
        classed_put(
            EmbeddableEntityRef::Goal(GoalId::new(goal)),
            Some("s/task"),
            1,
            &v_goal,
        ),
        VectorPut {
            is_head: false,
            ..classed_put(fact(old_note), Some("s/note"), 1, &v_old)
        },
    ]);
    index.put_batch(&batch).await?;
    // A key committed before the class fields were stored holds neither,
    // on its state or its chunks.
    scratch
        .client
        .delete_payload(
            DeletePayloadPointsBuilder::new(
                scratch.only_collection().await,
                vec!["memory_kind".to_owned(), "schema_id".to_owned()],
            )
            .points_selector(Filter::must([Condition::matches(
                "entity_id",
                legacy.to_string(),
            )]))
            .wait(true),
        )
        .await?;
    let query = at(&narrow, 0.0);

    // Without a class, the turns nearest the query fill the window.
    let (ids, bound) = ranked_ids(
        &index,
        &classed_filter(&[], VectorCandidateKind::AnyMemory),
        &query,
        3,
    )
    .await?;
    assert_eq!(ids, turns[..3]);
    assert_eq!(bound, CandidateBound::Bounded);
    // Left out, they take none of its places.
    let (ids, bound) = ranked_ids(
        &index,
        &classed_filter(&["s/note"], VectorCandidateKind::AnyMemory),
        &query,
        3,
    )
    .await?;
    assert_eq!(ids, [note, view, far_note]);
    assert_eq!(bound, CandidateBound::Bounded);
    let (ids, _) = ranked_ids(
        &index,
        &classed_filter(&["s/note"], VectorCandidateKind::AnyMemory),
        &query,
        10,
    )
    .await?;
    assert_eq!(ids, [note, view, far_note, unschemed, legacy]);
    // A layer and a schema narrow together; neither unknown field passes
    // the other's known one.
    let fact_notes = classed_filter(&["s/note"], VectorCandidateKind::Memory(MemoryKind::Fact));
    let (ids, bound) = ranked_ids(&index, &fact_notes, &query, 10).await?;
    assert_eq!(ids, [note, far_note, unschemed, legacy]);
    assert_eq!(bound, CandidateBound::Unknown);
    let views = classed_filter(&[], VectorCandidateKind::Memory(MemoryKind::Perspective));
    let (ids, _) = ranked_ids(&index, &views, &query, 10).await?;
    assert_eq!(ids, [view, legacy]);
    let other = classed_filter(
        &["s/other"],
        VectorCandidateKind::Memory(MemoryKind::Abstraction),
    );
    let (ids, _) = ranked_ids(&index, &other, &query, 10).await?;
    assert_eq!(ids, [legacy]);
    // A superseded version ranks only where the search asks for one.
    let superseded = VectorCandidateFilter {
        supersession: SupersessionStatus::IncludeSuperseded,
        ..classed_filter(&["s/note"], VectorCandidateKind::Memory(MemoryKind::Fact))
    };
    let (ids, _) = ranked_ids(&index, &superseded, &query, 2).await?;
    assert_eq!(ids, [old_note, note]);
    // The exact memory route narrows by class as the owner route does.
    let exact = VectorCandidateFilter {
        memories: [turns[0], note, view, goal]
            .into_iter()
            .map(MemoryId::new)
            .collect(),
        schema_ids: vec![SchemaId::new("s/note".to_owned())],
        kind: VectorCandidateKind::Memory(MemoryKind::Fact),
        ..VectorCandidateFilter::default()
    };
    let (ids, _) = ranked_ids(&index, &exact, &query, 10).await?;
    assert_eq!(ids, [note]);
    let exact_goals = VectorCandidateFilter {
        schema_ids: Vec::new(),
        kind: VectorCandidateKind::Goal,
        ..exact
    };
    for goals in [
        exact_goals,
        classed_filter(&["s/task"], VectorCandidateKind::Goal),
    ] {
        let (ids, _) = ranked_ids(&index, &goals, &query, 10).await?;
        assert_eq!(ids, [goal]);
    }
    let other_goals = classed_filter(&["s/note"], VectorCandidateKind::Goal);
    let (ids, _) = ranked_ids(&index, &other_goals, &query, 10).await?;
    assert_eq!(ids, Vec::<Uuid>::new());
    // A zero query scores every memory at zero: the fallback lists the
    // admitted ones by id, largest first, and no other.
    let zero = SpaceVector::new(narrow.clone(), vec![0.0; 384])?;
    let (ids, _) = ranked_ids(&index, &fact_notes, &zero, 10).await?;
    assert_eq!(ids, [legacy, unschemed, far_note, note]);
    // What the index stored: each one's class on its state and chunks, no
    // layer on a Goal.
    for (entity, kind, schema_id) in [
        (note, Some("Fact"), Some("s/note")),
        (view, Some("Perspective"), Some("s/note")),
        (unschemed, Some("Fact"), None),
        (goal, None, Some("s/task")),
    ] {
        let points = raw_points(&scratch, entity).await?;
        assert_eq!(points.len(), 2, "a state and one chunk");
        for payload in points {
            let state = stored(&payload, "kind") == Stored::Text("state".into());
            // A state commit sets a field it names no value for to null; a
            // chunk leaves it out.
            let expected = |value: Option<&str>| match value {
                Some(text) => Stored::Text(text.into()),
                None if state => Stored::Null,
                None => Stored::Absent,
            };
            assert_eq!(stored(&payload, "memory_kind"), expected(kind), "{entity}");
            assert_eq!(
                stored(&payload, "schema_id"),
                expected(schema_id),
                "{entity}"
            );
        }
    }
    Ok(())
}

/// A newer publication replaces or clears both labels. Deleting the publication
/// clears them too.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_newer_publication_replaces_the_class_and_a_delete_clears_it() -> TestResult {
    let scratch = Scratch::new();
    let narrow = space("m", EmbeddingDim::D384);
    let index = scratch.index(0);
    let entity = id(1);
    let vectors = [at(&narrow, 0.0)];
    let query = at(&narrow, 0.0);
    let found = |schemas: &'static [&'static str]| {
        let index = &index;
        let query = &query;
        async move {
            ranked_ids(
                index,
                &classed_filter(schemas, VectorCandidateKind::AnyMemory),
                query,
                10,
            )
            .await
            .map(|(ids, _)| ids)
        }
    };
    let state_schema = || async {
        let points = raw_points(&scratch, entity).await?;
        let schemas: Vec<Option<String>> = points
            .iter()
            .filter(|payload| {
                matches!(
                    payload.get("kind").and_then(|value| value.kind.as_ref()),
                    Some(Kind::StringValue(kind)) if kind == "state"
                )
            })
            .map(|payload| match stored(payload, "schema_id") {
                Stored::Text(text) => Some(text),
                Stored::Null | Stored::Absent => None,
            })
            .collect();
        Ok::<_, Box<dyn std::error::Error>>(schemas)
    };

    index
        .put_batch(&[classed_put(fact(entity), Some("s/a"), 1, &vectors)])
        .await?;
    assert_eq!(found(&["s/a"]).await?, [entity]);
    assert_eq!(found(&["s/b"]).await?, Vec::<Uuid>::new());
    // The convenience put names no schema: the state drops the older one,
    // and the key passes any schema filter until it is classed again.
    index
        .put(fact(entity), owner(10), 2, 2, true, &vectors)
        .await?;
    assert_eq!(state_schema().await?, [None]);
    assert_eq!(found(&["s/b"]).await?, [entity]);
    index
        .put_batch(&[classed_put(fact(entity), Some("s/b"), 3, &vectors)])
        .await?;
    assert_eq!(state_schema().await?, [Some("s/b".to_owned())]);
    assert_eq!(found(&["s/b"]).await?, [entity]);
    assert_eq!(found(&["s/a"]).await?, Vec::<Uuid>::new());
    index.delete(&[key(entity, &narrow)], 3).await?;
    assert_eq!(state_schema().await?, [None]);
    assert_eq!(found(&["s/b"]).await?, Vec::<Uuid>::new());
    Ok(())
}

/// Reads leave legacy collections unchanged. The next write installs both missing
/// payload indexes.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_collection_made_before_the_class_indexes_gets_them_on_its_next_write() -> TestResult {
    let scratch = Scratch::new();
    let narrow = space("m", EmbeddingDim::D384);
    let index = scratch.index(0);
    let vectors = [at(&narrow, 0.0)];
    index
        .put_batch(&[classed_put(fact(id(1)), Some("s/a"), 1, &vectors)])
        .await?;
    let collection = scratch.only_collection().await;
    for field in ["schema_id", "memory_kind"] {
        scratch
            .client
            .delete_field_index(
                DeleteFieldIndexCollectionBuilder::new(&collection, field).wait(true),
            )
            .await?;
    }
    let indexes = || async {
        let info = scratch
            .client
            .collection_info(&collection)
            .await?
            .result
            .expect("collection info");
        let mut class: Vec<(String, i32)> = info
            .payload_schema
            .into_iter()
            .filter(|(field, _)| field == "schema_id" || field == "memory_kind")
            .map(|(field, info)| (field, info.data_type))
            .collect();
        class.sort();
        Ok::<_, Box<dyn std::error::Error>>(class)
    };
    assert_eq!(indexes().await?, []);
    // A search reads the collection without changing it.
    let filter = classed_filter(&["s/a"], VectorCandidateKind::Memory(MemoryKind::Fact));
    let (ids, _) = ranked_ids(&index, &filter, &at(&narrow, 0.0), 10).await?;
    assert_eq!(ids, [id(1)]);
    assert_eq!(indexes().await?, []);
    index
        .put_batch(&[classed_put(fact(id(2)), Some("s/b"), 2, &vectors)])
        .await?;
    let keyword = PayloadSchemaType::Keyword as i32;
    assert_eq!(
        indexes().await?,
        [
            ("memory_kind".to_owned(), keyword),
            ("schema_id".to_owned(), keyword)
        ]
    );
    let (ids, _) = ranked_ids(&index, &filter, &at(&narrow, 0.0), 10).await?;
    assert_eq!(ids, [id(1)]);
    Ok(())
}
