//! Scale measurements: filtered vector search under owner scope, whole-owner
//! erase and whole-group move. Each test prints one JSON line and measures; it
//! is not a benchmark gate.
//!
//! The tests run SMALL by default (seconds), so the gates exercise the
//! harness and it cannot rot. The real scale run sets the size through the
//! environment and runs outside the gates (nextest kills a test after 300 s):
//!
//! ```text
//! PROXIIMA_SCALE_EMBEDDINGS=200000 PROXIIMA_SCALE_QUERIES=50 \
//! PROXIIMA_SCALE_ERASE_MEMORIES=11000 PROXIIMA_SCALE_GROUP_MOVE_MEMORIES=10000 \
//!   cargo test -p proxiima-storage-pg --test scale_run --all-features \
//!     -- --nocapture --test-threads=1
//! ```
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `PROXIIMA_SCALE_EMBEDDINGS` | 4000 | embeddings in the search corpus |
//! | `PROXIIMA_SCALE_QUERIES` | 5 | queries per owner and tuning setting |
//! | `PROXIIMA_SCALE_ERASE_MEMORIES` | 500 | Facts of the owner that is erased |
//! | `PROXIIMA_SCALE_GROUP_MOVE_MEMORIES` | 500 | Facts of the group that is moved |
//!
//! The search vectors are SYNTHETIC: a few fixed cluster centers plus seeded
//! noise, normalized. They are not text embeddings, so a recall figure here
//! says how pgvector's filtered HNSW scan behaves on this geometry, not how
//! retrieval quality looks on real text. The JSON line says so.
//!
//! Each query is one production `search_memories` call, so the candidate
//! window is the one the search asks for. The candidate function scans the
//! owner's memories when their chunks fit its scan budget, by signature first
//! when they are more than four signature windows, as the second owner's are at
//! the default size. It falls back to that scan when the index walk returns
//! fewer memories than the window.
//! The harness does not record which path the candidate function selected.
#![allow(clippy::doc_markdown, clippy::too_many_lines)]

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use proxiima_core::owner_inverse::{
    EraseAuthorization, OwnerEraseOutcome, OwnerEraseTarget, OwnerSurfaces,
};
use proxiima_core::storage_ports::{MemoryReadPort, OwnerInversePort};
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::query::{EntityKind, MemorySearchRequest, MemorySearchScope, SearchMode};
use proxiima_core::{EmbeddingDim, EmbeddingSpace, OwnerId, SpaceVector, UserId};
use proxiima_pg_testkit::split_role_urls;
use proxiima_storage_pg::test_fixtures::{create_user, fresh_pg};
use proxiima_storage_pg::{HnswIterativeScan, PgPlatformScope, PgPoolConfig, PgStorage, PgTuning};
use sqlx::PgPool;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const MODEL: &str = "fixture/scale-synthetic-v1";
const DIM: usize = 384;
const K: usize = 10;
/// Owner shares of the corpus, in percent: small, medium, large. The large
/// owner takes the remainder, so the shares always add up to the corpus size.
const SHARES_PERCENT: [usize; 3] = [1, 10, 89];
const CLUSTERS: u64 = 16;
/// How far a point sits from its cluster center, relative to the center.
const NOISE: f32 = 0.8;
const CORPUS_SEED: u64 = 0x5eed_0001;
const QUERY_SEED: u64 = 0x5eed_0002;
const EF_SEARCH: [u32; 3] = [40, 100, 400];
const ITERATIVE: [HnswIterativeScan; 3] = [
    HnswIterativeScan::Off,
    HnswIterativeScan::StrictOrder,
    HnswIterativeScan::RelaxedOrder,
];
/// Floor for recall@10 at the default tuning, every owner, every size: just
/// under the lowest value measured at 200,000 embeddings (0.864, the largest
/// owner, one run of 50 queries).
const DEFAULT_RECALL_FLOOR: f64 = 0.85;
const EMBED_BATCH: usize = 1_000;

fn env_count(name: &str, default: usize) -> usize {
    match std::env::var(name) {
        Err(_) => default,
        Ok(value) => value
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("{name}={value} is not a count")),
    }
}

// ---- synthetic vectors -----------------------------------------------------

/// xorshift64*: small, seeded, deterministic.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in (0, 1), 16 bits fine.
    fn unit(&mut self) -> f32 {
        let bits = u16::try_from(self.next_u64() >> 48).expect("16 bits");
        (f32::from(bits) + 0.5) / 65_536.0
    }

    /// Standard normal, Box-Muller.
    fn gaussian(&mut self) -> f32 {
        let (u, v) = (self.unit(), self.unit());
        (-2.0 * u.ln()).sqrt() * (std::f32::consts::TAU * v).cos()
    }
}

fn normalized(mut values: Vec<f32>) -> Vec<f32> {
    let norm = values.iter().map(|v| v * v).sum::<f32>().sqrt();
    for value in &mut values {
        *value /= norm;
    }
    values
}

fn gaussian_unit(rng: &mut Rng) -> Vec<f32> {
    normalized((0..DIM).map(|_| rng.gaussian()).collect())
}

/// The cluster centers: fixed, shared by the corpus and the queries.
fn centers() -> Vec<Vec<f32>> {
    let mut rng = Rng::new(0x00ce_47e5);
    (0..CLUSTERS).map(|_| gaussian_unit(&mut rng)).collect()
}

/// One unit vector near a randomly chosen center.
fn point(rng: &mut Rng, centers: &[Vec<f32>]) -> Vec<f32> {
    let pick = usize::try_from(rng.next_u64() % CLUSTERS).expect("cluster index");
    let noise = gaussian_unit(rng);
    normalized(
        centers[pick]
            .iter()
            .zip(&noise)
            .map(|(center, noise)| center + NOISE * noise)
            .collect(),
    )
}

fn vector_text(values: &[f32]) -> String {
    let mut text = String::with_capacity(values.len() * 9 + 2);
    text.push('[');
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            text.push(',');
        }
        write!(text, "{value:.6}").expect("write to String");
    }
    text.push(']');
    text
}

// ---- seeding ---------------------------------------------------------------

fn new_owner() -> (UserId, OwnerId) {
    let user = UserId::new(Uuid::now_v7());
    (user, OwnerId::from(user))
}

/// Memories per seeding transaction. The memory pin check takes one advisory
/// lock per inserted row until the transaction ends, so a single statement of
/// a hundred thousand rows exhausts the lock table (measured by this file);
/// the seed stays under it by committing in batches.
const FACT_BATCH: usize = 2_000;

/// What a seeded Fact looks like.
#[derive(Clone, Copy)]
enum Shape {
    /// A bare Fact: head and memory, no sidecar. The erase test's rows.
    Plain,
    /// A `core/agent-note-v1` Fact with its sidecar and projection row, the
    /// shape `search_memories` admits.
    Note,
}

/// `count` live Facts of `shape` for `owner`, one handle and one version
/// each; returns their `t`, in ascending order.
///
/// Statements per batch, not one: `memory_align_head` is a BEFORE INSERT
/// trigger that reads `memory_head` back, and every CTE of one statement
/// reads the same snapshot, so heads written in a sibling CTE are invisible
/// to it. A note's sidecar rows follow the memory row they are declared by,
/// in the same transaction, because referential integrity is deferred.
async fn seed_facts(
    pool: &PgPool,
    owner: OwnerId,
    count: usize,
    shape: Shape,
) -> sqlx::Result<Vec<Uuid>> {
    let owner_id = owner.into_inner();
    let (schema, sidecars): (&str, Vec<&str>) = match shape {
        Shape::Plain => ("core/test-fact-v1", Vec::new()),
        Shape::Note => ("core/agent-note-v1", vec!["proxiima_core.agent_note_v1"]),
    };
    let mut remaining = count;
    while remaining > 0 {
        let batch = remaining.min(FACT_BATCH);
        remaining -= batch;
        // Raw INSERT on purpose: bulk volume, a batch of heads in one
        // statement; the write path admits one Fact per call.
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             SELECT uuidv7(), 'fact', $3, $1, uuidv7()
               FROM generate_series(1, $2)",
        )
        .bind(owner_id)
        .bind(i64::try_from(batch).expect("batch fits"))
        .bind(schema)
        .execute(pool)
        .await?;
        // The stamp and the rows it promises land in one transaction.
        let mut stamped = pool.begin().await?;
        // Raw INSERT on purpose: bulk volume, the admissions of the heads
        // above; the write path admits one Fact per call.
        sqlx::query(
            "INSERT INTO proxiima_core.memory
                 (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
             SELECT h.handle, h.t, 'fact', $1, $2,
                    $3, uuid_extract_timestamp(h.t), '00000000-0000-0000-0000-000000000509'::uuid, NULL
               FROM proxiima_core.memory_head h
              WHERE h.owner_id = $1
                AND NOT EXISTS (SELECT 1 FROM proxiima_core.memory m WHERE m.t = h.t)",
        )
        .bind(owner_id)
        .bind(schema)
        .bind(&sidecars)
        .execute(&mut *stamped)
        .await?;
        if matches!(shape, Shape::Note) {
            // Raw INSERT on purpose: bulk volume, the sidecar and search
            // projection rows of the notes above; the write path admits one
            // note per call.
            sqlx::query(
                "WITH ids AS MATERIALIZED (
                     SELECT m.t, row_number() OVER (ORDER BY m.t) AS n
                       FROM proxiima_core.memory m
                      WHERE m.owner_id = $1
                        AND NOT EXISTS (
                                SELECT 1 FROM proxiima_core.agent_note_v1 s WHERE s.t = m.t)
                 ), notes AS (
                     INSERT INTO proxiima_core.agent_note_v1 (t, note_id, title, body, tags)
                     SELECT t, uuidv7(), 'synthetic note ' || n, 'synthetic body ' || n, '{}'
                       FROM ids
                     RETURNING t
                 )
                 INSERT INTO proxiima_core.projection (memory_id, schema_id, owner_id, search_tsv)
                 SELECT t, 'core/agent-note-v1', $1,
                        to_tsvector('english', 'synthetic note ' || n)
                   FROM ids",
            )
            .bind(owner_id)
            .execute(&mut *stamped)
            .await?;
        }
        stamped.commit().await?;
    }
    sqlx::query_scalar("SELECT t FROM proxiima_core.memory WHERE owner_id = $1 ORDER BY t")
        .bind(owner_id)
        .fetch_all(pool)
        .await
}

/// One synthetic chunk per memory, then each memory's embedding head.
///
/// Rows are inserted into the live HNSW index one at a time, as production
/// writes them, not built afterwards: the index under test has the shape the
/// write path gives it. The vectors come from Rust, in batches of text casts.
async fn seed_embeddings(
    pool: &PgPool,
    owner: OwnerId,
    memories: &[Uuid],
    rng: &mut Rng,
    centers: &[Vec<f32>],
) -> sqlx::Result<()> {
    for batch in memories.chunks(EMBED_BATCH) {
        let texts: Vec<String> = batch
            .iter()
            .map(|_| vector_text(&point(rng, centers)))
            .collect();
        // Raw INSERT on purpose: bulk volume; the embedding write path stores
        // one entity per call.
        sqlx::query(
            "INSERT INTO proxiima_core.embeddings
                 (entity_id, model_id, embedding_version, owner_id, dim, chunk_ordinal, vec)
             SELECT u.t, $1, 1, $2, $3, 0, u.v::public.vector
               FROM unnest($4::uuid[], $5::text[]) AS u(t, v)",
        )
        .bind(MODEL)
        .bind(owner.into_inner())
        .bind(i16::try_from(DIM).expect("dimension fits"))
        .bind(batch)
        .bind(&texts)
        .execute(pool)
        .await?;
    }
    // Raw INSERT on purpose: bulk volume, the head of every chunk above;
    // the write path promotes a version per entity.
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_heads
             (entity_id, model_id, embedding_version, owner_id, dim)
         SELECT entity_id, model_id, embedding_version, owner_id, dim
           FROM proxiima_core.embeddings
          WHERE owner_id = $1 AND model_id = $2",
    )
    .bind(owner.into_inner())
    .bind(MODEL)
    .execute(pool)
    .await?;
    Ok(())
}

async fn setting(pool: &PgPool, name: &str) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT current_setting($1)")
        .bind(name)
        .fetch_one(pool)
        .await
}

// ---- test A: filtered vector search ----------------------------------------

/// The exact top `K` of `owner` for `query`, by a sequential scan with every
/// index path off, through the recall canary's joins plus the live-memory
/// join the production candidate path applies.
async fn exact_top(pool: &PgPool, owner: OwnerId, query: &[f32]) -> sqlx::Result<BTreeSet<Uuid>> {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(
        "SET LOCAL enable_indexscan = off;
         SET LOCAL enable_indexonlyscan = off;
         SET LOCAL enable_bitmapscan = off",
    )
    .execute(&mut *tx)
    .await?;
    let rows: Vec<Uuid> = sqlx::query_scalar(
        "SELECT emb.entity_id
           FROM proxiima_core.embeddings emb
           JOIN proxiima_core.embedding_heads head
             ON head.entity_id = emb.entity_id
            AND head.model_id = emb.model_id
            AND head.dim = emb.dim
            AND head.embedding_version = emb.embedding_version
           JOIN proxiima_core.live_memory m ON m.t = emb.entity_id
          WHERE emb.model_id = $1
            AND emb.owner_id = $2
            AND emb.dim = 384
          ORDER BY emb.vec::public.vector(384) OPERATOR(public.<=>) $3::public.vector(384),
                   emb.entity_id
          LIMIT $4",
    )
    .bind(MODEL)
    .bind(owner.into_inner())
    .bind(vector_text(query))
    .bind(i64::try_from(K).expect("K fits"))
    .fetch_all(&mut *tx)
    .await?;
    tx.rollback().await?;
    Ok(rows.into_iter().collect())
}

struct Timed {
    found: BTreeSet<Uuid>,
    millis: f64,
}

/// A serving handle on `database` whose HNSW session settings are `tuning`,
/// built as `connect_for_tests` builds one, on the already-migrated database.
async fn handle_with(
    database: &str,
    tuning: PgTuning,
) -> Result<PgStorage, Box<dyn std::error::Error>> {
    let (runtime_url, platform_url) = split_role_urls(database).await?;
    let platform_pool = PgPool::connect(&platform_url).await?;
    let platform_scope = PgPlatformScope::new(platform_pool, &["proxiima_core"]).await?;
    Ok(PgStorage::connect_with_config(
        &proxiima_pg_testkit::through_test_pooler(&runtime_url),
        PgPoolConfig::default(),
        tuning,
        platform_scope,
        1,
    )
    .await?)
}

fn search_request(owner: OwnerId, query: &[f32]) -> MemorySearchRequest {
    let space = EmbeddingSpace::new(MODEL, EmbeddingDim::D384);
    MemorySearchRequest {
        read_owners: vec![owner],
        kind: Some(EntityKind::Fact),
        semantic: Some(
            SpaceVector::new(space, query.to_vec()).expect("the query has the declared width"),
        ),
        ..MemorySearchRequest::matching(
            MemorySearchScope::Owner(owner),
            "unused: semantic mode ranks by the vector".into(),
            SearchMode::Semantic,
            u32::try_from(K).expect("K fits"),
        )
    }
}

/// One production `search_memories` call for `owner`, on a handle carrying
/// the tuning under test.
async fn production_search(
    pg: &PgStorage,
    owner: OwnerId,
    query: &[f32],
) -> Result<Timed, Box<dyn std::error::Error>> {
    let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
    let request = search_request(owner, query);
    let started = Instant::now();
    let page = pg
        .search_memories(
            Some(&owner_scope_for_tests(&[owner])),
            &request,
            registry.search_projections(),
        )
        .await?;
    let millis = started.elapsed().as_secs_f64() * 1_000.0;
    Ok(Timed {
        found: page
            .results
            .iter()
            .map(|hit| hit.memory_id.into_inner())
            .collect(),
        millis,
    })
}

fn count(value: usize) -> f64 {
    f64::from(u32::try_from(value).expect("bounded count"))
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / count(values.len())
}

fn p95(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = (sorted.len() * 95).div_ceil(100).max(1);
    sorted[rank - 1]
}

fn round3(value: f64) -> f64 {
    (value * 1_000.0).round() / 1_000.0
}

#[tokio::test]
async fn filtered_vector_search_recall_and_latency_by_owner_share() -> TestResult {
    let total = env_count("PROXIIMA_SCALE_EMBEDDINGS", 4_000);
    let queries = env_count("PROXIIMA_SCALE_QUERIES", 5);
    assert!(
        total >= 100 && queries > 0,
        "corpus and queries must be sized"
    );
    let (pg, database) = fresh_pg("scale_run_search").await;
    let admin = pg.pool_for_tests().clone();
    let centers = centers();

    let small = total * SHARES_PERCENT[0] / 100;
    let medium = total * SHARES_PERCENT[1] / 100;
    let owners = [
        (SHARES_PERCENT[0], small),
        (SHARES_PERCENT[1], medium),
        (SHARES_PERCENT[2], total - small - medium),
    ]
    .map(|(share, rows)| (share, rows, new_owner()));
    let seeding = Instant::now();
    let mut rng = Rng::new(CORPUS_SEED);
    for (_, rows, (user, owner)) in &owners {
        create_user(&admin, *user).await?;
        let memories = seed_facts(&admin, *owner, *rows, Shape::Note).await?;
        seed_embeddings(&admin, *owner, &memories, &mut rng, &centers).await?;
    }
    // Bulk seeding leaves visibility-map bits unset. Vacuuming before timing
    // sets all-visible bits on eligible pages so index-only scans on the
    // chunk-budget count can skip heap fetches; PostgreSQL still chooses the
    // plan.
    sqlx::raw_sql(
        "VACUUM ANALYZE proxiima_core.embeddings, proxiima_core.embedding_heads,
                        proxiima_core.memory, proxiima_core.memory_head",
    )
    .execute(&admin)
    .await?;
    let seeding_secs = seeding.elapsed().as_secs_f64();

    let mut query_rng = Rng::new(QUERY_SEED);
    let query_vectors: Vec<Vec<f32>> = (0..queries)
        .map(|_| point(&mut query_rng, &centers))
        .collect();

    // One serving handle per tuning setting: the handle carries the tuning.
    let mut handles = Vec::new();
    for ef_search in EF_SEARCH {
        for iterative in ITERATIVE {
            let tuning = PgTuning {
                hnsw_ef_search: ef_search,
                hnsw_iterative_scan: iterative,
                ..PgTuning::default()
            };
            handles.push((tuning, handle_with(database.name(), tuning).await?));
        }
    }

    let mut grid = Vec::new();
    let mut below_floor = Vec::new();
    for (share, rows, (_, owner)) in &owners {
        let mut exact = Vec::with_capacity(queries);
        for query in &query_vectors {
            exact.push(exact_top(&admin, *owner, query).await?);
        }
        for (tuning, handle) in &handles {
            // One untimed query settles plan and cache state.
            production_search(handle, *owner, &query_vectors[0]).await?;
            let (mut recalls, mut millis) = (Vec::new(), Vec::new());
            for (query, exact) in query_vectors.iter().zip(&exact) {
                let timed = production_search(handle, *owner, query).await?;
                recalls.push(count(timed.found.intersection(exact).count()) / count(exact.len()));
                millis.push(timed.millis);
            }
            let is_default = *tuning == PgTuning::default();
            let recall = mean(&recalls);
            if is_default && recall < DEFAULT_RECALL_FLOOR {
                below_floor.push(format!(
                    "owner share {share}% ({rows} rows): recall@{K} {recall:.3}"
                ));
            }
            grid.push(serde_json::json!({
                "owner_share_percent": share,
                "owner_rows": rows,
                "ef_search": tuning.hnsw_ef_search,
                "iterative_scan": format!("{:?}", tuning.hnsw_iterative_scan),
                "default_tuning": is_default,
                "recall_at_k": round3(recall),
                "latency_ms_mean": round3(mean(&millis)),
                "latency_ms_p95": round3(p95(&millis)),
            }));
        }
    }
    let pgvector_version: String =
        sqlx::query_scalar("SELECT extversion FROM pg_extension WHERE extname = 'vector'")
            .fetch_one(&admin)
            .await?;
    println!(
        "SCALE_RUN_SEARCH {}",
        serde_json::json!({
            "corpus_embeddings": total,
            "dimension": DIM,
            "model_id": MODEL,
            "shares_percent": SHARES_PERCENT,
            "clusters": CLUSTERS,
            "k": K,
            "queries": queries,
            "seeding_seconds": round3(seeding_secs),
            "max_connections": setting(&admin, "max_connections").await?,
            "pgvector_version": pgvector_version,
            "hnsw_max_scan_tuples": PgTuning::default().hnsw_max_scan_tuples,
            "grid": grid,
            "synthetic_vectors": true,
            "production_quality_claim": false,
        })
    );
    // After the line, so a failing size still reports what it measured.
    assert!(
        below_floor.is_empty(),
        "default tuning is under the recall floor {DEFAULT_RECALL_FLOOR}: {below_floor:?}"
    );
    Ok(())
}

// ---- test B: whole-owner erase ---------------------------------------------

/// The backend blocked by the backend `gate`, with the start of its
/// transaction, when there is one.
async fn parked_behind(pool: &PgPool, gate: i32) -> sqlx::Result<Option<(i32, String)>> {
    sqlx::query_as(
        "SELECT pid, xact_start::text FROM pg_stat_activity
          WHERE $1 = ANY(pg_blocking_pids(pid)) LIMIT 1",
    )
    .bind(gate)
    .fetch_optional(pool)
    .await
}

/// Advisory locks held by the backend parked behind `gate`: the erase at its
/// first Memory delete, holding every lock it takes before any row is
/// deleted. It waits until a backend is blocked by the gate's backend, reads
/// that backend's locks, and keeps the count only if the same transaction is
/// still parked there, as it takes and drops none while parked. `pg_locks`
/// and `pg_stat_activity` read in one statement are separate snapshots and
/// can catch it on its way; an attempt whose lock wait times out retries.
async fn advisory_locks_parked_behind(pool: &PgPool, gate: i32) -> sqlx::Result<i64> {
    loop {
        let Some(parked) = parked_behind(pool, gate).await? else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        let held = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND granted AND pid = $1",
        )
        .bind(parked.0)
        .fetch_one(pool)
        .await?;
        if parked_behind(pool, gate).await?.as_ref() == Some(&parked) {
            return Ok(held);
        }
    }
}

/// `count` completed uploads of `owner`, each over its own blob and object.
async fn seed_unshared_uploads(pool: &PgPool, owner: OwnerId, count: usize) -> sqlx::Result<()> {
    let count = i32::try_from(count).expect("count fits");
    sqlx::query(
        "WITH b AS (
             INSERT INTO proxiima_core.blob (owner_id, schema_id, content_hash)
             SELECT $1, 'core/uploaded-blob-v1', sha256(i::text::bytea)
               FROM generate_series(1, $2) AS i
             RETURNING blob_id, content_hash
         )
         INSERT INTO proxiima_core.blob_uploads
             (owner_id, bucket, object_store, object_key, filename, mime, expected_byte_len,
              status, blob_id, sha256, content_hash, expires_at, completed_at)
         SELECT $1, 'bucket', 's3:aws/bucket', 'placeholder', 'f.bin', 'application/octet-stream', 3,
                'completed', blob_id, content_hash, content_hash, now() + interval '1 day', now()
           FROM b",
    )
    .bind(owner.into_inner())
    .bind(count)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE proxiima_core.blob_uploads
            SET object_key = 'objects/' || upload_id::text
          WHERE owner_id = $1",
    )
    .bind(owner.into_inner())
    .execute(pool)
    .await?;
    Ok(())
}

/// One whole-owner erase of `memories` Facts. Returns the advisory locks the
/// erase held when it reached its first Memory delete, and its wall time,
/// which includes one poll interval for that observation.
async fn erase_owner_of(memories: usize) -> Result<(i64, u128), Box<dyn std::error::Error>> {
    let survivors = 50;
    assert!(memories > 0, "the erased owner needs Facts");
    let (pg, _database) = fresh_pg("scale_run_erase").await;
    let admin = pg.pool_for_tests().clone();
    let (user, owner) = new_owner();
    let (neighbour_user, neighbour) = new_owner();
    create_user(&admin, user).await?;
    create_user(&admin, neighbour_user).await?;
    seed_facts(&admin, owner, memories, Shape::Plain).await?;
    seed_facts(&admin, neighbour, survivors, Shape::Plain).await?;
    // Uploads nobody else names: the erase owes their objects without a lock.
    let uploads = memories.div_ceil(5);
    seed_unshared_uploads(&admin, owner, uploads).await?;

    // A row lock on one Fact parks the erase at its delete, after every lock
    // it takes up front. NO KEY UPDATE conflicts with DELETE and with nothing
    // else the erase does earlier.
    let mut gate = admin.begin().await?;
    sqlx::query("SELECT t FROM proxiima_core.memory WHERE owner_id = $1 LIMIT 1 FOR NO KEY UPDATE")
        .bind(owner.into_inner())
        .fetch_one(&mut *gate)
        .await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;

    let surfaces = OwnerSurfaces::for_registry(
        &proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests(),
    );
    let auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
        user_id: user,
        drop_event_id: "scale-run".into(),
    });
    let started = Instant::now();
    let erase = tokio::spawn({
        let pg = pg.clone();
        async move { pg.erase_personal_owner(&auth, user, &surfaces).await }
    });
    let advisory = tokio::time::timeout(
        Duration::from_mins(2),
        advisory_locks_parked_behind(&admin, gate_pid),
    )
    .await??;
    gate.rollback().await?;
    let outcome = erase.await?;
    let wall_ms = started.elapsed().as_millis();
    let outcome = outcome.unwrap_or_else(|error| {
        panic!("owner erase of {memories} memories failed after {wall_ms} ms: {error}")
    });
    assert!(
        matches!(outcome, OwnerEraseOutcome::Completed { .. }),
        "the erase of {memories} memories did not complete: {outcome:?}"
    );

    let left: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM proxiima_core.memory_including_forgotten WHERE owner_id = $1",
    )
    .bind(owner.into_inner())
    .fetch_one(&admin)
    .await?;
    assert_eq!(left, 0, "the erased owner's memories are gone");
    let neighbour_rows: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.memory_including_forgotten WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.memory_head WHERE owner_id = $1)",
    )
    .bind(neighbour.into_inner())
    .fetch_one(&admin)
    .await?;
    let expected = i64::try_from(survivors).expect("count fits");
    assert_eq!(
        neighbour_rows,
        (expected, expected),
        "the other owner is untouched"
    );
    Ok((advisory, wall_ms))
}

#[tokio::test]
async fn whole_owner_erase_lock_use_and_wall_time() -> TestResult {
    let memories = env_count("PROXIIMA_SCALE_ERASE_MEMORIES", 500);
    let tenth = (memories / 10).max(1);
    let (small_locks, small_ms) = erase_owner_of(tenth).await?;
    let (advisory, wall_ms) = erase_owner_of(memories).await?;
    assert_eq!(
        advisory, small_locks,
        "the erase holds {advisory} advisory locks for {memories} memories and \
         {small_locks} for {tenth}: the count must not grow with the owner"
    );

    let (pg, _database) = fresh_pg("scale_run_erase_settings").await;
    let admin = pg.pool_for_tests();
    let max_locks_per_transaction = setting(admin, "max_locks_per_transaction").await?;
    let max_connections = setting(admin, "max_connections").await?;
    let max_prepared_transactions = setting(admin, "max_prepared_transactions").await?;
    let capacity: i64 = sqlx::query_scalar(
        "SELECT current_setting('max_locks_per_transaction')::bigint
              * (current_setting('max_connections')::bigint
                 + current_setting('max_prepared_transactions')::bigint)",
    )
    .fetch_one(admin)
    .await?;
    println!(
        "SCALE_RUN_ERASE {}",
        serde_json::json!({
            "memories": memories,
            "completed": true,
            "advisory_locks_held": advisory,
            "advisory_locks_held_at_tenth": small_locks,
            "tenth_memories": tenth,
            "unshared_uploads": memories.div_ceil(5),
            "unshared_uploads_at_tenth": tenth.div_ceil(5),
            "wall_ms": wall_ms,
            "wall_ms_at_tenth": small_ms,
            "max_locks_per_transaction": max_locks_per_transaction,
            "max_connections": max_connections,
            "max_prepared_transactions": max_prepared_transactions,
            "nominal_lock_table_capacity": capacity,
        })
    );
    Ok(())
}

// ---- test C: whole-group move ----------------------------------------------

/// Counts the statements sqlx sends while it is the thread's subscriber.
#[derive(Clone, Default)]
struct Statements(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Statements {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() == "sqlx::query" {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// One move of a group of `memories` Facts, each with a vector in the space
/// the caller's route names, into the caller's own space. Returns the
/// statements the move sent and its wall time.
async fn move_group_of(memories: usize) -> Result<(usize, u128), Box<dyn std::error::Error>> {
    use proxiima_core::storage_ports::{GroupMovePermit, OwnerTransferPort as _};
    use tracing_subscriber::layer::SubscriberExt as _;

    let (pg, _database) = fresh_pg("scale_run_group_move").await;
    let admin = pg.pool_for_tests().clone();
    let group_id = proxiima_core::GroupId::new(Uuid::now_v7());
    let group = OwnerId::from(group_id);
    proxiima_storage_pg::test_fixtures::create_group(&admin, group_id).await?;
    let (caller, personal) = new_owner();
    create_user(&admin, caller).await?;
    let facts = seed_facts(&admin, group, memories, Shape::Plain).await?;
    seed_embeddings(
        &admin,
        group,
        &facts,
        &mut Rng::new(CORPUS_SEED),
        &centers(),
    )
    .await?;
    let surfaces = OwnerSurfaces::for_registry(
        &proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests(),
    );
    let route = proxiima_core::WriteSpaces::new(
        personal,
        vec![EmbeddingSpace::new(MODEL, EmbeddingDim::D384)],
        None,
    );

    let statements = Statements::default();
    let counting =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(statements.clone()));
    let started = Instant::now();
    let counts = pg
        .move_group_to_personal(
            &GroupMovePermit::for_tests(group_id, caller),
            &surfaces,
            &route,
            &|_| Ok(()),
        )
        .await?;
    let wall_ms = started.elapsed().as_millis();
    drop(counting);
    assert_eq!(counts.moved, u64::try_from(memories)?, "every series moved");

    let held: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.memory_including_forgotten WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.memory_head WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.embeddings WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.embedding_heads WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.embedding_jobs WHERE owner_id = $1)",
    )
    .bind(personal.into_inner())
    .fetch_one(&admin)
    .await?;
    let moved = i64::try_from(memories)?;
    assert_eq!(
        held,
        (moved, moved, moved, moved, 0),
        "the caller holds every memory and its vector in the route's space, and owes no job"
    );
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM proxiima_core.memory_including_forgotten WHERE owner_id = $1)
              + (SELECT count(*) FROM proxiima_core.embeddings WHERE owner_id = $1)",
    )
    .bind(group.into_inner())
    .fetch_one(&admin)
    .await?;
    assert_eq!(left, 0, "the group keeps nothing");
    Ok((
        statements.0.load(std::sync::atomic::Ordering::Relaxed),
        wall_ms,
    ))
}

#[tokio::test]
async fn whole_group_move_statements_and_wall_time() -> TestResult {
    let memories = env_count("PROXIIMA_SCALE_GROUP_MOVE_MEMORIES", 500);
    let tenth = (memories / 10).max(1);
    let (small_statements, small_ms) = move_group_of(tenth).await?;
    let (statements, wall_ms) = move_group_of(memories).await?;
    assert_eq!(
        statements, small_statements,
        "the move sends {statements} statements for {memories} memories and \
         {small_statements} for {tenth}: the count must not grow with the group"
    );
    println!(
        "SCALE_RUN_GROUP_MOVE {}",
        serde_json::json!({
            "memories": memories,
            "statements": statements,
            "wall_ms": wall_ms,
            "tenth_memories": tenth,
            "statements_at_tenth": small_statements,
            "wall_ms_at_tenth": small_ms,
        })
    );
    Ok(())
}
