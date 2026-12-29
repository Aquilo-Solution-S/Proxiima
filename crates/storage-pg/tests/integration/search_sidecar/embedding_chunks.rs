use super::*;
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::query::{SearchCursor, SearchTimeBasis};
use proxiima_core::{EmbeddingDim, EmbeddingSpace, SpaceVector};
use proxiima_storage_pg::begin_owner_transaction;
use proxiima_storage_pg::test_fixtures::{create_user, fresh_pg};
use proxiima_storage_pg::vector_index::EXACT_SCAN_RATIO_FOR_TESTS;
use proxiima_storage_pg::verbs::query::set_hnsw_search_sql_for_tests;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn chunk_vector(dim: EmbeddingDim, x: f32, y: f32) -> pgvector::Vector {
    let mut values = vec![0.0; dim.width()];
    values[0] = x;
    values[1] = y;
    pgvector::Vector::from(values)
}

fn chunk_query(dim: EmbeddingDim) -> SpaceVector {
    let mut values = vec![0.0; dim.width()];
    values[0] = 1.0;
    SpaceVector::new(EmbeddingSpace::new("test-embed", dim), values).expect("matching query width")
}

async fn seed_chunks(
    pg: &PgStorage,
    owner: OwnerId,
    t: Uuid,
    vectors: &[pgvector::Vector],
) -> Result<(), proxiima_core::StorageError> {
    let chunks = vectors.iter().map(pgvector::Vector::to_vec).collect();
    create_embedding_of(pg, owner, MemoryId::new(t), "test-embed", chunks).await?;
    Ok(())
}

/// The last chunk alone crosses the score floor. Wide lanes use halfvec
/// candidates but must report the original vector's cosine, not its rounding.
#[tokio::test]
async fn last_chunk_matches_semantic_and_hybrid_with_full_precision_score() -> TestResult {
    let (pg, _guard) = fresh_pg("last_embedding_chunk").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let target = seed_note(&pg, owner, "Long document", "Unrelated vocabulary").await?;
    let other = seed_note(
        &pg,
        owner,
        "Other document",
        "Another unrelated observation",
    )
    .await?;
    let zero = seed_note(&pg, owner, "Zero vector", "No defined cosine").await?;
    let projection = note_projection();
    for dim in [
        EmbeddingDim::D1024,
        EmbeddingDim::D2048,
        EmbeddingDim::D3072,
    ] {
        seed_chunks(
            &pg,
            owner,
            target,
            &[
                chunk_vector(dim, 0.0, 1.0),
                chunk_vector(dim, 0.6, 0.8),
                chunk_vector(dim, 0.8, 0.6),
            ],
        )
        .await?;
        seed_chunks(
            &pg,
            owner,
            other,
            &[chunk_vector(dim, 0.6, 0.8), chunk_vector(dim, 0.0, 0.0)],
        )
        .await?;
        seed_chunks(&pg, owner, zero, &[chunk_vector(dim, 0.0, 0.0)]).await?;
        for mode in [SearchMode::Semantic, SearchMode::Hybrid] {
            let mut req = search_req(owner, "absent-query-phrase");
            req.mode = mode;
            req.semantic = Some(chunk_query(dim));
            req.semantic_weight = Some(0.75);
            req.min_score = Some(0.75);
            let page = pg
                .search_memories(
                    Some(&owner_scope_for_tests(&[owner])),
                    &req,
                    std::slice::from_ref(&projection),
                )
                .await?;
            assert_eq!(page.results.len(), 1, "{dim:?} {mode:?}: {page:?}");
            let hit = &page.results[0];
            assert_eq!(hit.memory_id.into_inner(), target);
            assert!(
                (hit.similarity_score - 0.8).abs() < 0.000_001,
                "{dim:?}: {hit:?}"
            );
            let expected_score = if mode == SearchMode::Semantic {
                0.8
            } else {
                0.75 / 21.0
            };
            assert!((hit.score - expected_score).abs() < 0.000_001, "{hit:?}");
            assert!(!page.has_more);
        }
    }
    Ok(())
}

/// The 130 nearest chunks are of one memory, more than are asked for. Distinct
/// results and a second page must survive.
#[tokio::test]
async fn chunk_clusters_do_not_spend_distinct_memory_limit_or_cursor() -> TestResult {
    let (pg, _guard) = fresh_pg("clustered_embedding_chunks").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let dim = EmbeddingDim::D1024;
    let first = seed_note(&pg, owner, "Dominant", "Many embedding fragments").await?;
    seed_chunks(&pg, owner, first, &vec![chunk_vector(dim, 1.0, 0.0); 130]).await?;
    let mut expected = vec![first];
    for (title, x, y) in [
        ("Second", 0.8, 0.6),
        ("Third", 0.6, 0.8),
        ("Fourth", 0.0, 1.0),
    ] {
        let t = seed_note(&pg, owner, title, "Independent memory").await?;
        seed_chunks(&pg, owner, t, &[chunk_vector(dim, x, y)]).await?;
        expected.push(t);
    }
    let projection = note_projection();
    for mode in [SearchMode::Semantic, SearchMode::Hybrid] {
        let mut req = search_req(owner, "absent-query-phrase");
        req.mode = mode;
        req.limit = 2;
        req.semantic = Some(chunk_query(dim));
        let first_page = pg
            .search_memories(
                Some(&owner_scope_for_tests(&[owner])),
                &req,
                std::slice::from_ref(&projection),
            )
            .await?;
        assert_eq!(
            first_page
                .results
                .iter()
                .map(|hit| hit.memory_id.into_inner())
                .collect::<Vec<_>>(),
            expected[..2]
        );
        assert!(first_page.has_more);
        let last = first_page.results.last().expect("full first page");
        req.after = Some(SearchCursor::Relevance {
            time_basis: req.time_basis,
            score_bits: last.score.to_bits(),
            memory_id: last.memory_id,
            seen: 2,
        });
        let second_page = pg
            .search_memories(
                Some(&owner_scope_for_tests(&[owner])),
                &req,
                std::slice::from_ref(&projection),
            )
            .await?;
        assert_eq!(
            second_page
                .results
                .iter()
                .map(|hit| hit.memory_id.into_inner())
                .collect::<Vec<_>>(),
            expected[2..]
        );
        assert!(!second_page.has_more);
    }
    Ok(())
}

/// A thousand chunks of one memory, all nearer than any other memory's, do
/// not hide the next memory: the exact scan ranks memories, not chunks.
#[tokio::test]
async fn a_thousand_near_chunks_of_one_memory_do_not_hide_the_next() -> TestResult {
    let (pg, _guard) = fresh_pg("embedding_chunk_cap").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let dim = EmbeddingDim::D1024;
    let first = seed_note(&pg, owner, "Dominant", "One thousand matching fragments").await?;
    seed_chunks(&pg, owner, first, &vec![chunk_vector(dim, 1.0, 0.0); 1_000]).await?;
    let beyond = seed_note(&pg, owner, "Beyond cap", "More distant memory").await?;
    seed_chunks(&pg, owner, beyond, &[chunk_vector(dim, 0.8, 0.6)]).await?;
    let mut req = search_req(owner, "absent-query-phrase");
    req.mode = SearchMode::Semantic;
    req.limit = 2;
    req.semantic = Some(chunk_query(dim));
    let page = pg
        .search_memories(
            Some(&owner_scope_for_tests(&[owner])),
            &req,
            &[note_projection()],
        )
        .await?;
    assert_eq!(
        page.results
            .iter()
            .map(|hit| hit.memory_id.into_inner())
            .collect::<Vec<_>>(),
        [first, beyond]
    );
    assert!(!page.has_more);
    assert_eq!(
        page.candidate_bound,
        proxiima_core::storage_ports::CandidateBound::Unknown,
        "a short nonempty page claims no exhaustion"
    );
    Ok(())
}

/// A unit vector `degrees` from the query, so its cosine score is `cos θ`.
fn angle_vector(dim: EmbeddingDim, degrees: f32) -> pgvector::Vector {
    let radians = degrees.to_radians();
    chunk_vector(dim, radians.cos(), radians.sin())
}

/// What one memory should score: its best chunk at its head embedding
/// version, and whether `heads_only` admits it.
struct Expected {
    t: Uuid,
    degrees: f32,
    head: bool,
}

impl Expected {
    fn score(&self) -> f64 {
        let radians = self.degrees.to_radians();
        let (x, y) = (f64::from(radians.cos()), f64::from(radians.sin()));
        x / x.hypot(y)
    }
}

/// The exact ranking: best score first, ties by id descending.
fn exact_ranking(expected: &[Expected], heads_only: bool, target: usize) -> Vec<(Uuid, f64)> {
    let mut ranked: Vec<_> = expected
        .iter()
        .filter(|memory| memory.head || !heads_only)
        .map(|memory| (memory.t, memory.score()))
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
    ranked.truncate(target);
    ranked
}

/// Both ways the candidate function finds the owners' nearest memories, the
/// index walk and the exact scan, return the exact ranking over single-chunk,
/// multi-chunk, superseded and re-embedded memories and another owner's. A
/// walk the index starves falls back to the exact scan, and an owner with no
/// more chunks than the target is scored in one exact pass, without the index.
/// Chunks in another width do not count toward the lane's size.
#[tokio::test]
async fn candidate_paths_return_the_exact_ranking() -> TestResult {
    let (pg, _guard) = fresh_pg("vector_candidate_ranking").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let other = OwnerId::from(UserId::new(Uuid::now_v7()));
    let dim = EmbeddingDim::D1024;
    let mut expected = Vec::new();
    // A walk for `t` memories visits about t·N/n of the lane's N chunks, so
    // the rule walks for one and two memories once the owner holds more than
    // twice the ratio's worth.
    let singles = u16::try_from(2 * EXACT_SCAN_RATIO_FOR_TESTS + 40)?;
    for step in 0..singles {
        // The first apart from the rest, for the index to rank it.
        let apart = if step == 0 { 0.0 } else { 0.6 };
        let degrees = 3.05 + apart + 0.2 * f32::from(step);
        let t = seed_note(&pg, owner, &format!("Single {step}"), "One chunk").await?;
        seed_chunks(&pg, owner, t, &[angle_vector(dim, degrees)]).await?;
        expected.push(Expected {
            t,
            degrees,
            head: true,
        });
    }
    for title in ["Tie one", "Tie two"] {
        let t = seed_note(&pg, owner, title, "Same direction").await?;
        seed_chunks(&pg, owner, t, &[angle_vector(dim, 31.0)]).await?;
        expected.push(Expected {
            t,
            degrees: 31.0,
            head: true,
        });
    }
    // Its two nearest chunks come before any other memory's, so a walk for two
    // memories has to go on after two chunks.
    let chunked = seed_note(&pg, owner, "Chunked", "Four chunks").await?;
    let chunks = [80.0, 2.5, 2.2, 50.0].map(|degrees| angle_vector(dim, degrees));
    seed_chunks(&pg, owner, chunked, &chunks).await?;
    expected.push(Expected {
        t: chunked,
        degrees: 2.2,
        head: true,
    });
    let old = TestNote::new("Revised", "First wording")
        .create(&pg, owner)
        .await?;
    let old_t = old.memory_id.into_inner();
    seed_chunks(&pg, owner, old_t, &[angle_vector(dim, 1.5)]).await?;
    expected.push(Expected {
        t: old_t,
        degrees: 1.5,
        head: false,
    });
    let new = TestNote::new("Revised", "Second wording")
        .handle(old.handle)
        .create(&pg, owner)
        .await?;
    let new_t = new.memory_id.into_inner();
    seed_chunks(&pg, owner, new_t, &[angle_vector(dim, 70.3)]).await?;
    expected.push(Expected {
        t: new_t,
        degrees: 70.3,
        head: true,
    });
    let reembedded = seed_note(&pg, owner, "Re-embedded", "Two versions").await?;
    seed_chunks(&pg, owner, reembedded, &[angle_vector(dim, 0.5)]).await?;
    seed_chunks(&pg, owner, reembedded, &[angle_vector(dim, 74.2)]).await?;
    // An earlier server left the vectors of the first version in place.
    sqlx::query(
        "INSERT INTO proxiima_core.embeddings
             (entity_id, model_id, embedding_version, owner_id, dim, chunk_ordinal, vec)
         VALUES ($1, 'test-embed', 1, $2, 1024, 0, $3)",
    )
    .bind(reembedded)
    .bind(owner.into_inner())
    .bind(angle_vector(dim, 0.5))
    .execute(pg.pool_for_tests())
    .await?;
    expected.push(Expected {
        t: reembedded,
        degrees: 74.2,
        head: true,
    });
    let theirs = seed_note(&pg, other, "Theirs", "Nearest of all").await?;
    seed_chunks(&pg, other, theirs, &[angle_vector(dim, 0.0)]).await?;
    let owner_chunks: i64 =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embeddings WHERE owner_id = $1")
            .bind(owner.into_inner())
            .fetch_one(pg.pool_for_tests())
            .await?;
    // Enough chunks in another width that, counted into this lane's size, the
    // owner's chunks would fit the exact budget for one memory; the walks
    // below show they are not counted.
    let narrow = EmbeddingDim::D384;
    let narrow_t = seed_note(&pg, other, "Narrow", "Another width").await?;
    let count =
        usize::try_from(owner_chunks * owner_chunks / i64::from(EXACT_SCAN_RATIO_FOR_TESTS))?;
    seed_chunks(
        &pg,
        other,
        narrow_t,
        &vec![chunk_vector(narrow, 1.0, 0.0); count],
    )
    .await?;
    sqlx::query("ANALYZE proxiima_core.embeddings")
        .execute(pg.pool_for_tests())
        .await?;

    let runtime = pg.clone_pool_for_backend();
    let scope = owner_scope_for_tests(&[owner]);
    // Nearest first: their chunk, a stale embedding version, a superseded
    // version, then the multi-chunk memory's best chunk; a walk for one
    // memory must pass over the first three. The nearest are more than half a
    // degree apart, because on two axes the index's half precision rounds a
    // smaller difference near the query away. An `ef_search` of 1 without
    // iterative scan lets the index return one chunk at most, so two memories
    // come only from the exact scan.
    for (target, starved) in [
        (1_usize, false),
        (2, false),
        (2, true),
        (3, false),
        (40, false),
        (1_000, false),
    ] {
        for heads_only in [true, false] {
            let mut tx = begin_owner_transaction(&runtime, &scope).await?;
            sqlx::raw_sql(set_hnsw_search_sql_for_tests(&PgTuning::default()))
                .execute(tx.as_mut())
                .await?;
            // A table this small sorts faster than the index walks it, and
            // the walk is what this test needs to see.
            sqlx::raw_sql("SET LOCAL enable_sort = off")
                .execute(tx.as_mut())
                .await?;
            if starved {
                sqlx::raw_sql("SET LOCAL hnsw.ef_search = 1; SET LOCAL hnsw.iterative_scan = off")
                    .execute(tx.as_mut())
                    .await?;
            }
            let walked = "SELECT pg_catalog.pg_stat_get_xact_numscans(
                                'proxiima_core.embeddings_hnsw_d1024'::regclass)";
            let before: i64 = sqlx::query_scalar(walked).fetch_one(tx.as_mut()).await?;
            let rows: Vec<(Uuid, f32)> = sqlx::query_as(
                "SELECT memory_id, similarity_score
                   FROM proxiima_core.vector_candidates_d1024($1, 'test-embed', $2, $3, $4)",
            )
            .bind(vec![owner.into_inner()])
            .bind(pgvector::Vector::from(chunk_query(dim).values().to_vec()))
            .bind(i64::try_from(target)?)
            .bind(heads_only)
            .fetch_all(tx.as_mut())
            .await?;
            let after: i64 = sqlx::query_scalar(walked).fetch_one(tx.as_mut()).await?;
            tx.rollback().await?;
            if target <= 2 {
                assert!(after > before, "target {target} walks the index");
            }
            if target == 3 || i64::try_from(target)? >= owner_chunks {
                assert_eq!(
                    after, before,
                    "{owner_chunks} chunks, target {target}: one exact pass"
                );
            }
            let want = exact_ranking(&expected, heads_only, target);
            assert_eq!(
                rows.iter().map(|row| row.0).collect::<Vec<_>>(),
                want.iter().map(|row| row.0).collect::<Vec<_>>(),
                "target {target}, heads_only {heads_only}"
            );
            for ((_, got), (_, score)) in rows.iter().zip(&want) {
                assert!((f64::from(*got) - score).abs() < 1e-6, "{got} != {score}");
            }
        }
    }
    Ok(())
}

/// A query along the first axis. Its other components are too small to move a
/// score, and negative, so a signature bit set there counts against a chunk.
fn fan_query() -> SpaceVector {
    let mut values = vec![-1e-6; EmbeddingDim::D384.width()];
    values[0] = 1.0;
    SpaceVector::new(
        EmbeddingSpace::new("test-embed", EmbeddingDim::D384),
        values,
    )
    .expect("matching query width")
}

/// The schema whose memories [`seed_fan`] writes as Abstractions.
const CONCLUSION: &str = "core/agent-derivation-v1";

/// `count` Facts of `schema`, their one chunk `first + step·i` degrees from
/// [`fan_query`], returned nearest first. `marks` of its components are positive
/// and too small to move its score: each puts its signature one step farther.
async fn seed_fan(
    pg: &PgStorage,
    owner: OwnerId,
    schema: &str,
    count: i32,
    (first, step): (f64, f64),
    marks: i32,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let kind = if schema == CONCLUSION {
        "abstraction"
    } else {
        "fact"
    };
    let mut tx = pg.pool_for_tests().begin().await?;
    // Raw INSERTs on purpose: bulk volume; the write path admits one Fact per call.
    let fan: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         SELECT uuidv7(), $4::proxiima_core.memory_kind, $1, $2, uuidv7()
           FROM generate_series(1, $3)
         RETURNING t",
    )
    .bind(schema)
    .bind(owner.into_inner())
    .bind(count)
    .bind(kind)
    .fetch_all(&mut *tx)
    .await?;
    // An Abstraction has a content and an origin, and no occurrence.
    sqlx::query(
        "INSERT INTO proxiima_core.content (content_id, owner_id, schema_id, content_hash)
         SELECT h.t, h.owner_id, h.schema_id, uuid_send(h.t) || uuid_send(h.handle)
           FROM proxiima_core.memory_head h WHERE h.t = ANY($1) AND h.kind <> 'fact'",
    )
    .bind(&fan)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory
                (handle, t, kind, owner_id, schema_id, content_id, occurred_at, origins, \"by\")
         SELECT h.handle, h.t, h.kind, h.owner_id, h.schema_id,
                CASE WHEN h.kind <> 'fact' THEN h.t END,
                CASE WHEN h.kind = 'fact' THEN now() END,
                CASE WHEN h.kind = 'fact' THEN '{}'
                     ELSE ARRAY(SELECT f.t FROM proxiima_core.memory f
                                 WHERE f.owner_id = h.owner_id AND f.kind = 'fact' LIMIT 1)
                END, h.owner_id
           FROM proxiima_core.memory_head h WHERE h.t = ANY($1)",
    )
    .bind(&fan)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.projection (memory_id, schema_id, owner_id, search_tsv)
         SELECT t, $2, $3, '' FROM unnest($1) t",
    )
    .bind(&fan)
    .bind(schema)
    .bind(owner.into_inner())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "WITH heads AS (
             INSERT INTO proxiima_core.embedding_heads
                 (entity_id, model_id, embedding_version, owner_id, dim)
             SELECT t, 'test-embed', 1, $2, 384 FROM unnest($1) t
         )
         INSERT INTO proxiima_core.embeddings
             (entity_id, model_id, embedding_version, owner_id, dim, vec)
         SELECT t, 'test-embed', 1, $2, 384,
                (ARRAY[cosd(angle), sind(angle)] || array_fill(1e-6::float8, ARRAY[$5])
                     || array_fill(0::float8, ARRAY[382 - $5]))::public.vector
           FROM unnest($1) WITH ORDINALITY fan(t, place),
                LATERAL (SELECT $3 + $4 * place AS angle) at",
    )
    .bind(&fan)
    .bind(owner.into_inner())
    .bind(first)
    .bind(step)
    .bind(marks)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(fan)
}

/// What the candidate function answers [`fan_query`] with.
async fn fan_candidates(
    connection: &mut sqlx::PgConnection,
    owners: &[Uuid],
    target: i32,
    heads_only: bool,
    schemas: Option<&[&str]>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT memory_id
           FROM proxiima_core.vector_candidates_d384($1, 'test-embed', $2, $3, $4, $5)",
    )
    .bind(owners)
    .bind(pgvector::Vector::from(fan_query().values().to_vec()))
    .bind(i64::from(target))
    .bind(heads_only)
    .bind(schemas)
    .fetch_all(connection)
    .await
}

/// A search for two schemas ranks theirs alone. The thousands of Facts of a third
/// would fill its first window and end it there, with the far notes the window
/// also holds for an answer.
#[tokio::test]
async fn a_schema_left_out_takes_no_part_in_the_ranking() -> TestResult {
    let (pg, _guard) = fresh_pg("vector_signature_schema").await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    create_user(pg.pool_for_tests(), user).await?;
    seed_fan(&pg, owner, "core/test-fact-v1", 500, (5.0, 0.01), 0).await?;
    seed_fan(&pg, owner, "core/test-fact-v1", 3_000, (10.0, 0.01), 1).await?;
    seed_fan(&pg, owner, "core/agent-note-v1", 40, (50.0, 0.5), 0).await?;
    let near = seed_fan(&pg, owner, "core/utterance-v1", 40, (1.0, 0.01), 8).await?;
    sqlx::query("ANALYZE proxiima_core.embeddings, proxiima_core.memory_head")
        .execute(pg.pool_for_tests())
        .await?;
    let runtime = pg.clone_pool_for_backend();
    let schemas = Some(vec!["core/agent-note-v1", "core/utterance-v1"]);
    for heads_only in [true, false] {
        let mut tx = begin_owner_transaction(&runtime, &owner_scope_for_tests(&[owner])).await?;
        let owners = [owner.into_inner()];
        let got = fan_candidates(tx.as_mut(), &owners, 40, heads_only, schemas.as_deref()).await?;
        assert_eq!(got, near, "heads_only {heads_only}");
        tx.rollback().await?;
    }
    Ok(())
}

/// Thousands of Facts, more than a window holds, differ from the query in fewer
/// signature bits than nearer Facts do, and do not hide them. For 30 memories
/// the owner is past the scan budget, and an index walk that yields one of them
/// comes first.
///
/// The nearest Fact is forgotten, the next has a second chunk far from the
/// query, and another owner's Facts come only when that owner is asked for.
#[tokio::test]
async fn a_crowd_with_nearer_signatures_hides_nothing_nearer() -> TestResult {
    let (pg, _guard) = fresh_pg("vector_signature_window").await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    create_user(pg.pool_for_tests(), user).await?;
    seed_fan(&pg, owner, "core/test-fact-v1", 3_200, (5.0, 0.01), 1).await?;
    let near = seed_fan(&pg, owner, "core/utterance-v1", 201, (1.0, 0.01), 8).await?;
    let notes = seed_fan(&pg, owner, "core/agent-note-v1", 60, (50.0, 0.5), 0).await?;
    let (forgotten, near) = near.split_first().expect("201 Facts");
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE t = $1")
        .bind(forgotten)
        .execute(pg.pool_for_tests())
        .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.embeddings
             (entity_id, model_id, embedding_version, owner_id, dim, chunk_ordinal, vec)
         VALUES ($1, 'test-embed', 1, $2, 384, 1, $3)",
    )
    .bind(near[0])
    .bind(owner.into_inner())
    .bind(angle_vector(EmbeddingDim::D384, 80.0))
    .execute(pg.pool_for_tests())
    .await?;
    let other = UserId::new(Uuid::now_v7());
    create_user(pg.pool_for_tests(), other).await?;
    let other = OwnerId::from(other);
    let theirs = seed_fan(&pg, other, "core/utterance-v1", 10, (0.5, 0.01), 8).await?;
    let both: Vec<Uuid> = theirs.iter().chain(near).copied().collect();
    sqlx::query("ANALYZE proxiima_core.embeddings, proxiima_core.memory_head")
        .execute(pg.pool_for_tests())
        .await?;
    let runtime = pg.clone_pool_for_backend();
    let scope = owner_scope_for_tests(&[owner, other]);
    let mine = &[owner.into_inner()][..];
    let ours = &[owner.into_inner(), other.into_inner()][..];
    for heads_only in [true, false] {
        for (owners, schemas, target, want) in [
            (mine, None, 30, &near[..30]),
            (mine, None, 200, near),
            (ours, None, 200, &both[..200]),
            (mine, Some(vec!["core/agent-note-v1"]), 200, &notes[..]),
        ] {
            let mut tx = begin_owner_transaction(&runtime, &scope).await?;
            sqlx::raw_sql(
                "SET LOCAL enable_sort = off;
                 SET LOCAL hnsw.ef_search = 1; SET LOCAL hnsw.iterative_scan = off",
            )
            .execute(tx.as_mut())
            .await?;
            let walked = "SELECT pg_catalog.pg_stat_get_xact_numscans(
                                'proxiima_core.embeddings_hnsw_d384'::regclass)";
            let before: i64 = sqlx::query_scalar(walked).fetch_one(tx.as_mut()).await?;
            let got =
                fan_candidates(tx.as_mut(), owners, target, heads_only, schemas.as_deref()).await?;
            let after: i64 = sqlx::query_scalar(walked).fetch_one(tx.as_mut()).await?;
            tx.rollback().await?;
            assert_eq!(after > before, target == 30, "target {target} walks first");
            assert_eq!(
                got, want,
                "{owners:?}, {schemas:?}, target {target}, heads_only {heads_only}"
            );
        }
    }
    Ok(())
}

/// The first window's nearest rows are older embedding versions and forgotten
/// heads, as many as the search asks for and all in its near half. None of them
/// is answered, so they do not end the scan before it reaches the nearer Facts
/// behind the window.
#[tokio::test]
async fn rows_the_answer_drops_do_not_end_the_scan() -> TestResult {
    let (pg, _guard) = fresh_pg("vector_signature_dropped").await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    create_user(pg.pool_for_tests(), user).await?;
    let schema = "core/utterance-v1";
    let nearest = seed_fan(&pg, owner, schema, 40, (1.0, 0.01), 0).await?;
    let forgotten = seed_fan(&pg, owner, schema, 120, (2.0, 0.01), 0).await?;
    seed_fan(&pg, owner, schema, 250, (50.0, 0.01), 1).await?;
    seed_fan(&pg, owner, schema, 350, (55.0, 0.01), 2).await?;
    let near = seed_fan(&pg, owner, schema, 200, (5.0, 0.01), 3).await?;
    seed_fan(&pg, owner, schema, 2_500, (70.0, 0.001), 4).await?;
    sqlx::query(
        "WITH embedded_again AS (
             UPDATE proxiima_core.embedding_heads SET embedding_version = 2
              WHERE entity_id = ANY($1)
         )
         INSERT INTO proxiima_core.embeddings
             (entity_id, model_id, embedding_version, owner_id, dim, vec)
         SELECT entity_id, model_id, 2, owner_id, dim, vec
           FROM proxiima_core.embeddings WHERE entity_id = ANY($1)",
    )
    .bind(&nearest)
    .execute(pg.pool_for_tests())
    .await?;
    sqlx::query("UPDATE proxiima_core.memory SET forgotten_at = now() WHERE t = ANY($1)")
        .bind(&forgotten)
        .execute(pg.pool_for_tests())
        .await?;
    sqlx::query("ANALYZE proxiima_core.embeddings, proxiima_core.memory_head")
        .execute(pg.pool_for_tests())
        .await?;
    let want: Vec<Uuid> = nearest.iter().chain(&near[..160]).copied().collect();
    let runtime = pg.clone_pool_for_backend();
    for heads_only in [true, false] {
        let mut tx = begin_owner_transaction(&runtime, &owner_scope_for_tests(&[owner])).await?;
        let owners = [owner.into_inner()];
        let got = fan_candidates(tx.as_mut(), &owners, 200, heads_only, None).await?;
        assert_eq!(got, want, "heads_only {heads_only}");
        tx.rollback().await?;
    }
    Ok(())
}

/// A search that pages past its first window goes on although the wider window
/// finds nearer Facts, which rank before the cursor. The first window's best all
/// lie in its near half, so it says nothing of the twenty nearer Facts whose
/// signatures are farthest.
#[tokio::test]
async fn a_relevance_search_pages_past_rows_a_wider_window_finds_before_its_cursor() -> TestResult {
    let (pg, _guard) = fresh_pg("vector_window_paging").await;
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    create_user(pg.pool_for_tests(), user).await?;
    let schema = "core/agent-note-v1";
    let mut first = seed_fan(&pg, owner, schema, 500, (5.0, 0.01), 0).await?;
    first.extend(seed_fan(&pg, owner, schema, 3_000, (10.0, 0.01), 1).await?);
    let late = seed_fan(&pg, owner, schema, 20, (1.0, 0.01), 8).await?;
    sqlx::query("ANALYZE proxiima_core.embeddings, proxiima_core.memory_head")
        .execute(pg.pool_for_tests())
        .await?;
    let mut req = search_req(owner, "absent-query-phrase");
    req.mode = SearchMode::Semantic;
    req.limit = 10;
    req.semantic = Some(fan_query());
    let mut shown: Vec<Uuid> = Vec::new();
    loop {
        let page = pg
            .search_memories(
                Some(&owner_scope_for_tests(&[owner])),
                &req,
                &[note_projection()],
            )
            .await?;
        shown.extend(page.results.iter().map(|hit| hit.memory_id.into_inner()));
        let Some(last) = page.results.last().filter(|_| page.has_more) else {
            break;
        };
        req.after = Some(SearchCursor::Relevance {
            time_basis: req.time_basis,
            score_bits: last.score.to_bits(),
            memory_id: last.memory_id,
            seen: u32::try_from(shown.len())?,
        });
    }
    assert_eq!(shown, first[..shown.len()], "no page shows {late:?}");
    assert_eq!(shown.len(), 980, "every row the widest window holds");
    Ok(())
}

/// A search's window or tags leave five of an owner's notes, behind 1,200 nearer
/// ones on either side of them in time: more than the widest candidate window
/// holds. The search finds the five, in order.
#[tokio::test]
async fn a_filter_narrows_the_memories_before_the_candidate_window() -> TestResult {
    const NEARER: i32 = 1_200;
    let (pg, _guard) = fresh_pg("vector_filter_first").await;
    let pool = pg.pool_for_tests();
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    create_user(pool, user).await?;
    let note = "core/agent-note-v1";
    // An id holds the time of storing in whole milliseconds.
    let apart = || tokio::time::sleep(std::time::Duration::from_millis(5));
    seed_fan(&pg, owner, note, NEARER, (1.0, 0.001), 8).await?;
    apart().await;
    let left = seed_fan(&pg, owner, note, 5, (20.0, 2.0), 8).await?;
    let concluded = seed_fan(&pg, owner, CONCLUSION, 1, (35.0, 1.0), 8).await?;
    apart().await;
    seed_fan(&pg, owner, note, NEARER, (1.0, 0.001), 8).await?;
    // The nearer ones carry one of the two tags.
    sqlx::query(
        "UPDATE proxiima_core.projection
            SET tag = CASE WHEN memory_id = ANY($1) THEN '{amber,brass}' ELSE '{brass}' END::text[]",
    )
    .bind(&left)
    .execute(pool)
    .await?;
    let (first, last, said, concluded_at): (
        time::OffsetDateTime,
        time::OffsetDateTime,
        time::OffsetDateTime,
        time::OffsetDateTime,
    ) = sqlx::query_as(
        "SELECT min(proxiima_core.memory_created_at(t)), max(proxiima_core.memory_created_at(t)),
                min(occurred_at), proxiima_core.memory_created_at($2)
           FROM unnest($1::uuid[]) t JOIN proxiima_core.memory USING (t)",
    )
    .bind(&left)
    .bind(concluded[0])
    .fetch_one(pool)
    .await?;
    sqlx::query("ANALYZE proxiima_core.embeddings, proxiima_core.memory, proxiima_core.memory_head, proxiima_core.projection")
        .execute(pool)
        .await?;

    let all = MemorySearchRequest {
        kind: None,
        mode: SearchMode::Semantic,
        semantic: Some(fan_query()),
        limit: 5,
        ..search_req(owner, "absent-query-phrase")
    };
    let tags = |tags: &[&str], tag_match| MemorySearchRequest {
        tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
        tag_match,
        ..all.clone()
    };
    // What was concluded that day is in the day's window beside its Facts.
    let that_day = [left.clone(), concluded].concat();
    let conclusions = MemorySearchProjection {
        schema_id: SchemaId::new(CONCLUSION.into()),
        kind: PayloadKind::Abstraction,
        ..note_projection()
    };
    for (label, req, expected) in [
        ("any tag", tags(&["amber", "chalk"], TagMatch::Any), &left),
        ("all tags", tags(&["amber", "brass"], TagMatch::All), &left),
        (
            "stored within",
            MemorySearchRequest {
                time_basis: SearchTimeBasis::Created,
                since: Some(first),
                until: Some(last),
                kind: Some(EntityKind::Fact),
                ..all.clone()
            },
            &left,
        ),
        (
            "observed within",
            MemorySearchRequest {
                since: Some(said),
                until: Some(said),
                ..all.clone()
            },
            &left,
        ),
        (
            "about that day",
            MemorySearchRequest {
                since: Some(said),
                until: Some(concluded_at),
                limit: 6,
                ..all.clone()
            },
            &that_day,
        ),
    ] {
        let page = pg
            .search_memories(
                Some(&owner_scope_for_tests(&[owner])),
                &req,
                &[note_projection(), conclusions.clone()],
            )
            .await?;
        let found: Vec<Uuid> = page
            .results
            .iter()
            .map(|hit| hit.memory_id.into_inner())
            .collect();
        assert_eq!(&found, expected, "{label}");
    }
    Ok(())
}

/// The rows of `embeddings` the transaction has read, by index or by scan.
async fn chunks_read(connection: &mut sqlx::PgConnection) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT seq_tup_read + idx_tup_fetch FROM pg_stat_xact_user_tables
          WHERE schemaname = 'proxiima_core' AND relname = 'embeddings'",
    )
    .fetch_one(connection)
    .await
}

/// An owner past the scan budget has few memories of a kind, a schema, a window
/// or a tag: the call reads their chunks, not the graph's or the owner's. A
/// schema, a window or a tag that holds most of them narrows nothing: the call
/// walks the graph, and a search for the tag still answers with none but them.
#[tokio::test]
async fn a_filter_that_leaves_few_memories_reads_their_chunks_alone() -> TestResult {
    let (pg, _guard) = fresh_pg("vector_filter_reads").await;
    let pool = pg.pool_for_tests();
    let user = UserId::new(Uuid::now_v7());
    let owner = OwnerId::from(user);
    create_user(pool, user).await?;
    let note = "core/agent-note-v1";
    let many = seed_fan(&pg, owner, note, 3_000, (1.0, 0.01), 8).await?;
    seed_fan(&pg, owner, note, 40, (0.1, 0.01), 8).await?;
    let few = seed_fan(&pg, owner, note, 20, (50.0, 0.5), 8).await?;
    let turn = "core/utterance-v1";
    let turns = seed_fan(&pg, owner, turn, 20, (70.0, 0.5), 8).await?;
    sqlx::query(
        "UPDATE proxiima_core.projection
            SET tag = CASE WHEN memory_id = ANY($1) THEN '{few}'
                           WHEN memory_id = ANY($2) THEN '{many}' ELSE '{}' END::text[]",
    )
    .bind(&few)
    .bind(&many)
    .execute(pool)
    .await?;
    sqlx::raw_sql("VACUUM (ANALYZE) proxiima_core.embeddings, proxiima_core.memory_head, proxiima_core.memory, proxiima_core.projection")
        .execute(pool)
        .await?;
    let runtime = pg.clone_pool_for_backend();
    // What the call finds where it does not walk.
    for (label, schema, from, tag, exact) in [
        ("few stored since", None, few.iter().min(), None, Some(&few)),
        ("many stored since", None, many.iter().min(), None, None),
        ("few tagged", None, None, Some("few"), Some(&few)),
        ("few of a schema", Some(turn), None, None, Some(&turns)),
        ("many of a schema", Some(note), None, None, None),
    ] {
        let mut tx = begin_owner_transaction(&runtime, &owner_scope_for_tests(&[owner])).await?;
        sqlx::raw_sql(set_hnsw_search_sql_for_tests(&PgTuning::default()))
            .execute(tx.as_mut())
            .await?;
        let before = chunks_read(tx.as_mut()).await?;
        let got: Vec<Uuid> = sqlx::query_scalar(
            "SELECT memory_id FROM proxiima_core.vector_candidates_d384(
                 $1, 'test-embed', $2, 10, true, $5, NULL, $3, NULL, NULL, NULL, $4, false)",
        )
        .bind(vec![owner.into_inner()])
        .bind(pgvector::Vector::from(fan_query().values().to_vec()))
        .bind(from)
        .bind(tag.map(|tag| vec![tag]))
        .bind(schema.map(|schema| vec![schema]))
        .fetch_all(tx.as_mut())
        .await?;
        let read = chunks_read(tx.as_mut()).await? - before;
        let sorts: String = sqlx::query_scalar("SELECT current_setting('enable_sort')")
            .fetch_one(tx.as_mut())
            .await?;
        tx.rollback().await?;
        assert_eq!(
            sorts, "on",
            "{label}: the call leaves the planner as it was"
        );
        // Counting them up to the budget may read 1,818 of them, by how much
        // the last vacuum could mark.
        assert!(read < 2_000, "{label} read {read} chunks of 3,080");
        assert_eq!(got.len(), 10, "{label}");
        // More are left than the budget of ten holds, and a walk is approximate.
        if let Some(exact) = exact {
            assert_eq!(got, &exact[..10], "{label}");
        }
    }
    let page = pg
        .search_memories(
            Some(&owner_scope_for_tests(&[owner])),
            &MemorySearchRequest {
                mode: SearchMode::Semantic,
                semantic: Some(fan_query()),
                limit: 10,
                tags: vec!["many".into()],
                ..search_req(owner, "absent-query-phrase")
            },
            &[note_projection()],
        )
        .await?;
    // The walk is approximate; what it finds carries the tag.
    assert_eq!(page.results.len(), 10);
    assert!(
        page.results
            .iter()
            .all(|hit| many.contains(&hit.memory_id.into_inner())),
        "{:?}",
        page.results
    );
    Ok(())
}
