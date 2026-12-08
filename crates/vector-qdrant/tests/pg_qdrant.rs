//! A PostgreSQL store whose chunk vectors live in Qdrant, end to end: the
//! store's own database holds no vector, and search, supersession, owner
//! moves, owner erase and the sweep reach Qdrant through the port.

mod common;

use std::sync::Arc;

use common::Scratch;
use proxiima_core::owner_inverse::{
    EraseAuthorization, OwnerEraseOutcome, OwnerEraseTarget, OwnerSurfaces,
};
use proxiima_core::storage_ports::{
    MemoryReadPort, OwnerInversePort, VectorIndex, VectorKey, VectorMetadataTarget,
};
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::query::{
    EntityKind, MemorySearchRequest, MemorySearchScope, SearchMode, SearchOrder,
    SupersessionStatus, TagMatch,
};
use proxiima_core::{
    EmbeddingDim, EmbeddingSpace, MemoryId, OwnerId, SpaceVector, StorageError, UserId,
};
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::{TestNote, create_embedding_of, fresh_pg_host_index};
use sqlx::PgPool;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const MODEL: &str = "memory-index";

fn space() -> EmbeddingSpace {
    EmbeddingSpace::new(MODEL, EmbeddingDim::D384)
}

/// A vector whose cosine with [`vector`]`(1.0)` is `score`.
fn vector(score: f32) -> SpaceVector {
    let mut values = vec![0.0; EmbeddingDim::D384.width()];
    values[0] = score;
    values[1] = (1.0 - score * score).sqrt();
    SpaceVector::new(space(), values).unwrap()
}

fn key(entity: MemoryId) -> VectorKey {
    VectorKey {
        entity_id: entity.into_inner(),
        space: space(),
    }
}

fn search(
    owner: OwnerId,
    mode: SearchMode,
    supersession: SupersessionStatus,
) -> MemorySearchRequest {
    MemorySearchRequest {
        skip: 0,
        scope: MemorySearchScope::Owner(owner),
        read_owners: vec![owner],
        query: Some("lighthouse".into()),
        mode,
        supersession,
        limit: 10,
        kind: Some(EntityKind::Fact),
        schema_id: None,
        exclude_schema_ids: Vec::new(),
        tags: vec!["wanted".into()],
        tag_match: TagMatch::All,
        since: None,
        until: None,
        order: SearchOrder::Relevance,
        min_score: None,
        semantic_weight: None,
        after: None,
        semantic: Some(vector(1.0)),
        route_revisions: Vec::new(),
    }
}

async fn found(
    pg: &PgStorage,
    owner: OwnerId,
    mode: SearchMode,
    supersession: SupersessionStatus,
) -> Result<Vec<MemoryId>, Box<dyn std::error::Error>> {
    let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
    let page = pg
        .search_memories(
            Some(&owner_scope_for_tests(&[owner])),
            &search(owner, mode, supersession),
            registry.search_projections(),
        )
        .await?;
    Ok(page.results.into_iter().map(|hit| hit.memory_id).collect())
}

async fn embed(pg: &PgStorage, owner: OwnerId, memory: MemoryId, score: f32) -> TestResult {
    create_embedding_of(
        pg,
        owner,
        memory,
        MODEL,
        vec![vector(score).values().to_vec()],
    )
    .await?;
    Ok(())
}

/// The keys and owners the index holds, in key order.
async fn held(
    index: &dyn VectorIndex,
) -> Result<Vec<(MemoryId, OwnerId, bool)>, Box<dyn std::error::Error>> {
    Ok(index
        .entries(None, 1000)
        .await?
        .entries
        .into_iter()
        .map(|entry| {
            (
                MemoryId::new(entry.key.entity_id),
                entry.owner,
                entry.is_head,
            )
        })
        .collect())
}

/// The store's own database holds no vector: the host-index schema has no
/// `embeddings` table, or an empty one.
async fn local_vectors(pool: &PgPool) -> Result<i64, sqlx::Error> {
    let table: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('proxiima_core.embeddings')::text")
            .fetch_one(pool)
            .await?;
    match table {
        None => Ok(0),
        Some(_) => {
            sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embeddings")
                .fetch_one(pool)
                .await
        }
    }
}

#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
#[allow(clippy::too_many_lines)] // One store's life, read top to bottom.
async fn a_store_keeps_its_vectors_in_qdrant() -> TestResult {
    let scratch = Scratch::new();
    let index = Arc::new(scratch.index(0));
    let (pg, _database) = fresh_pg_host_index("qdrant_end_to_end", index.clone()).await;
    let pool = pg.pool_for_tests().clone();
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    let other = OwnerId::from(UserId::new(Uuid::now_v7()));

    // Facts embedded through the store land in Qdrant only.
    let near = TestNote::new("Lighthouse", "The lighthouse keeper's log")
        .tags(&["wanted"])
        .create(&pg, owner)
        .await?;
    let far = TestNote::new("Harbour", "Tides at the harbour")
        .tags(&["wanted"])
        .create(&pg, owner)
        .await?;
    let foreign = TestNote::new("Lighthouse", "Someone else's lighthouse")
        .tags(&["wanted"])
        .create(&pg, other)
        .await?;
    embed(&pg, owner, near.memory_id, 0.95).await?;
    embed(&pg, owner, far.memory_id, 0.3).await?;
    embed(&pg, other, foreign.memory_id, 1.0).await?;
    assert_eq!(local_vectors(&pool).await?, 0, "no pgvector row");
    assert_eq!(held(index.as_ref()).await?.len(), 3);

    // Semantic and hybrid search rank through Qdrant and stay in the owner.
    assert_eq!(
        found(
            &pg,
            owner,
            SearchMode::Semantic,
            SupersessionStatus::HeadsOnly
        )
        .await?,
        [near.memory_id, far.memory_id]
    );
    assert_eq!(
        found(
            &pg,
            owner,
            SearchMode::Hybrid,
            SupersessionStatus::HeadsOnly
        )
        .await?[0],
        near.memory_id
    );

    // A newer version supersedes `near`: heads-only search sees the head,
    // superseded search still the nearer old version.
    let successor = TestNote::new("Lighthouse", "The lighthouse, rebuilt")
        .handle(near.handle)
        .tags(&["wanted"])
        .create(&pg, owner)
        .await?;
    embed(&pg, owner, successor.memory_id, 0.5).await?;
    assert!(pg.drain_vector_index_debt(100).await? >= 1);
    let heads = found(
        &pg,
        owner,
        SearchMode::Semantic,
        SupersessionStatus::HeadsOnly,
    )
    .await?;
    assert_eq!(heads, [successor.memory_id, far.memory_id]);
    let all = found(
        &pg,
        owner,
        SearchMode::Semantic,
        SupersessionStatus::IncludeSuperseded,
    )
    .await?;
    assert_eq!(all, [near.memory_id, successor.memory_id, far.memory_id]);
    assert!(
        held(index.as_ref())
            .await?
            .contains(&(near.memory_id, owner, false)),
        "the superseded version is no head in Qdrant"
    );

    // An owner move is durable debt the drain pays to Qdrant.
    sqlx::query("UPDATE proxiima_core.embedding_heads SET owner_id = $2 WHERE entity_id = $1")
        .bind(far.memory_id.into_inner())
        .bind(other.into_inner())
        .execute(&pool)
        .await?;
    assert_eq!(pg.drain_vector_index_debt(100).await?, 1);
    let moved = held(index.as_ref())
        .await?
        .into_iter()
        .find(|(memory, _, _)| *memory == far.memory_id)
        .map(|(_, owner, _)| owner);
    assert_eq!(moved, Some(other));
    assert_eq!(pg.drain_vector_index_debt(100).await?, 0);

    // The sweep repairs drift against the heads: a stray entry goes, a
    // flipped head flag is restored.
    let generation = index
        .entries(None, 1000)
        .await?
        .entries
        .into_iter()
        .find(|entry| entry.key.entity_id == foreign.memory_id.into_inner())
        .map(|entry| entry.generation)
        .expect("the head's entry");
    index
        .set_head(
            &[VectorMetadataTarget {
                key: key(foreign.memory_id),
                generation,
            }],
            false,
            1,
        )
        .await?;
    let stray = MemoryId::new(Uuid::now_v7());
    index
        .put(
            proxiima_core::EmbeddableEntityRef::Memory {
                kind: proxiima_core::MemoryKind::Fact,
                memory_id: stray,
            },
            owner,
            1,
            1,
            true,
            &[vector(1.0)],
        )
        .await?;
    let mut after = None;
    let (mut deleted, mut repaired) = (0, 0);
    loop {
        let slice = pg.sweep_vector_index_slice(after.as_ref(), 1).await?;
        deleted += slice.entries_deleted;
        repaired += slice.metadata_repaired;
        after = slice.next;
        if after.is_none() {
            break;
        }
    }
    assert_eq!((deleted, repaired), (1, 1));
    let entries = held(index.as_ref()).await?;
    assert!(!entries.iter().any(|(memory, _, _)| *memory == stray));
    assert!(entries.contains(&(foreign.memory_id, other, true)));
    assert_eq!(scratch.chunk_points(stray.into_inner()).await, 0);

    // A hard owner erase takes every entry of the owner out of Qdrant
    // before it commits.
    let auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
        user_id: user,
        drop_event_id: "qdrant-end-to-end".into(),
    });
    let surfaces = OwnerSurfaces::for_registry(
        &proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests(),
    );
    let outcome = pg.erase_personal_owner(&auth, user, &surfaces).await?;
    assert!(
        matches!(outcome, OwnerEraseOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let remaining: Vec<MemoryId> = held(index.as_ref())
        .await?
        .into_iter()
        .map(|(memory, _, _)| memory)
        .collect();
    assert!(
        remaining.contains(&foreign.memory_id),
        "another owner's entry stays"
    );
    for erased in [near.memory_id, successor.memory_id] {
        assert!(!remaining.contains(&erased));
        assert_eq!(scratch.chunk_points(erased.into_inner()).await, 0);
    }
    assert_eq!(local_vectors(&pool).await?, 0);
    Ok(())
}

/// The store's committed heads of `memory`: its vector generation per space.
async fn head_generations(pool: &PgPool, memory: MemoryId) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT vector_generation FROM proxiima_core.embedding_heads WHERE entity_id = $1",
    )
    .bind(memory.into_inner())
    .fetch_all(pool)
    .await
}

/// Losing a space's collection loses its fences and vectors together: a
/// search finds nothing, the sweep finds every head without an entry and
/// drops it for embedding again, and the next write makes the collection
/// anew.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_lost_collection_is_swept_and_embedded_again() -> TestResult {
    let scratch = Scratch::new();
    let index = Arc::new(scratch.index(0));
    let (pg, _database) = fresh_pg_host_index("qdrant_lost_collection", index.clone()).await;
    let pool = pg.pool_for_tests().clone();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let near = TestNote::new("Lighthouse", "The lighthouse keeper's log")
        .tags(&["wanted"])
        .create(&pg, owner)
        .await?;
    let far = TestNote::new("Harbour", "Tides at the harbour")
        .tags(&["wanted"])
        .create(&pg, owner)
        .await?;
    embed(&pg, owner, near.memory_id, 0.95).await?;
    embed(&pg, owner, far.memory_id, 0.3).await?;
    assert_eq!(held(index.as_ref()).await?.len(), 2);

    scratch
        .drop_collection(&scratch.only_collection().await)
        .await;
    let semantic = || {
        found(
            &pg,
            owner,
            SearchMode::Semantic,
            SupersessionStatus::HeadsOnly,
        )
    };
    assert!(semantic().await?.is_empty());
    assert!(held(index.as_ref()).await?.is_empty());

    let mut after = None;
    let mut heads_deleted = 0;
    loop {
        let slice = pg.sweep_vector_index_slice(after.as_ref(), 1).await?;
        heads_deleted += slice.heads_deleted;
        after = slice.next;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(heads_deleted, 2);
    for memory in [near.memory_id, far.memory_id] {
        assert!(head_generations(&pool, memory).await?.is_empty());
    }

    embed(&pg, owner, near.memory_id, 0.95).await?;
    embed(&pg, owner, far.memory_id, 0.3).await?;
    assert_eq!(semantic().await?, [near.memory_id, far.memory_id]);
    assert_eq!(held(index.as_ref()).await?.len(), 2);
    assert_eq!(scratch.collections().await.len(), 1);
    Ok(())
}

/// A publication that lost a chunk behind the index is never listed as
/// held: the sweep finds its head without an entry and drops it for
/// embedding again, and the next embedding ranks the memory once more.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn a_publication_short_of_a_chunk_is_swept_and_embedded_again() -> TestResult {
    use qdrant_client::qdrant::{Condition, DeletePointsBuilder, Filter, ScrollPointsBuilder};

    let scratch = Scratch::new();
    let index = Arc::new(scratch.index(0));
    let (pg, _database) = fresh_pg_host_index("qdrant_short_publication", index.clone()).await;
    let pool = pg.pool_for_tests().clone();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let note = TestNote::new("Lighthouse", "The lighthouse keeper's log")
        .tags(&["wanted"])
        .create(&pg, owner)
        .await?;
    let chunks = || {
        vec![
            vector(0.95).values().to_vec(),
            vector(0.3).values().to_vec(),
        ]
    };
    create_embedding_of(&pg, owner, note.memory_id, MODEL, chunks()).await?;
    let semantic = || {
        found(
            &pg,
            owner,
            SearchMode::Semantic,
            SupersessionStatus::HeadsOnly,
        )
    };
    assert_eq!(semantic().await?, [note.memory_id]);

    let collection = scratch.only_collection().await;
    let chunk = scratch
        .client
        .scroll(
            ScrollPointsBuilder::new(&collection)
                .filter(Filter::must([
                    Condition::matches("kind", "chunk".to_owned()),
                    Condition::matches("entity_id", note.memory_id.into_inner().to_string()),
                ]))
                .limit(1),
        )
        .await?
        .result
        .remove(0);
    scratch
        .client
        .delete_points(
            DeletePointsBuilder::new(&collection)
                .points(vec![chunk.id.ok_or("a chunk without its id")?])
                .wait(true),
        )
        .await?;
    assert!(held(index.as_ref()).await?.is_empty());

    let mut after = None;
    let mut heads_deleted = 0;
    loop {
        let slice = pg.sweep_vector_index_slice(after.as_ref(), 1).await?;
        heads_deleted += slice.heads_deleted;
        after = slice.next;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(heads_deleted, 1);
    assert!(head_generations(&pool, note.memory_id).await?.is_empty());

    create_embedding_of(&pg, owner, note.memory_id, MODEL, chunks()).await?;
    assert_eq!(semantic().await?, [note.memory_id]);
    assert_eq!(held(index.as_ref()).await?.len(), 1);
    Ok(())
}

/// An embedding too large for one Qdrant request is refused before the
/// store stages any debt for it, so the publication that landed before
/// stays whole: its head, its entry and its rank.
#[tokio::test]
#[ignore = "needs the Qdrant lane: set PROXIIMA_TEST_QDRANT_URL"]
async fn an_oversized_embedding_never_touches_the_landed_one() -> TestResult {
    let scratch = Scratch::new();
    let index = Arc::new(scratch.index(0));
    let (pg, _database) = fresh_pg_host_index("qdrant_oversized", index.clone()).await;
    let pool = pg.pool_for_tests().clone();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let near = TestNote::new("Lighthouse", "The lighthouse keeper's log")
        .tags(&["wanted"])
        .create(&pg, owner)
        .await?;
    embed(&pg, owner, near.memory_id, 0.95).await?;
    let generations = head_generations(&pool, near.memory_id).await?;
    let entries = index.entries(None, 1000).await?;
    let debt = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM proxiima_core.vector_index_debt")
            .fetch_one(&pool)
            .await
    };
    let debt_before = debt().await?;

    // One chunk past what one request carries at width 384.
    let oversized = vec![vector(0.5).values().to_vec(); 5_462];
    let refused = create_embedding_of(&pg, owner, near.memory_id, MODEL, oversized).await;
    assert!(
        matches!(refused, Err(StorageError::ConstraintViolation(_))),
        "{refused:?}"
    );
    assert_eq!(debt().await?, debt_before, "no debt was staged");
    assert_eq!(head_generations(&pool, near.memory_id).await?, generations);
    assert_eq!(index.entries(None, 1000).await?, entries);
    assert_eq!(scratch.chunk_points(near.memory_id.into_inner()).await, 1);
    assert_eq!(pg.drain_vector_index_debt(100).await?, 0);
    assert_eq!(
        found(
            &pg,
            owner,
            SearchMode::Semantic,
            SupersessionStatus::HeadsOnly
        )
        .await?,
        [near.memory_id]
    );
    Ok(())
}
