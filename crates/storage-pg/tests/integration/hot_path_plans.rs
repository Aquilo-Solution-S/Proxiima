//! EXPLAIN plan-shape guards for the hot reads.
//!
//! Capability check: `enable_seqscan = off` so a tiny template DB still
//! has to pick the shipped index. Not a latency bench: an estimated cost is
//! bounded only where it decides JIT compilation.
#![allow(clippy::doc_markdown, clippy::too_many_lines)]

use proxiima_core::EmbeddingDim;
use proxiima_core::storage_ports::PinTargetKind;
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::query::SidecarAtom;
use proxiima_core::verbs::query::{
    EntityKind, MemorySearchRequest, QueryRequest, SearchMode, SupersessionStatus,
};
use proxiima_core::verbs::schema::MemorySearchProjection;
use proxiima_core::{
    AccessCeiling, EdgeEndpoint, EdgeKind, GoalAccess, GroupId, MemoryId, MemoryKind, OwnerId,
    Relation, Role, SchemaId, SqlText, UserId,
};
use proxiima_pg_testkit::{db_url, drop_db, split_role_urls};
use proxiima_storage_pg::export_statement_sql_for_tests;
use proxiima_storage_pg::test_fixtures::{
    TestGoal, TestMemory, TestNote, add_member, create_core_db, create_embedding, create_user,
    enqueue_embedding_job, insert_goal_grant,
};
use proxiima_storage_pg::verbs::fact_embeddings::{
    claim_embedding_jobs_sql_for_tests, embedding_coverage_sql_for_tests,
    reclaim_stale_embedding_jobs_sql_for_tests,
};
use proxiima_storage_pg::verbs::query::{
    ancestor_hop_sql_for_tests, conversation_listing_sql_for_tests, descendant_hop_sql_for_tests,
    explain_owned_head_handle_for_tests, goal_visible_memories_sql_for_tests,
    inbound_pin_sql_for_tests, live_heads_count_sql_for_tests, memory_page_sql_for_tests,
    observed_listing_sql_for_tests, ranked_candidate_sql_for_tests,
    ranked_projection_sql_for_tests, search_admit_sql_for_tests, search_owners_sql_for_tests,
    semantic_candidate_admission_sql_for_tests, set_hnsw_search_sql_for_tests,
    staged_candidate_sql_for_tests, staged_probe_sql_for_tests, substring_candidate_sql_for_tests,
    substring_sql_for_tests, turns_around_sql_for_tests,
};
use proxiima_storage_pg::verbs::{
    fresh_backlog_estimate_sql_for_tests, noted_sentences_sql_for_tests,
    prune_published_sql_for_tests,
};
use proxiima_storage_pg::{PgStorage, begin_owner_transaction};
use sqlx::Connection;
use uuid::Uuid;

/// `EXPLAIN` of a production statement, as JSON without costs.
fn explain_json(statement: impl Into<SqlText>) -> SqlText {
    let mut explain = SqlText::new("EXPLAIN (FORMAT JSON, COSTS OFF) ");
    explain.push_text(&statement.into());
    explain
}

fn note_projection() -> MemorySearchProjection {
    // The shipped declaration, not a second copy of it: a hand-restated column
    // list agrees with the contract only by coincidence.
    proxiima_core::SpiiceRegistry::new()
        .freeze_or_panic_for_tests()
        .search_projections()
        .iter()
        .find(|projection| projection.schema_id.as_str() == "core/agent-note-v1")
        .expect("core/agent-note-v1 is a search surface")
        .clone()
}

fn search_req(owner: OwnerId) -> MemorySearchRequest {
    MemorySearchRequest {
        read_owners: vec![owner],
        kind: Some(EntityKind::Fact),
        ..MemorySearchRequest::matching(
            proxiima_core::verbs::query::MemorySearchScope::Owner(owner),
            "needle".into(),
            SearchMode::Lexical,
            8,
        )
    }
}

fn unit_values(dim: EmbeddingDim) -> Vec<f32> {
    let mut values = vec![0.0; dim.width()];
    values[0] = 1.0;
    values
}

/// How many decoy notes the plan pin needs: enough that walking them all
/// is visibly the worse plan.
const CORPUS_ROWS: i32 = 4_000;

/// Seed `rows` notes for `owner` containing `term`, each with its
/// admission and projection row.
///
/// Three statements, not one: `memory_align_head` is a BEFORE INSERT trigger
/// that reads `memory_head` back, and every CTE of one statement reads the
/// same snapshot, so heads written in a sibling CTE are invisible to it.
/// `agent_note_v1_declared_by_memory` reads `memory` back the same way, so
/// the admissions need a statement of their own too. The projection rows
/// ride along with the sidecars, because referential integrity is an AFTER
/// trigger.
pub(super) async fn seed_projection_corpus(
    pool: &sqlx::PgPool,
    owner: OwnerId,
    term: &str,
    rows: i32,
) -> Result<(), Box<dyn std::error::Error>> {
    let owner_id = owner.into_inner();
    create_user(pool, owner.as_user()).await?;
    // Raw INSERT on purpose: bulk volume, thousands of notes in a few statements.
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         SELECT uuidv7(), 'fact', 'core/agent-note-v1', $1, uuidv7()
           FROM generate_series(1, $2)",
    )
    .bind(owner_id)
    .bind(rows)
    .execute(pool)
    .await?;
    // The stamp and the rows it promises land in one transaction. Take the
    // coarse table locks so bulk seeding (>256 rows) does not exhaust
    // `max_locks_per_transaction` with one advisory lock per row.
    let mut stamped = pool.begin().await?;
    sqlx::query("LOCK TABLE proxiima_core.memory, proxiima_core.goal IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *stamped)
        .await?;
    // Raw INSERT on purpose: bulk volume.
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
         SELECT h.handle, h.t, 'fact', $1, 'core/agent-note-v1',
                ARRAY['proxiima_core.agent_note_v1'], uuid_extract_timestamp(h.t), '00000000-0000-0000-0000-000000000509'::uuid, NULL
           FROM proxiima_core.memory_head h
          WHERE h.owner_id = $1
            AND NOT EXISTS (SELECT 1 FROM proxiima_core.memory m WHERE m.t = h.t)",
    )
    .bind(owner_id)
    .execute(&mut *stamped)
    .await?;
    // Raw INSERT on purpose: bulk volume.
    sqlx::query(
        "WITH ids AS MATERIALIZED (
             SELECT m.t, row_number() OVER (ORDER BY m.t) AS n
               FROM proxiima_core.memory m
              WHERE m.owner_id = $1
                AND m.sidecar_tables @> ARRAY['proxiima_core.agent_note_v1']
                AND NOT EXISTS (
                        SELECT 1 FROM proxiima_core.agent_note_v1 s WHERE s.t = m.t)
         ), notes AS (
             INSERT INTO proxiima_core.agent_note_v1 (t, note_id, title, body, tags)
             SELECT t, uuidv7(), $2 || ' ' || n, $2 || ' body ' || n, '{}' FROM ids
             RETURNING t
         )
         INSERT INTO proxiima_core.projection (memory_id, schema_id, owner_id, search_tsv)
         SELECT t, 'core/agent-note-v1', $1,
                to_tsvector('english', $2 || ' title ' || $2 || ' body ' || n)
           FROM ids",
    )
    .bind(owner_id)
    .bind(term)
    .execute(&mut *stamped)
    .await?;
    stamped.commit().await?;
    Ok(())
}

/// The first plan node scanning `relation`, or `None`.
fn scan_of(plan: &serde_json::Value, relation: &str) -> Option<serde_json::Value> {
    match plan {
        serde_json::Value::Array(items) => items.iter().find_map(|item| scan_of(item, relation)),
        serde_json::Value::Object(node) => {
            if node
                .get("Relation Name")
                .and_then(serde_json::Value::as_str)
                == Some(relation)
            {
                return Some(plan.clone());
            }
            node.values().find_map(|value| scan_of(value, relation))
        }
        _ => None,
    }
}

/// Whether the plan scans `relation` sequentially anywhere.
fn seq_scans(plan: &serde_json::Value, relation: &str) -> bool {
    match plan {
        serde_json::Value::Array(items) => items.iter().any(|item| seq_scans(item, relation)),
        serde_json::Value::Object(node) => {
            let text = |key: &str| node.get(key).and_then(serde_json::Value::as_str);
            (text("Node Type") == Some("Seq Scan") && text("Relation Name") == Some(relation))
                || node.values().any(|value| seq_scans(value, relation))
        }
        _ => false,
    }
}

/// Everything one plan node says it narrows on, whichever way the planner
/// chose to spell it. The declaration's claim is that the owner reaches
/// candidate selection at all — `MemoryFirstNestedLoop` explicitly does NOT
/// claim the composite index, which is the probe-measured point of it — so
/// an `Index Cond` and a `Filter` both satisfy it and the pin must not
/// prefer one.
fn predicates(node: &serde_json::Value) -> String {
    ["Index Cond", "Filter", "Recheck Cond"]
        .iter()
        .filter_map(|key| node.get(*key).and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `Index Cond` of the first scan of `index` in an
/// `EXPLAIN (FORMAT JSON)` tree, or `None` when the plan never reaches it.
fn gin_index_cond(plan: &serde_json::Value, index: &str) -> Option<String> {
    match plan {
        serde_json::Value::Array(items) => {
            items.iter().find_map(|item| gin_index_cond(item, index))
        }
        serde_json::Value::Object(node) => {
            if node.get("Index Name").and_then(serde_json::Value::as_str) == Some(index) {
                return Some(
                    node.get("Index Cond")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
            node.values().find_map(|value| gin_index_cond(value, index))
        }
        _ => None,
    }
}

fn assert_plan_names(plan: &serde_json::Value, needle: &str) {
    let rendered = plan.to_string();
    assert!(
        rendered.contains(needle),
        "expected {needle} in plan:\n{rendered}"
    );
}

/// Tiny corpora walk `memory_t_key` and filter `origins &&`; a large
/// one can pick `memory_origins_gin`. Either is an index on `memory`.
fn assert_origin_overlap_index(plan: &serde_json::Value, label: &str) {
    let rendered = plan.to_string();
    assert!(
        rendered.contains("memory_origins_gin") || rendered.contains("memory_t_key"),
        "{label} must index memory for origins overlap; plan:\n{rendered}"
    );
}

#[tokio::test]
async fn hot_path_plans_use_expected_indexes() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let leaf_id = TestNote::new("Needle compass title", "needle body")
            .create(&pg, owner)
            .await?
            .memory_id;
        let leaf = leaf_id.into_inner();
        let child = TestMemory::fact()
            .kind(MemoryKind::Abstraction)
            .references(vec![EdgeEndpoint::memory(proxiima_core::MemoryKind::Fact, leaf_id)])
            .create(&pg, owner)
            .await?
            .memory_id
            .into_inner();
        create_embedding(&pg, owner, leaf_id, "test-embed", 1).await?;
        enqueue_embedding_job(&pg, owner, leaf, "test-embed").await?;
        // Both predicates must be selective: our large corpus does not
        // match the word, while the neighbour's large corpus does. An
        // owner-only scan through the tag GIN would visit our whole corpus.
        seed_projection_corpus(pool, owner, "haystack", CORPUS_ROWS).await?;
        let neighbour = OwnerId::from(UserId::new(Uuid::now_v7()));
        // The staged query's broader OR must also be selective: it matches
        // a quarter of the neighbour's notes and only the caller's leaf.
        seed_projection_corpus(pool, neighbour, "needle", CORPUS_ROWS * 3 / 4).await?;
        seed_projection_corpus(pool, neighbour, "needle compass harbor", CORPUS_ROWS / 4).await?;
        // Flush GIN pending lists before comparing settled read paths.
        sqlx::query("VACUUM (ANALYZE) proxiima_core.projection")
            .execute(pool)
            .await?;
        sqlx::raw_sql("ANALYZE proxiima_core.agent_note_v1;
             ANALYZE proxiima_core.projection;
             ANALYZE proxiima_core.memory;
             ANALYZE proxiima_core.memory_head;
             ANALYZE proxiima_core.embeddings;
             ANALYZE proxiima_core.embedding_jobs")
        .execute(pool)
        .await?;

        let owner_ids = vec![owner.into_inner()];
        let req = search_req(owner);
        let like = proxiima_core::verbs::query::like_pattern(req.query.as_deref().expect("query fixture"));
        let projection = note_projection();
        let schema_ids = vec![projection.schema_id.as_str()];

        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SET LOCAL enable_sort = off")
            .execute(&mut *tx)
            .await?;

        // ONE statement for the spiice. `schema_id` is a row predicate now
        // (`= ANY($8)`), and the LIKE pattern is not bound at all — which
        // renumbered every placeholder that followed it.
        let lexical = ranked_projection_sql_for_tests(&[&projection], &req, true)?;
        let lexical_explain = explain_json(lexical);
        let plan: serde_json::Value = sqlx::query_scalar(lexical_explain)
            .bind(&req.query)
            .bind(20_i64)
            .bind(None::<Vec<String>>)
            .bind(None::<time::OffsetDateTime>)
            .bind(None::<time::OffsetDateTime>)
            .bind(None::<Uuid>)
            .bind(&owner_ids)
            .bind(&schema_ids)
            .bind(true)
            .bind(true)
            .bind(None::<&str>)
            .bind(false)
            .bind(None::<time::OffsetDateTime>)
            .bind(None::<time::OffsetDateTime>)
            .fetch_one(&mut *tx)
            .await?;
        let lexical_plan = plan.to_string();
        // The composite `gin(owner_id, search_tsv)` is the whole reason the
        // projection carries `owner_id`: both halves of the predicate are on
        // one relation, so one index scan answers "this owner's rows that
        // match this query" — where a sidecar-local tsvector GIN would have to
        // reach the owner through a join to `memory`.
        // Naming the index is not enough. A multicolumn GIN is searchable
        // on any SUBSET of its columns, so `core_projection_owner_tsv_gin`
        // shows up in the plan even with no owner predicate at all — as a
        // tsvector-only scan that walks every owner's postings and filters
        // afterwards. What has to hold is that `owner_id` is an INDEX
        // condition, which is true only while the owner is a predicate on
        // `p` itself rather than reached through a join.
        let index_cond = gin_index_cond(&plan, "core_projection_owner_tsv_gin").unwrap_or_else(
            || panic!("the ranked arm must reach the projection's composite GIN; plan:\n{lexical_plan}"),
        );
        assert!(
            index_cond.contains("owner_id"),
            "the composite GIN must index on owner_id, not filter on it afterwards; \
             index cond was `{index_cond}`; plan:\n{lexical_plan}"
        );
        assert!(
            index_cond.contains("search_tsv") && index_cond.contains("@@"),
            "the composite GIN must apply the text condition; \
             index cond was `{index_cond}`; plan:\n{lexical_plan}"
        );
        assert!(
            !lexical_plan.contains("agent_note_v1_search_tsv_gin"),
            "the per-sidecar tsvector index is gone; plan:\n{lexical_plan}"
        );
        // Both relevance stages of the migrated function read the same
        // composite GIN with the owner in its index condition, one with the
        // exact query and one with the rescue query. Recency can also
        // read an owner/schema range in newest-first order.
        let projections = [projection.clone()];
        let [exact, rescue, _] = staged_candidate_sql_for_tests(&projections)?;
        for stage in [exact, rescue] {
            let plan: serde_json::Value = sqlx::query_scalar(explain_json(stage))
                .bind("compass harbor")
                .bind(20_i64)
                .bind(None::<Vec<String>>)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<Uuid>)
                .bind(&owner_ids)
                .bind(&schema_ids)
                .bind(true)
                .bind(true)
                .bind(Some("fact"))
                .bind(false)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<time::OffsetDateTime>)
                .bind("compass & harbor")
                .bind("compass | harbor")
                .bind("{compass,harbor}")
                .fetch_one(&mut *tx)
                .await?;
            let index_cond = gin_index_cond(&plan, "core_projection_owner_tsv_gin")
                .unwrap_or_else(|| panic!("a lexical stage must reach the composite GIN; plan:\n{plan}"));
            assert!(
                index_cond.contains("owner_id")
                    && index_cond.contains("search_tsv")
                    && index_cond.contains("@@"),
                "a lexical stage must index the owner and the text condition; \
                 index cond was `{index_cond}`; plan:\n{plan}"
            );
        }

        // The admit-side restriction reaches both `memory` and `memory_head`,
        // and on a corpus this size it reaches them by index.  `HeadsOnly` is
        // the request shape above and the tool default, and putting the
        // restriction on the candidate side is only worth doing if reaching
        // the head is cheap.
        //
        // What this pin does NOT assert is the join STRATEGY. Rejecting
        // `Hash Join` outright, on the ground that it "would build over every
        // head in the deployment", forbids the plan that wins at scale: at
        // 25 000 heads the hash join runs in 51.5 ms against the nested loop's
        // 85.8 ms. The nested loop is right for the small corpus here and for
        // the sparse case the overfetch window is designed around; the hash
        // join is right once the candidate set is large. Both are correct plans
        // over the same indexes, and choosing between them is the planner's job
        // with statistics this test does not have. So: assert the index names
        // when the shape IS a nested loop, and let the planner have the other
        // shape.
        //
        // The cost the restriction actually adds is documented on
        // `admit_side_restriction`: one probe per MATCHING row rather than
        // per returned candidate, measured at +51% on 50 000 matching rows.
        let nested_loop = lexical_plan.contains("\"Node Type\":\"Nested Loop\"");
        let head = scan_of(&plan, "memory_head")
            .unwrap_or_else(|| panic!("HeadsOnly must reach memory_head; plan:\n{lexical_plan}"));
        let memory = scan_of(&plan, "memory")
            .unwrap_or_else(|| panic!("the admit-side restriction joins memory; plan:\n{lexical_plan}"));
        if nested_loop {
            assert_eq!(
                head.get("Index Name").and_then(serde_json::Value::as_str),
                Some("memory_head_pkey"),
                "the head lookup rides the handle primary key; plan:\n{lexical_plan}"
            );
            assert_eq!(
                memory.get("Index Name").and_then(serde_json::Value::as_str),
                Some("memory_t_key"),
                "…and reaches the memory row on its unique `t`; plan:\n{lexical_plan}"
            );
        }
        // There is deliberately no `else` arm. "Neither table may be read by a
        // sequential scan under any join strategy" is false by the same
        // measurement — the hash plan reads BOTH by seq scan (Hash Join over
        // Seq Scan memory + Seq Scan memory_head, with the projection on a
        // bitmap scan; measured at 55.1 ms). Such an arm would be green only
        // because this corpus plans a nested loop, and dead code asserting
        // something the plan it permits would fail. Two tables in the plan, and
        // the index names when the shape is a nested loop, is what this test
        // actually knows.

        // The substring arm plans as the nested loop it DECLARES.
        //
        // `MemoryFirstNestedLoop` is a claim about a plan: drive
        // `proxiima_core.memory` on the owner index, probe the sidecar by
        // `t`, filter `LIKE` on an already-fetched row. The alternative — a
        // sidecar-first scan — is what the declaration's `why` records as a
        // probe-measured regression, and it is what a missing owner
        // predicate would silently produce. No trigram index exists on a
        // core sidecar, deliberately: an indexed sidecar-first scan would be a
        // candidate source carrying no `owner_id`.
        let substring = substring_sql_for_tests(&[&projection], &req)?;
        let substring_explain = explain_json(substring);
        let plan: serde_json::Value = sqlx::query_scalar(substring_explain)
            .bind(&like)
            .bind(20_i64)
            .bind(None::<Vec<String>>)
            .bind(None::<time::OffsetDateTime>)
            .bind(None::<time::OffsetDateTime>)
            .bind(None::<Uuid>)
            .bind(&owner_ids)
            .bind(&schema_ids)
            .bind(true)
            .bind(true)
            .bind(None::<&str>)
            .bind(false)
            .bind(None::<time::OffsetDateTime>)
            .bind(None::<time::OffsetDateTime>)
            .fetch_one(&mut *tx)
            .await?;
        let substring_plan = plan.to_string();
        assert!(
            substring_plan.contains("\"Node Type\":\"Nested Loop\""),
            "MemoryFirstNestedLoop is a claim about a plan; plan:\n{substring_plan}"
        );
        assert!(
            !substring_plan.contains("\"Node Type\":\"Seq Scan\""),
            "no sequential scan of a sidecar in the substring arm; plan:\n{substring_plan}"
        );
        let memory_scan = scan_of(&plan, "memory")
            .unwrap_or_else(|| panic!("the arm must drive from memory; plan:\n{substring_plan}"));
        assert!(
            predicates(&memory_scan).contains("owner_id"),
            "the owner must narrow candidates on `memory`, not only at admit; \
             memory node was `{memory_scan}`"
        );
        assert!(
            predicates(&memory_scan).contains("schema_id"),
            "the narrowed schema set must reach the scan; memory node was `{memory_scan}`"
        );
        let sidecar_scan = scan_of(&plan, "agent_note_v1").unwrap_or_else(|| {
            panic!("the arm must probe the sidecar; plan:\n{substring_plan}")
        });
        assert_eq!(
            sidecar_scan.get("Index Name").and_then(|v| v.as_str()),
            Some("agent_note_v1_pkey"),
            "the sidecar is PROBED by t, not scanned — that is the second half of \
             `MemoryFirstNestedLoop`; sidecar node was `{sidecar_scan}`"
        );

        sqlx::raw_sql(set_hnsw_search_sql_for_tests(
            &proxiima_storage_pg::PgTuning::default(),
        ))
        .execute(&mut *tx)
        .await?;
        // Every width lane is served by its own partial HNSW index: the
        // statement spells the lane's expression and a literal `dim = N`,
        // so the planner proves the index predicate under any plan. A walk runs
        // without sorting too, and asks for as many chunks as it may read.
        for dim in EmbeddingDim::ALL {
            let semantic = proxiima_storage_pg::vector_index::candidate_scan_sql_for_tests(dim);
            let semantic_explain = explain_json(semantic);
            let lane_plan: serde_json::Value =
                sqlx::query_scalar(semantic_explain)
                    .bind(&owner_ids)
                    .bind("test-embed")
                    .bind(pgvector::Vector::from(unit_values(dim)))
                    .bind(proxiima_core::ledger!(Proxiima.Search.semanticScanCap))
                    .bind(true)
                    .bind(&schema_ids)
                    .bind(Some("fact"))
                    .bind(None::<Uuid>)
                    .bind(None::<Uuid>)
                    .bind(None::<time::OffsetDateTime>)
                    .bind(None::<time::OffsetDateTime>)
                    .fetch_one(&mut *tx)
                    .await?;
            assert_plan_names(&lane_plan, &format!("embeddings_hnsw_d{}", dim.width()));
        }
        let semantic_admission = semantic_candidate_admission_sql_for_tests(
            &req,
            std::slice::from_ref(&projection),
        )?;
        let explain = explain_json(semantic_admission);
        let plan: serde_json::Value = sqlx::query_scalar(explain)
            .bind(vec![leaf])
            .bind(&owner_ids)
            .bind(Some("fact"))
            .bind(None::<&str>)
            .bind(None::<time::OffsetDateTime>)
            .bind(None::<time::OffsetDateTime>)
            .bind(vec![leaf])
            .bind(&schema_ids)
            .fetch_one(&mut *tx)
            .await?;
        let projection_scan = scan_of(&plan, "projection")
            .unwrap_or_else(|| panic!("semantic admission must probe participating schemas; plan:\n{plan}"));
        assert!(
            predicates(&projection_scan).contains("schema_id"),
            "the participating schema set must narrow semantic admission; plan:\n{plan}"
        );

        let admit = search_admit_sql_for_tests(true);
        let admit_explain = explain_json(admit);
        let plan: serde_json::Value = sqlx::query_scalar(admit_explain)
            .bind(vec![child])
            .bind(&owner_ids)
            .bind(None::<String>)
            .bind(None::<String>)
            .bind(None::<time::OffsetDateTime>)
            .bind(None::<time::OffsetDateTime>)
            .fetch_one(&mut *tx)
            .await?;
        assert!(
            plan.to_string().contains("memory_head") || plan.to_string().contains("memory_pkey"),
            "admit HeadsOnly must join through a memory index; plan:\n{plan}"
        );

        let mut page = QueryRequest::readable();
        page.schema_id = Some(SchemaId::new("core/agent-note-v1".into()));
        page.entity_kind = Some(EntityKind::Fact);
        page.limit = 20;
        let heads = memory_page_sql_for_tests(&page)?;
        let heads_explain = explain_json(heads);
        let plan: serde_json::Value = sqlx::query_scalar(heads_explain)
            .bind(&owner_ids)
            .bind("core/agent-note-v1")
            .fetch_one(&mut *tx)
            .await?;
        let heads_plan = plan.to_string();
        // Any index ON `memory_head`, not a named one. Which of
        // `memory_head_owner_schema_idx`, `memory_head_owner_kind_idx` and
        // `memory_head_pkey` the planner picks is a function of the
        // corpus's shape, and this assertion is about the access path, not
        // about the planner's choice among equally indexed ones. Naming a
        // subset makes the pin fail as soon as the fixture grows.
        assert!(
            heads_plan.contains("\"Index Name\":\"memory_head"),
            "heads page must index memory_head; plan:\n{heads_plan}"
        );

        for scope in proxiima_core::EdgeScope::ALL {
            let ancestor_explain = explain_json(ancestor_hop_sql_for_tests(scope));
            let plan: serde_json::Value = sqlx::query_scalar(ancestor_explain)
                .bind(vec![child])
                .bind(&owner_ids)
                .bind(None::<Uuid>)
                .bind(None::<Uuid>)
                .bind(20_i64)
                .fetch_one(&mut *tx)
                .await?;
            assert!(
                plan.to_string().contains("memory_t_key") || plan.to_string().contains("Index Scan"),
                "ancestor hop ({scope:?}) must use memory.t; plan:\n{plan}"
            );

            let descendant_explain = explain_json(descendant_hop_sql_for_tests(scope));
            let plan: serde_json::Value = sqlx::query_scalar(descendant_explain)
                .bind(vec![leaf])
                .bind(&owner_ids)
                .bind(None::<Uuid>)
                .bind(None::<Uuid>)
                .bind(20_i64)
                .fetch_one(&mut *tx)
                .await?;
            assert_origin_overlap_index(&plan, &format!("descendant hop ({scope:?})"));
            if scope == proxiima_core::EdgeScope::Structural {
                assert!(
                    !plan.to_string().contains("reads"),
                    "structural descendant hop must not touch reads index; plan:\n{plan}"
                );
            }
        }

        let inbound = inbound_pin_sql_for_tests(
            SupersessionStatus::HeadsOnly,
            proxiima_core::InboundPinFilter::Only(EdgeKind::Origin),
            PinTargetKind::Memory,
        );
        let inbound_explain = explain_json(inbound);
        let plan: serde_json::Value = sqlx::query_scalar(inbound_explain)
            .bind(vec![leaf])
            .bind(&owner_ids)
            .bind(None::<Uuid>)
            .bind(20_i64)
            .fetch_one(&mut *tx)
            .await?;
        assert_origin_overlap_index(&plan, "inbound origin");

        let inbound_structural = inbound_pin_sql_for_tests(
            SupersessionStatus::HeadsOnly,
            proxiima_core::InboundPinFilter::Scope(proxiima_core::EdgeScope::Structural),
            PinTargetKind::Memory,
        );
        let inbound_structural_explain = explain_json(inbound_structural);
        let plan: serde_json::Value = sqlx::query_scalar(inbound_structural_explain)
            .bind(vec![leaf])
            .bind(&owner_ids)
            .bind(None::<Uuid>)
            .bind(20_i64)
            .fetch_one(&mut *tx)
            .await?;
        assert_origin_overlap_index(&plan, "inbound structural");
        assert!(
            !plan.to_string().contains("reads"),
            "structural inbound must not touch reads index; plan:\n{plan}"
        );

        let claim_explain = explain_json(claim_embedding_jobs_sql_for_tests());
        let plan: serde_json::Value = sqlx::query_scalar(claim_explain)
            .bind(32_i64)
            .bind(&owner_ids)
            .bind(Vec::<Uuid>::new())
            .bind(Vec::<String>::new())
            .bind(Vec::<i16>::new())
            .fetch_one(&mut *tx)
            .await?;
        assert_plan_names(&plan, "embedding_jobs_pending_claim_idx");

        // The natural-key admit. `core/agent-note-v1` is the only core
        // contract declaring `natural_key_columns`, and every admission of a
        // note resolves its series through this statement before it writes.
        // It is a WRITE-path read, which is why it never showed up here
        // before: the file guards hot reads, and this one hides inside an
        // ingest.
        //
        // Without `idx_agent_note_v1_nk` the sidecar is reachable only by its
        // primary key, so the planner inverts the join — walk the owner's
        // `memory`, probe `agent_note_v1` by `t`, filter `note_id` after the
        // fact — and the cost of admitting one note grows with everything the
        // owner has ever stored.
        let note_key = Uuid::now_v7();
        let mut nk_explain = explain_owned_head_handle_for_tests(
            owner,
            &projection.schema_id,
            "proxiima_core.agent_note_v1",
            "t",
            &[("note_id", SidecarAtom::Uuid(note_key))],
        )?;
        let plan: serde_json::Value = nk_explain
            .build_query_scalar()
            .fetch_one(&mut *tx)
            .await?;
        let nk_plan = plan.to_string();
        assert_plan_names(&plan, "idx_agent_note_v1_nk");
        // Naming the index is not enough: it has to carry `note_id` as the
        // index condition. A plan that reaches the index and then filters is
        // the same walk wearing a different name.
        let nk_scan = scan_of(&plan, "agent_note_v1").unwrap_or_else(|| {
            panic!("the natural-key admit must touch agent_note_v1; plan:\n{nk_plan}")
        });
        let cond = nk_scan
            .get("Index Cond")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        assert!(
            cond.contains("note_id"),
            "the natural key must be the index condition, not a post-filter; \
             cond was `{cond}`, filter was `{}`; plan:\n{nk_plan}",
            predicates(&nk_scan)
        );

        tx.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("hot-path EXPLAIN failed");
}

/// Owners beside the reader, and the notes each of them holds: a store in
/// which the reader's heads are a small part of `memory_head`.
const NEIGHBOURS: usize = 300;
const NEIGHBOUR_NOTES: i32 = 100;
/// The reader's notes, and how many of them have a 384-wide embedding: a
/// part, as when only some memories are embedded in a space.
const READER_NOTES: i32 = 3_000;
const READER_EMBEDDED: i64 = 300;
/// The reader's notes one search admission checks at once.
const ADMIT_BATCH: i64 = 256;

/// Seed `notes` notes, with their admissions and projection rows, for each
/// owner, and embed `embeddings` of the `embedded` owner's notes.
async fn seed_owners_corpus(
    pool: &sqlx::PgPool,
    owners: &[(Uuid, i32)],
    embedded: Uuid,
    embeddings: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let (ids, notes): (Vec<Uuid>, Vec<i32>) = owners.iter().copied().unzip();
    let mut tx = pool.begin().await?;
    // A test server commits asynchronously, and VACUUM marks a page
    // all-visible only once its rows' commit record is flushed.
    sqlx::query("SET LOCAL synchronous_commit = on")
        .execute(&mut *tx)
        .await?;
    // One coarse lock instead of one advisory lock per memory.
    sqlx::query("LOCK TABLE proxiima_core.memory, proxiima_core.goal IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    // Raw INSERTs on purpose: bulk volume for a plan-shape test. One
    // statement per table, because `memory_align_head` reads the head back
    // and a statement's CTEs share one snapshot (see `seed_projection_corpus`).
    sqlx::query(
        "INSERT INTO proxiima_core.owners (owner_id, kind)
         SELECT owner_id, 'personal' FROM unnest($1::uuid[]) owner_id",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         SELECT uuidv7(), 'fact', 'core/agent-note-v1', o.owner_id, uuidv7()
           FROM unnest($1::uuid[], $2::int[]) AS o(owner_id, notes),
                generate_series(1, o.notes)",
    )
    .bind(&ids)
    .bind(&notes)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
         SELECT h.handle, h.t, 'fact', h.owner_id, 'core/agent-note-v1',
                ARRAY['proxiima_core.agent_note_v1'], uuid_extract_timestamp(h.t),
                '00000000-0000-0000-0000-000000000509'::uuid, NULL
           FROM proxiima_core.memory_head h
          WHERE h.owner_id = ANY($1::uuid[])",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "WITH ids AS MATERIALIZED (
             SELECT m.t, m.owner_id, row_number() OVER (ORDER BY m.t) AS n
               FROM proxiima_core.memory m
              WHERE m.owner_id = ANY($1::uuid[])
         ), notes AS (
             INSERT INTO proxiima_core.agent_note_v1 (t, note_id, title, body, tags)
             SELECT t, uuidv7(), 'needle ' || n, 'needle body ' || n, '{}' FROM ids
             RETURNING t
         )
         INSERT INTO proxiima_core.projection (memory_id, schema_id, owner_id, search_tsv)
         SELECT t, 'core/agent-note-v1', owner_id,
                to_tsvector('english', 'needle title needle body ' || n)
           FROM ids",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_heads
             (entity_id, model_id, embedding_version, owner_id, dim)
         SELECT t, 'test-embed', 1, owner_id, 384
           FROM proxiima_core.memory WHERE owner_id = $1
          ORDER BY t LIMIT $2",
    )
    .bind(embedded)
    .bind(embeddings)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.embeddings
             (entity_id, model_id, embedding_version, owner_id, dim, chunk_ordinal, vec)
         SELECT h.entity_id, h.model_id, 1, h.owner_id, h.dim, 0,
                (SELECT array_agg(random()::real) FROM generate_series(1, 384)
                  WHERE h.entity_id IS NOT NULL)::public.vector
           FROM proxiima_core.embedding_heads h WHERE h.owner_id = $1",
    )
    .bind(embedded)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// How a plan reaches `memory_head`: each scan's node type, the condition
/// its index is searched with, and its filter.
fn head_scans(plan: &serde_json::Value) -> Vec<(String, String, String)> {
    match plan {
        serde_json::Value::Array(items) => items.iter().flat_map(head_scans).collect(),
        serde_json::Value::Object(node) => {
            let text = |key: &str| {
                node.get(key)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let mut scans: Vec<(String, String, String)> =
                node.values().flat_map(head_scans).collect();
            if text("Relation Name") == "memory_head" {
                let cond = [text("Index Cond"), text("Recheck Cond")].join(" ");
                scans.push((text("Node Type"), cond, text("Filter")));
            }
            scans
        }
        _ => Vec::new(),
    }
}

/// The search candidate statements and search admission check a candidate's
/// physical head among its own owner's heads, by index (#693, #704), in a
/// store of many owners with the planner's default costs.
///
/// A head shares its memory's owner, so the lookup names the owner, and
/// `(owner_id, t)` answers it from the owner's part of the index. A lookup by
/// `handle` alone is a heap probe per candidate into the whole table's heads.
/// The candidate statements run as the candidate functions run them: as
/// `proxiima_search`, under the reader's owner scope; admission runs on the
/// runtime role under that scope.
#[tokio::test]
async fn candidate_head_checks_read_the_owners_heads() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let reader = Uuid::now_v7();
        let mut owners = vec![(reader, READER_NOTES)];
        owners.extend((0..NEIGHBOURS).map(|_| (Uuid::now_v7(), NEIGHBOUR_NOTES)));
        seed_owners_corpus(pool, &owners, reader, READER_EMBEDDED).await?;
        sqlx::raw_sql(
            "VACUUM (ANALYZE) proxiima_core.memory_head, proxiima_core.memory,
                 proxiima_core.projection, proxiima_core.agent_note_v1,
                 proxiima_core.embeddings, proxiima_core.embedding_heads",
        )
        .execute(pool)
        .await?;

        let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
        let projections = registry.search_projections();
        let schema_ids: Vec<&str> = projections
            .iter()
            .map(|projection| projection.schema_id.as_str())
            .collect();
        // What the exact scores and admission check: a few hundred hits.
        let batch: Vec<Uuid> = sqlx::query_scalar(
            "SELECT t FROM proxiima_core.memory WHERE owner_id = $1 ORDER BY t LIMIT $2",
        )
        .bind(reader)
        .bind(ADMIT_BATCH)
        .fetch_all(pool)
        .await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL ROLE proxiima_search")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "SELECT set_config('app.proxiima_scope', 'owner', true),
                    set_config('app.owner', $1, true),
                    set_config('app.read_abstraction', $1, true),
                    set_config('app.read_perspective', $1, true),
                    set_config('app.read_goal', $1, true)",
        )
        .bind(format!("{{{reader}}}"))
        .execute(&mut *tx)
        .await?;

        let mut plans = Vec::new();
        for (label, statement, memories) in [
            (
                "vector candidates",
                proxiima_storage_pg::vector_index::candidate_scan_sql_for_tests(EmbeddingDim::D384),
                None,
            ),
            (
                "exact vector scores",
                proxiima_storage_pg::vector_index::exact_scores_sql_for_tests(EmbeddingDim::D384),
                Some(&batch),
            ),
        ] {
            let plan: serde_json::Value = sqlx::query_scalar(explain_json(statement))
                .bind(vec![reader])
                .bind("test-embed")
                .bind(pgvector::Vector::from(unit_values(EmbeddingDim::D384)))
                .bind(20_i64)
                .bind(true)
                .bind(&schema_ids)
                .bind(Some("fact"))
                .bind(None::<Uuid>)
                .bind(None::<Uuid>)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<time::OffsetDateTime>)
                .bind(memories)
                .fetch_one(&mut *tx)
                .await?;
            plans.push((label, plan));
        }
        let [exact, rescue, merged] = staged_candidate_sql_for_tests(projections)?;
        for (label, statement) in [
            ("exact lexical stage", exact),
            ("rescue lexical stage", rescue),
            ("recency lexical statement", merged),
        ] {
            let plan: serde_json::Value = sqlx::query_scalar(explain_json(statement))
                .bind("needle 12")
                .bind(20_i64)
                .bind(None::<Vec<String>>)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<Uuid>)
                .bind(vec![reader])
                .bind(&schema_ids)
                .bind(true)
                .bind(true)
                .bind(Some("fact"))
                .bind(false)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<time::OffsetDateTime>)
                .bind("needl & 12")
                .bind("needl | 12")
                .bind("{needl,12}")
                .fetch_one(&mut *tx)
                .await?;
            plans.push((label, plan));
        }
        for (label, statement, query) in [
            (
                "single-pass lexical candidates",
                ranked_candidate_sql_for_tests(projections, false)?,
                "needle".to_owned(),
            ),
            (
                "substring candidates",
                substring_candidate_sql_for_tests(projections, false)?,
                proxiima_core::verbs::query::like_pattern("needle 12"),
            ),
        ] {
            let plan: serde_json::Value = sqlx::query_scalar(explain_json(statement))
                .bind(query)
                .bind(20_i64)
                .bind(None::<Vec<String>>)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<Uuid>)
                .bind(vec![reader])
                .bind(&schema_ids)
                .bind(false)
                .bind(true)
                .bind(Some("fact"))
                .bind(false)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<time::OffsetDateTime>)
                .fetch_one(&mut *tx)
                .await?;
            plans.push((label, plan));
        }
        tx.rollback().await?;

        // Admission runs on the runtime role under the reader's owner scope.
        let runtime = pg.clone_pool_for_backend();
        let mut tx = begin_owner_transaction(
            &runtime,
            &owner_scope_for_tests(&[OwnerId::from(UserId::new(reader))]),
        )
        .await?;
        let mut admit = SqlText::new("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) ");
        admit.push_text(&search_admit_sql_for_tests(true));
        let plan: serde_json::Value = sqlx::query_scalar(admit)
            .bind(&batch)
            .bind(vec![reader])
            .bind(None::<String>)
            .bind(None::<String>)
            .bind(None::<time::OffsetDateTime>)
            .bind(None::<time::OffsetDateTime>)
            .fetch_one(&mut *tx)
            .await?;
        tx.rollback().await?;
        assert_eq!(
            plan[0]["Plan"]["Actual Rows"].as_f64(),
            Some(f64::from(u32::try_from(batch.len())?)),
            "admission admits every head of the batch; plan:\n{plan}"
        );
        assert_eq!(
            head_scans(&plan).len(),
            1,
            "a heads-only admission probes the head once per hit, the flag \
             reads what the filter found; plan:\n{plan}"
        );
        plans.push(("search admission", plan));

        for (label, plan) in plans {
            let scans = head_scans(&plan);
            assert!(
                !scans.is_empty(),
                "the {label} check the head of a heads-only request; plan:\n{plan}"
            );
            for (node, cond, filter) in scans {
                // A probe per candidate is searched on the candidate's owner
                // and version; owner row security already narrows every scan
                // to the reader's owners, so an owner condition alone would
                // still read all of them per candidate. A scan of the heads
                // once, for a hashed check, is narrowed to the reader's owners.
                let probe = format!("{cond} {filter}").contains("memory.");
                let searched = if probe {
                    cond.contains("owner_id = memory.owner_id") && cond.contains("t = memory.t")
                } else {
                    node != "Seq Scan" && cond.contains("owner_id")
                };
                assert!(
                    searched,
                    "the {label} must reach memory_head by an index searched on the \
                     owner, not by `{node}` on `{cond}` filtering `{filter}`; plan:\n{plan}"
                );
            }
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("candidate head-check EXPLAIN failed");
}

/// Notes only the rescue query of `alpha beta` matches…
const RESCUE_ONLY_NOTES: i32 = 4_000;
/// …and notes its exact query matches: more than one window.
const EXACT_NOTES: i32 = 40;
/// The window the lexical candidate function is asked for.
const LEXICAL_WINDOW: i64 = 20;

/// Rows the transaction has read from the core tables so far, by sequential
/// scan or through an index. Catalog lookups are not user tables, so a cache
/// reset on the shared server does not move it.
async fn core_tuples_read(tx: &mut sqlx::PgConnection) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE(sum(seq_tup_read + COALESCE(idx_tup_fetch, 0)), 0)::bigint
           FROM pg_stat_xact_user_tables
          WHERE schemaname = 'proxiima_core'",
    )
    .fetch_one(tx)
    .await
}

/// In relevance order, exact matches that fill the window end the lexical
/// search: the function reads none of the rows only its rescue query
/// matches, a fraction of the rows the single pass, which ranked every match
/// of either query, reads for the same request. Run as `proxiima_search`
/// under the reader's owner scope, as the function runs.
#[tokio::test]
async fn exact_matches_that_fill_the_window_end_the_lexical_search() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let reader = OwnerId::from(UserId::new(Uuid::now_v7()));
        seed_projection_corpus(pool, reader, "alpha", RESCUE_ONLY_NOTES).await?;
        seed_projection_corpus(pool, reader, "alpha beta", EXACT_NOTES).await?;
        sqlx::raw_sql(
            "VACUUM (ANALYZE) proxiima_core.memory_head, proxiima_core.memory,
                 proxiima_core.projection, proxiima_core.agent_note_v1",
        )
        .execute(pool)
        .await?;

        let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
        let projections = registry.search_projections();
        let owners = vec![reader.into_inner()];
        let schemas = vec!["core/agent-note-v1"];
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL ROLE proxiima_search")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "SELECT set_config('app.proxiima_scope', 'owner', true),
                    set_config('app.owner', $1, true)",
        )
        .bind(format!("{{{}}}", reader.into_inner()))
        .execute(&mut *tx)
        .await?;

        let before = core_tuples_read(&mut tx).await?;
        let rows: Vec<(Uuid, f32)> =
            sqlx::query_as("SELECT t, lexical_score FROM proxiima_core.search_lexical_candidates($1, $2, NULL, NULL, NULL, NULL, $3, $4, true, false, true, 'fact', false)")
                .bind("alpha beta")
                .bind(LEXICAL_WINDOW)
                .bind(&owners)
                .bind(&schemas)
                .fetch_all(&mut *tx)
                .await?;
        let staged_read = core_tuples_read(&mut tx).await? - before;

        let before = core_tuples_read(&mut tx).await?;
        sqlx::query(ranked_candidate_sql_for_tests(projections, false)?)
            .bind("alpha beta")
            .bind(LEXICAL_WINDOW)
            .bind(None::<Vec<String>>)
            .bind(None::<time::OffsetDateTime>)
            .bind(None::<time::OffsetDateTime>)
            .bind(None::<Uuid>)
            .bind(&owners)
            .bind(&schemas)
            .bind(true)
            .bind(true)
            .bind(Some("fact"))
            .bind(false)
            .bind(None::<time::OffsetDateTime>)
            .bind(None::<time::OffsetDateTime>)
            .fetch_all(&mut *tx)
            .await?;
        let single_pass_read = core_tuples_read(&mut tx).await? - before;
        tx.rollback().await?;

        let exact_floor = note_projection()
            .render_bands
            .expect("core declares render bands")
            .exact
            .floor;
        assert_eq!(rows.len(), usize::try_from(LEXICAL_WINDOW)?);
        assert!(rows.iter().all(|(_, score)| *score >= exact_floor), "{rows:?}");
        assert!(
            staged_read * 4 <= single_pass_read,
            "the staged call must read a fraction of the single pass: {staged_read} \
             rows staged, {single_pass_read} single pass"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("staged lexical reads failed");
}

/// The large owner of the bounded-admission gate: most of its notes match
/// the query…
const LARGE_OWNER_NOTES: i32 = 16_000;
/// …and the neighbour whose notes match it too.
const NEIGHBOUR_MATCHES: i32 = 4_000;
/// Memory and head rows a window of [`LEXICAL_WINDOW`] may read, far below
/// the owner's [`LARGE_OWNER_NOTES`]: each stage's probe authorizes at most
/// four windows of rows.
const BOUNDED_ADMISSION_READS: i64 = 2_000;

/// Rows the transaction has read from `memory` and `memory_head` so far.
pub(super) async fn memory_tuples_read(tx: &mut sqlx::PgConnection) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE(sum(seq_tup_read + COALESCE(idx_tup_fetch, 0)), 0)::bigint
           FROM pg_stat_xact_user_tables
          WHERE schemaname = 'proxiima_core' AND relname IN ('memory', 'memory_head')",
    )
    .fetch_one(tx)
    .await
}

/// On an owner whose matches number in the tens of thousands, the lexical
/// function authorizes the rows of its window, not every match: it returns
/// the single pass's rows and scores while reading a bounded number of
/// memory and head rows, and its probes reach the owner's matches through
/// the composite GIN, owner and text condition both.
#[tokio::test]
async fn a_large_owner_authorizes_only_its_window() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let reader = OwnerId::from(UserId::new(Uuid::now_v7()));
        seed_projection_corpus(pool, reader, "needle", LARGE_OWNER_NOTES * 9 / 10).await?;
        seed_projection_corpus(pool, reader, "haystack", LARGE_OWNER_NOTES / 10).await?;
        let neighbour = OwnerId::from(UserId::new(Uuid::now_v7()));
        seed_projection_corpus(pool, neighbour, "needle", NEIGHBOUR_MATCHES).await?;
        sqlx::raw_sql(
            "VACUUM (ANALYZE) proxiima_core.memory_head, proxiima_core.memory,
                 proxiima_core.projection, proxiima_core.agent_note_v1",
        )
        .execute(pool)
        .await?;

        let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
        let projections = registry.search_projections();
        let owners = vec![reader.into_inner()];
        let schemas = vec!["core/agent-note-v1"];
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL ROLE proxiima_search")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "SELECT set_config('app.proxiima_scope', 'owner', true),
                    set_config('app.owner', $1, true)",
        )
        .bind(format!("{{{}}}", reader.into_inner()))
        .execute(&mut *tx)
        .await?;
        // No note holds `omega`: the second query ranks by its rescue stage.
        for query in ["needle", "needle omega"] {
            for recency in [false, true] {
                let before = memory_tuples_read(&mut tx).await?;
                let rows: Vec<(Uuid, String, f32)> = sqlx::query_as(
                    "SELECT t, schema_id, lexical_score FROM proxiima_core.search_lexical_candidates(
                         $1, $2, NULL, NULL, NULL, NULL, $3, $4, true, $5, true, 'fact', false)",
                )
                .bind(query)
                .bind(LEXICAL_WINDOW)
                .bind(&owners)
                .bind(&schemas)
                .bind(recency)
                .fetch_all(&mut *tx)
                .await?;
                let read = memory_tuples_read(&mut tx).await? - before;
                let single_pass: Vec<(Uuid, String, f32)> =
                    sqlx::query_as(ranked_candidate_sql_for_tests(projections, recency)?)
                        .bind(query)
                        .bind(LEXICAL_WINDOW)
                        .bind(None::<Vec<String>>)
                        .bind(None::<time::OffsetDateTime>)
                        .bind(None::<time::OffsetDateTime>)
                        .bind(None::<Uuid>)
                        .bind(&owners)
                        .bind(&schemas)
                        .bind(true)
                        .bind(true)
                        .bind(Some("fact"))
                        .bind(false)
                        .bind(None::<time::OffsetDateTime>)
                        .bind(None::<time::OffsetDateTime>)
                        .fetch_all(&mut *tx)
                        .await?;
                let bits = |rows: &[(Uuid, String, f32)]| {
                    rows.iter()
                        .map(|(t, schema, score)| (*t, schema.clone(), score.to_bits()))
                        .collect::<Vec<_>>()
                };
                assert_eq!(bits(&rows), bits(&single_pass), "{query} recency={recency}");
                assert_eq!(rows.len(), usize::try_from(LEXICAL_WINDOW)?, "{query}");
                assert!(
                    read < BOUNDED_ADMISSION_READS,
                    "{query} recency={recency} read {read} memory and head rows for a \
                     window of {LEXICAL_WINDOW} on {LARGE_OWNER_NOTES} notes"
                );
            }
        }

        // A missing schema and an idle owner's newest match both resolve in an
        // owner/schema index range, even when the neighbour has newer matches.
        for schema in ["core/agent-derivation-v1", "core/agent-note-v1"] {
            let reads = "SELECT seq_tup_read + idx_tup_fetch FROM pg_stat_xact_user_tables
                           WHERE schemaname = 'proxiima_core' AND relname = 'projection'";
            let before: i64 = sqlx::query_scalar(reads).fetch_one(&mut *tx).await?;
            let found: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM proxiima_core.search_lexical_candidates(
                    'body', 1, NULL, NULL, NULL, NULL, $1, ARRAY[$2::text], true, true, true, NULL, false))",
            )
            .bind(&owners)
            .bind(schema)
            .fetch_one(&mut *tx)
            .await?;
            let after: i64 = sqlx::query_scalar(reads).fetch_one(&mut *tx).await?;
            assert_eq!(found, schema == "core/agent-note-v1");
            assert!(
                after - before <= 4,
                "{schema}: read {} projection tuples", after - before
            );
        }

        let [exact, _, rescue, _] = staged_probe_sql_for_tests(projections)?;
        for (label, probe, analyzed, exact_tsq) in [
            ("exact probe", exact, "needle", "needl"),
            ("rescue probe", rescue, "needle omega", "needl & omega"),
        ] {
            let plan: serde_json::Value = sqlx::query_scalar(explain_json(probe))
                .bind(analyzed)
                .bind(LEXICAL_WINDOW)
                .bind(None::<Vec<String>>)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<Uuid>)
                .bind(&owners)
                .bind(&schemas)
                .bind(true)
                .bind(true)
                .bind(Some("fact"))
                .bind(false)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<time::OffsetDateTime>)
                .bind(exact_tsq)
                .bind("needl | omega")
                .bind("{needl,omega}")
                .fetch_one(&mut *tx)
                .await?;
            let index_cond = gin_index_cond(&plan, "core_projection_owner_tsv_gin")
                .unwrap_or_else(|| panic!("the {label} must reach the composite GIN; plan:\n{plan}"));
            assert!(
                index_cond.contains("owner_id")
                    && index_cond.contains("search_tsv")
                    && index_cond.contains("@@"),
                "the {label} must index the owner and the text condition; \
                 index cond was `{index_cond}`; plan:\n{plan}"
            );
        }
        tx.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("large-owner bounded admission failed");
}

/// How often two owners take turns writing their notes.
const WRITING_TURNS: i32 = 40;

/// Ranking words that most notes carry reads no row through the primary key. A
/// primary key that also held the schema would be read whole for it, over every
/// owner's rows.
#[tokio::test]
async fn a_common_word_does_not_read_the_projections_primary_key() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let reader = OwnerId::from(UserId::new(Uuid::now_v7()));
        let neighbour = OwnerId::from(UserId::new(Uuid::now_v7()));
        // As long as a short note is: the table then outweighs its indexes.
        let text = (0..40).fold("needle".to_owned(), |text, word| {
            format!("{text} filler{word}")
        });
        // Written in turns, as people write: neither one's rows lie together, and
        // the planner prices the primary key, which follows the time, lowest.
        for _ in 0..WRITING_TURNS {
            for (owner, notes) in [
                (reader, LARGE_OWNER_NOTES / WRITING_TURNS),
                (neighbour, NEIGHBOUR_MATCHES / WRITING_TURNS),
            ] {
                seed_projection_corpus(pool, owner, &text, notes).await?;
            }
        }
        // Seven in ten rows are of another schema, as a conversation's turns are.
        sqlx::raw_sql(
            "UPDATE proxiima_core.projection SET schema_id = 'core/utterance-v1'
              WHERE abs(hashtext(memory_id::text) % 10) > 2;
             CLUSTER proxiima_core.projection USING projection_pkey",
        )
        .execute(pool)
        .await?;
        sqlx::raw_sql(
            "VACUUM (ANALYZE) proxiima_core.memory_head, proxiima_core.memory,
                 proxiima_core.projection, proxiima_core.agent_note_v1",
        )
        .execute(pool)
        .await?;
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL ROLE proxiima_search")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "SELECT set_config('app.proxiima_scope', 'owner', true),
                    set_config('app.owner', $1, true)",
        )
        .bind(format!("{{{}}}", reader.into_inner()))
        .execute(&mut *tx)
        .await?;
        // The prices of a store on flash, whose projection no plan reads whole.
        sqlx::raw_sql("SET LOCAL random_page_cost = 1.1; SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await?;
        // No note holds `omega`: the second query ranks by its rescue stage.
        for query in ["needle", "needle omega"] {
            let reads = "SELECT pg_stat_get_xact_tuples_returned(
                             'proxiima_core.projection_pkey'::regclass)";
            let before: i64 = sqlx::query_scalar(reads).fetch_one(&mut *tx).await?;
            let rows = sqlx::query(
                "SELECT t FROM proxiima_core.search_lexical_candidates(
                     $1, $2, NULL, NULL, NULL, NULL, $3, $4, true, false, true, NULL, false)",
            )
            .bind(query)
            .bind(LEXICAL_WINDOW)
            .bind(vec![reader.into_inner()])
            .bind(vec!["core/agent-note-v1", "core/agent-derivation-v1"])
            .fetch_all(&mut *tx)
            .await?;
            let after: i64 = sqlx::query_scalar(reads).fetch_one(&mut *tx).await?;
            assert_eq!(rows.len(), usize::try_from(LEXICAL_WINDOW)?, "{query}");
            assert_eq!(
                after - before,
                0,
                "{query}: rows read through the primary key"
            );
        }
        tx.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("common-word projection reads failed");
}

/// The lexical candidate function reads the scope's owners once per
/// statement, not once for each row its tsquery matches: a rescue that ranks
/// thousands of rows asks for them as often as one that ranks a few.
#[tokio::test]
async fn the_lexical_candidates_read_the_scope_once_per_statement() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let reader = OwnerId::from(UserId::new(Uuid::now_v7()));
        seed_projection_corpus(pool, reader, "alpha", RESCUE_ONLY_NOTES).await?;
        seed_projection_corpus(pool, reader, "gamma", 4).await?;
        let owners = vec![reader.into_inner()];
        let schemas = vec!["core/agent-note-v1"];
        let mut tx = pool.begin().await?;
        sqlx::query("SET LOCAL track_functions = 'all'")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SET LOCAL ROLE proxiima_search")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "SELECT set_config('app.proxiima_scope', 'owner', true),
                    set_config('app.owner', $1, true)",
        )
        .bind(format!("{{{}}}", reader.into_inner()))
        .execute(&mut *tx)
        .await?;
        let calls = "SELECT COALESCE(sum(calls), 0)::bigint FROM pg_stat_xact_user_functions
                      WHERE schemaname = 'proxiima_core' AND funcname = 'search_owner_ids'";
        let mut asked = Vec::new();
        // No note holds `omega`: both queries rank by their rescue arm alone.
        for query in ["gamma omega", "alpha omega"] {
            let before: i64 = sqlx::query_scalar(calls).fetch_one(&mut *tx).await?;
            let rows: Vec<(Uuid, f32)> = sqlx::query_as(
                "SELECT t, lexical_score FROM proxiima_core.search_lexical_candidates($1, $2,
                     NULL, NULL, NULL, NULL, $3, $4, true, false, true, 'fact', false)",
            )
            .bind(query)
            .bind(LEXICAL_WINDOW)
            .bind(&owners)
            .bind(&schemas)
            .fetch_all(&mut *tx)
            .await?;
            assert!(!rows.is_empty(), "{query} ranks rescue rows");
            let after: i64 = sqlx::query_scalar(calls).fetch_one(&mut *tx).await?;
            asked.push(after - before);
        }
        tx.rollback().await?;
        let [few, many] = asked[..] else {
            unreachable!("two queries")
        };
        // The scope assertion reads it once, and each of the function's three
        // candidate statements at most once.
        assert!(
            0 < few && few == many && many <= 4,
            "the scope is read per statement: {few} calls for 4 rescue rows, \
             {many} for {RESCUE_ONLY_NOTES}"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("scope reads per statement failed");
}

/// The tables the Goal collaboration helpers read.
const GOAL_TABLES: [&str; 5] = [
    "goal_memory_publication",
    "goal_work_binding",
    "goal_access_grant",
    "goal_head",
    "group_role_projection",
];
/// The reader's notes, and how many of them are embedded.
const GOAL_FREE_NOTES: i32 = 200;
const GOAL_FREE_EMBEDDED: usize = 20;
/// Owners beside the reader, each with notes its Goal publishes and binds to
/// its work and a person granted that Goal, and groups of those persons: the
/// rows a Goal route reads.
const GOAL_SOURCES: usize = 20;
const GOAL_SOURCE_NOTES: i32 = 20;
const GOAL_GROUPS: usize = 5;
/// How many Goals are shared with one person.
const GOALS_SHARED: usize = 40;

/// Seed the reader's notes and the Goal routes of the owners beside it.
async fn seed_goal_routes(pg: &PgStorage, reader: Uuid) -> Result<(), Box<dyn std::error::Error>> {
    let pool = pg.pool_for_tests();
    let sources: Vec<Uuid> = (0..GOAL_SOURCES).map(|_| Uuid::now_v7()).collect();
    let mut owners = vec![(reader, GOAL_FREE_NOTES)];
    owners.extend(sources.iter().map(|source| (*source, GOAL_SOURCE_NOTES)));
    seed_owners_corpus(pool, &owners, reader, 0).await?;
    let groups: Vec<GroupId> = (0..GOAL_GROUPS)
        .map(|_| GroupId::new(Uuid::now_v7()))
        .collect();
    for (index, source) in sources.iter().enumerate() {
        let goal = TestGoal::new(&Uuid::now_v7().to_string())
            .create(pg, OwnerId::from(UserId::new(*source)))
            .await?
            .handle;
        let grantee = UserId::new(Uuid::now_v7());
        create_user(pool, grantee).await?;
        insert_goal_grant(
            pool,
            goal,
            grantee.into_inner(),
            *source,
            Role::new(AccessCeiling::Fact, AccessCeiling::None)?.with_goals(GoalAccess::Reads),
        )
        .await?;
        add_member(pool, groups[index % GOAL_GROUPS], grantee, Relation::Viewer).await?;
    }
    // Raw INSERTs: no write path for publications or work bindings is
    // reachable from the test fixtures.
    sqlx::query(
        "INSERT INTO proxiima_core.goal_memory_publication
             (goal_handle, memory_t, source_owner, source_generation,
              controller_generation, permitted_use, published_by)
         SELECT gh.handle, mh.t, mh.owner_id, mh.authority_generation,
                gh.authority_generation, 'read', gh.owner_id
           FROM proxiima_core.goal_head gh
           JOIN proxiima_core.memory_head mh ON mh.owner_id = gh.owner_id
          WHERE gh.owner_id = ANY($1::uuid[])",
    )
    .bind(&sources)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.goal_work_binding
             (goal_handle, memory_handle, source_owner, source_generation,
              controller_generation, bound_by)
         SELECT gh.handle, mh.handle, mh.owner_id, mh.authority_generation,
                gh.authority_generation, gh.owner_id
           FROM proxiima_core.goal_head gh
           JOIN proxiima_core.memory_head mh ON mh.owner_id = gh.owner_id
          WHERE gh.owner_id = ANY($1::uuid[])",
    )
    .bind(&sources)
    .execute(pool)
    .await?;
    Ok(())
}

/// The SECURITY DEFINER helpers a Goal route calls.
const GOAL_HELPERS: [&str; 6] = [
    "goal_grants_held",
    "goal_memory_read_routes",
    "goal_visible_memory_ids",
    "goal_visible_memory_heads",
    "goal_memory_read_admitted",
    "goal_read_admitted",
];

/// Calls of the Goal helpers and scans of the Goal tables so far in this
/// transaction, a helper's own statements included. Calls are counted while
/// `track_functions` is `all`.
async fn goal_reads(tx: &mut sqlx::PgConnection) -> Result<(i64, i64), sqlx::Error> {
    sqlx::query_as(
        "SELECT (SELECT COALESCE(sum(calls), 0)::bigint FROM pg_stat_xact_user_functions
                  WHERE schemaname = 'proxiima_core' AND funcname = ANY($1::text[])),
                (SELECT COALESCE(sum(seq_scan + COALESCE(idx_scan, 0)), 0)::bigint
                   FROM pg_stat_xact_user_tables
                  WHERE schemaname = 'proxiima_core' AND relname = ANY($2::text[]))",
    )
    .bind(&GOAL_HELPERS[..])
    .bind(&GOAL_TABLES[..])
    .fetch_one(tx)
    .await
}

/// The nodes of an `EXPLAIN (ANALYZE, FORMAT JSON)` plan over a Goal table or
/// a Goal helper that ran.
fn goal_nodes_run(plan: &serde_json::Value) -> Vec<String> {
    match plan {
        serde_json::Value::Array(items) => items.iter().flat_map(goal_nodes_run).collect(),
        serde_json::Value::Object(node) => {
            let mut run: Vec<String> = node.values().flat_map(goal_nodes_run).collect();
            let name = node
                .get("Relation Name")
                .or_else(|| node.get("Function Name"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if (name.starts_with("goal_") || GOAL_TABLES.contains(&name))
                && node.get("Actual Loops").and_then(serde_json::Value::as_i64) != Some(0)
            {
                run.push(name.to_owned());
            }
            run
        }
        _ => Vec::new(),
    }
}

/// The statements of an owner search that may ask a Goal route.
#[derive(Clone, Copy, Debug)]
enum GoalRouteStatement {
    LexicalCandidates,
    LocalVectorCandidates,
    Admission,
    RemoteVectorHeads,
    RemoteVectorVersions,
    SearchOwners,
}

const GOAL_ROUTE_STATEMENTS: [GoalRouteStatement; 6] = [
    GoalRouteStatement::LexicalCandidates,
    GoalRouteStatement::LocalVectorCandidates,
    GoalRouteStatement::Admission,
    GoalRouteStatement::RemoteVectorHeads,
    GoalRouteStatement::RemoteVectorVersions,
    GoalRouteStatement::SearchOwners,
];

/// Bind the reader's owner scope to the transaction, and with `subject` its
/// Goal subject.
async fn bind_reader_scope(
    tx: &mut sqlx::PgConnection,
    reader: Uuid,
    subject: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT set_config('app.proxiima_scope', 'owner', true),
                set_config('app.owner', $1, true),
                set_config('app.read_abstraction', $1, true),
                set_config('app.read_perspective', $1, true),
                set_config('app.read_goal', $1, true),
                set_config('app.write_owner', $1, true)",
    )
    .bind(format!("{{{reader}}}"))
    .execute(&mut *tx)
    .await?;
    if let Some(subject) = subject {
        sqlx::query("SELECT set_config('app.goal_subject', $1, true)")
            .bind(subject)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

/// `statement` under `EXPLAIN (ANALYZE, FORMAT JSON)`, which runs it, over
/// the reader's `owners` and, for the admission, its `candidates`.
async fn explain_goal_route(
    tx: &mut sqlx::PgConnection,
    statement: GoalRouteStatement,
    owners: &[Uuid],
    candidates: &[Uuid],
) -> Result<serde_json::Value, sqlx::Error> {
    let mut explain = SqlText::new("EXPLAIN (ANALYZE, FORMAT JSON) ");
    match statement {
        GoalRouteStatement::LexicalCandidates => {
            explain.push(
                "SELECT t FROM proxiima_core.search_lexical_candidates($1, $2, NULL, NULL,
                     NULL, NULL, $3, $4, true, false, true, 'fact', false)",
            );
            sqlx::query_scalar(explain)
                .bind("needle")
                .bind(20_i64)
                .bind(owners)
                .bind(&["core/agent-note-v1"][..])
                .fetch_one(tx)
                .await
        }
        GoalRouteStatement::LocalVectorCandidates => {
            explain.push(
                "SELECT memory_id FROM proxiima_core.vector_candidates_d1024($1, $2, $3, $4, true)",
            );
            sqlx::query_scalar(explain)
                .bind(owners)
                .bind("test-embed")
                .bind(pgvector::Vector::from(unit_values(EmbeddingDim::D1024)))
                .bind(20_i64)
                .fetch_one(tx)
                .await
        }
        GoalRouteStatement::Admission => {
            explain.push_text(&search_admit_sql_for_tests(true));
            sqlx::query_scalar(explain)
                .bind(candidates)
                .bind(owners)
                .bind(Some("fact"))
                .bind(None::<&str>)
                .bind(None::<time::OffsetDateTime>)
                .bind(None::<time::OffsetDateTime>)
                .fetch_one(tx)
                .await
        }
        GoalRouteStatement::RemoteVectorHeads => {
            explain.push_text(&goal_visible_memories_sql_for_tests(
                SupersessionStatus::HeadsOnly,
            ));
            sqlx::query_scalar(explain).bind(owners).fetch_one(tx).await
        }
        GoalRouteStatement::RemoteVectorVersions => {
            explain.push_text(&goal_visible_memories_sql_for_tests(
                SupersessionStatus::IncludeSuperseded,
            ));
            sqlx::query_scalar(explain).bind(owners).fetch_one(tx).await
        }
        GoalRouteStatement::SearchOwners => {
            explain.push_text(&search_owners_sql_for_tests());
            sqlx::query_scalar(explain).fetch_one(tx).await
        }
    }
}

/// An owner search without a Goal subject, unset or empty, calls no Goal
/// helper and reads no Goal table: the lexical and local vector candidate
/// functions, the admission, the remote vector filter's Goal-visible
/// memories in both supersession modes, and the narrowing of the named
/// owners. No Goal node of their plans runs. The admission's candidates
/// include another owner's published memory, which its row security asks
/// the Goal route about. With a Goal subject each statement calls the
/// helpers and reads the Goal tables, which shows that both counts see a
/// helper's own statements. A malformed subject fails each statement with
/// 22P02 instead of reading as no subject.
///
/// The statements run as the runtime role in a session of their own, which
/// has never set a Goal subject, so the first case reads it unset (NULL).
#[tokio::test]
async fn an_owner_search_without_a_goal_subject_calls_no_goal_helper() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let reader = Uuid::now_v7();
        seed_goal_routes(&pg, reader).await?;
        let notes: Vec<Uuid> =
            sqlx::query_scalar("SELECT t FROM proxiima_core.memory WHERE owner_id = $1 ORDER BY t")
                .bind(reader)
                .fetch_all(pool)
                .await?;
        let owner = OwnerId::from(UserId::new(reader));
        for note in notes.iter().take(GOAL_FREE_EMBEDDED) {
            create_embedding(&pg, owner, MemoryId::new(*note), "test-embed", 1).await?;
        }
        let foreign: Uuid = sqlx::query_scalar(
            "SELECT memory_t FROM proxiima_core.goal_memory_publication LIMIT 1",
        )
        .fetch_one(pool)
        .await?;
        sqlx::raw_sql(
            "VACUUM (ANALYZE) proxiima_core.memory_head, proxiima_core.memory,
                 proxiima_core.projection, proxiima_core.agent_note_v1,
                 proxiima_core.embeddings, proxiima_core.embedding_heads,
                 proxiima_core.goal, proxiima_core.goal_head,
                 proxiima_core.goal_access_grant, proxiima_core.goal_memory_publication,
                 proxiima_core.goal_work_binding, proxiima_core.group_role_projection",
        )
        .execute(pool)
        .await?;
        // Sessions opened from here on count function calls.
        sqlx::raw_sql(
            "DO $track$ BEGIN
                 EXECUTE format('ALTER DATABASE %I SET track_functions = ''all''',
                                current_database());
             END $track$",
        )
        .execute(pool)
        .await?;

        let owners = vec![reader];
        let mut candidates = notes.clone();
        candidates.push(foreign);
        let (runtime_url, _) = split_role_urls(&db_name).await?;
        let mut session = sqlx::PgConnection::connect(&runtime_url).await?;
        let mut tx = session.begin().await?;
        bind_reader_scope(&mut tx, reader, None).await?;
        let unset: bool =
            sqlx::query_scalar("SELECT current_setting('app.goal_subject', true) IS NULL")
                .fetch_one(&mut *tx)
                .await?;
        assert!(unset, "the session must start without a Goal subject");
        let mut measured = Vec::new();
        for subject in [None, Some(String::new()), Some(reader.to_string())] {
            if let Some(subject) = &subject {
                bind_reader_scope(&mut tx, reader, Some(subject)).await?;
            }
            for statement in GOAL_ROUTE_STATEMENTS {
                // The first run plans the helpers' statements for this
                // session, which probes their indexes; the second is measured.
                let mut run = ((0, 0), serde_json::Value::Null);
                for _ in 0..2 {
                    let before = goal_reads(&mut tx).await?;
                    let plan = explain_goal_route(&mut tx, statement, &owners, &candidates).await?;
                    let after = goal_reads(&mut tx).await?;
                    run = ((after.0 - before.0, after.1 - before.1), plan);
                }
                measured.push((subject.clone(), statement, run));
            }
        }
        tx.rollback().await?;

        for (subject, statement, ((calls, scans), plan)) in measured {
            if matches!(
                statement,
                GoalRouteStatement::LexicalCandidates
                    | GoalRouteStatement::LocalVectorCandidates
                    | GoalRouteStatement::Admission
            ) {
                assert!(
                    plan[0]["Plan"]["Actual Rows"].as_f64().unwrap_or_default() > 0.0,
                    "the {statement:?} must find the reader's notes; plan:\n{plan}"
                );
            }
            if subject
                .as_deref()
                .is_some_and(|subject| !subject.is_empty())
            {
                assert!(
                    calls > 0 && scans > 0,
                    "with a Goal subject the {statement:?} calls the Goal helpers and reads \
                     the Goal tables: {calls} calls, {scans} scans"
                );
            } else {
                assert_eq!(
                    (calls, scans),
                    (0, 0),
                    "with the Goal subject {subject:?} the {statement:?} must call no Goal \
                     helper and read no Goal table; plan:\n{plan}"
                );
                let run = goal_nodes_run(&plan);
                assert!(
                    run.is_empty(),
                    "with the Goal subject {subject:?} the {statement:?} must run no Goal \
                     node, ran {run:?}; plan:\n{plan}"
                );
            }
        }

        for statement in GOAL_ROUTE_STATEMENTS {
            let mut tx = session.begin().await?;
            bind_reader_scope(&mut tx, reader, Some("not-a-uuid")).await?;
            let malformed = explain_goal_route(&mut tx, statement, &owners, &candidates)
                .await
                .expect_err("a malformed Goal subject must fail the statement");
            assert_eq!(
                malformed
                    .as_database_error()
                    .and_then(sqlx::error::DatabaseError::code)
                    .as_deref(),
                Some("22P02"),
                "the {statement:?}: {malformed}"
            );
            tx.rollback().await?;
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("goal-free search failed");
}

/// The row policies ask for each Goal whether the person reads it, so the
/// answer reads the grants of that Goal and not all that the person holds: a
/// list of the shared Goals would cost the square of them. Without a subject
/// or outside the owner scope no grant is read.
#[tokio::test]
async fn whether_a_person_reads_a_goal_is_read_from_its_own_grants() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let person = UserId::new(Uuid::now_v7());
        create_user(pool, person).await?;
        add_member(pool, GroupId::new(Uuid::now_v7()), person, Relation::Viewer).await?;
        let role =
            Role::new(AccessCeiling::Fact, AccessCeiling::None)?.with_goals(GoalAccess::Reads);
        let person = person.into_inner();
        let mut goals = Vec::new();
        for shared in 0..=GOALS_SHARED {
            let goal = TestGoal::new(&Uuid::now_v7().to_string())
                .create(&pg, owner)
                .await?
                .handle;
            if shared < GOALS_SHARED {
                insert_goal_grant(pool, goal, person, owner.into_inner(), role).await?;
            }
            goals.push(goal);
        }
        let (shared, private) = (goals[0], goals[GOALS_SHARED]);
        sqlx::raw_sql("ANALYZE").execute(pool).await?;

        let subject = person.to_string();
        let admitted = "SELECT proxiima_core.goal_read_admitted(t)
                          FROM proxiima_core.goal_head WHERE handle = $1";
        let held = "SELECT EXISTS (SELECT 1 FROM proxiima_core.goal_grants_held()
                                    WHERE goal_handle = $1)";
        for (scope, subject, asked, goal, expected) in [
            ("owner", subject.as_str(), admitted, shared, true),
            ("owner", &subject, admitted, private, false),
            ("owner", "", admitted, shared, false),
            ("owner", "", held, shared, false),
            ("platform", &subject, admitted, shared, false),
        ] {
            let mut tx = pool.begin().await?;
            bind_reader_scope(&mut tx, person, Some(subject)).await?;
            // The tables here are small enough to be read whole.
            sqlx::query(
                "SELECT set_config('app.proxiima_scope', $1, true),
                        set_config('enable_seqscan', 'off', true)",
            )
            .bind(scope)
            .execute(&mut *tx)
            .await?;
            let grants_read = "SELECT (seq_tup_read + idx_tup_fetch)::bigint
                                 FROM pg_stat_xact_user_tables
                                WHERE relid = 'proxiima_core.goal_access_grant'::regclass";
            let before: i64 = sqlx::query_scalar(grants_read).fetch_one(&mut *tx).await?;
            let answer: bool = sqlx::query_scalar(asked)
                .bind(goal)
                .fetch_one(&mut *tx)
                .await?;
            let after: i64 = sqlx::query_scalar(grants_read).fetch_one(&mut *tx).await?;
            let read = after - before;
            assert_eq!(answer, expected, "{scope} {subject:?}: {asked}");
            // Planning looks at a few rows at the ends of an index.
            assert!(
                read < 10,
                "{scope} {subject:?}: {read} grants read by {asked}"
            );
            tx.rollback().await?;
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("one Goal's grants failed");
}

/// The table's primary-key columns in index order, read the way the export
/// reads them.
async fn primary_key(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    table: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT a.attname::text
           FROM pg_index i
          CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord)
           JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
          WHERE i.indrelid = $1::regclass
            AND i.indisprimary
          ORDER BY k.ord",
    )
    .bind(table)
    .fetch_all(&mut **tx)
    .await
}

/// Owner export narrows on the owner through an index (#490).
///
/// `IS NOT DISTINCT FROM` is not an indexable operator, so the export used
/// to read every owner's `memory` rows and filter them: the cost of one
/// small owner's export grew with the whole store. Planned as the export
/// runs it — the platform role in the platform scope, with real statistics
/// and `enable_seqscan` left on — for a surface carrying its own owner
/// column (`memory`) and for a keyed sidecar reaching its owner through
/// `memory` (`agent_note_v1`).
#[tokio::test]
async fn owner_export_reaches_its_owner_through_an_index() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        TestNote::new("small owner", "one note")
            .create(&pg, owner)
            .await?;
        let neighbour = OwnerId::from(UserId::new(Uuid::now_v7()));
        seed_projection_corpus(pool, neighbour, "neighbour", CORPUS_ROWS).await?;
        sqlx::raw_sql("ANALYZE proxiima_core.memory; ANALYZE proxiima_core.agent_note_v1")
            .execute(pool)
            .await?;

        let mut tx = pg.platform_scope_for_host().begin().await?;
        for table in ["proxiima_core.memory", "proxiima_core.agent_note_v1"] {
            let surface = proxiima_core::SPIICE_0
                .all_surfaces()
                .find(|surface| surface.table == table)
                .unwrap_or_else(|| panic!("spiice #0 declares {table}"));
            let primary_key = primary_key(&mut tx, table).await?;
            let sql = export_statement_sql_for_tests(&surface, &primary_key)?
                .unwrap_or_else(|| panic!("{table} is exported"));
            let explain = explain_json(sql);
            let plan: serde_json::Value = sqlx::query_scalar(explain)
                .bind(owner.into_inner())
                .fetch_one(&mut *tx)
                .await?;
            let rendered = plan.to_string();
            let memory = scan_of(&plan, "memory").unwrap_or_else(|| {
                panic!("the {table} export must reach memory; plan:\n{rendered}")
            });
            let node = memory
                .get("Node Type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let cond = memory
                .get("Index Cond")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            assert!(
                node != "Seq Scan" && cond.contains("owner_id"),
                "the {table} export must narrow memory on owner_id by index, not \
                 walk every owner (node `{node}`, cond `{cond}`, filter `{}`); plan:\n{rendered}",
                predicates(&memory)
            );
        }
        // `=` and `IS NOT DISTINCT FROM` agree only because neither side is
        // ever NULL: `$1` is an `OwnerId`, and every column the filter reads
        // must be NOT NULL in the catalog.
        for surface in proxiima_core::SPIICE_0.all_surfaces() {
            if !surface.export.carries_rows() {
                continue;
            }
            let (table, column) = match (surface.owner_column, surface.key.home()) {
                (Some(column), _) => (surface.table, column),
                (None, Some((home, _, _))) => (home, "owner_id"),
                (None, None) => continue,
            };
            let not_null: bool = sqlx::query_scalar(
                "SELECT attnotnull FROM pg_attribute
                  WHERE attrelid = $1::regclass AND attname = $2 AND NOT attisdropped",
            )
            .bind(table)
            .bind(column)
            .fetch_one(&mut *tx)
            .await?;
            assert!(
                not_null,
                "{}: export filters {table}.{column} with `=`, so it must be NOT NULL",
                surface.table
            );
        }
        tx.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("owner export EXPLAIN failed");
}

/// The retention prune reads the delivered records it deletes, through
/// `publication_outbox_published_idx` (#491).
///
/// Without an index on `published_at` each batch scanned the whole outbox:
/// one pass cost the table, not the batch. Planned with real statistics and
/// `enable_seqscan` left on, over a backlog of pending records beside a pile
/// of old delivered ones.
#[tokio::test]
async fn retention_prune_reads_the_published_index() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        create_user(pool, owner.as_user()).await?;
        // Raw INSERT on purpose: bulk volume for a query-plan test, tens of thousands of rows in one statement.
        sqlx::query(
            "INSERT INTO proxiima_core.publication_outbox
                 (t, owner_id, schema_id, schema_version, event_type, event_id,
                  envelope, envelope_digest, state, published_at)
             SELECT uuidv7(), $1, 'core/agent-note-v1', 1, 'type', 'event-' || n,
                    '\\x00'::bytea, decode(repeat('00', 32), 'hex'),
                    CASE WHEN n % 4 = 0 THEN 'pending' ELSE 'published' END::proxiima_core.publication_record_state,
                    CASE WHEN n % 4 = 0 THEN NULL ELSE now() - make_interval(secs => 100000 - n) END
               FROM generate_series(1, 40000) AS n",
        )
        .bind(owner.into_inner())
        .execute(pool)
        .await?;
        sqlx::raw_sql("ANALYZE proxiima_core.publication_outbox")
            .execute(pool)
            .await?;

        let mut tx = pg.platform_scope_for_host().begin().await?;
        let explain = explain_json(prune_published_sql_for_tests());
        let plan: serde_json::Value = sqlx::query_scalar(explain)
            .bind(3600.0_f64)
            .bind(1000_i64)
            .fetch_one(&mut *tx)
            .await?;
        let rendered = plan.to_string();
        assert!(
            rendered.contains("publication_outbox_published_idx"),
            "the prune must read the published index; plan:\n{rendered}"
        );
        assert!(
            !rendered.contains("\"Node Type\":\"Seq Scan\""),
            "the prune must not scan the outbox; plan:\n{rendered}"
        );
        tx.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("retention prune EXPLAIN failed");
}

/// Owners whose pending jobs interleave in the embedding queue, and how many
/// each queued: the multi-owner backlog the drain polls.
const QUEUE_OWNERS: usize = 100;
const QUEUE_JOBS_PER_OWNER: usize = 100;
/// The space every queued job is in.
const QUEUE_MODEL: &str = "queue-model";
const QUEUE_DIM: i16 = 1024;
/// The jobs one claim takes.
const CLAIM_LIMIT: usize = 32;
/// The estimated cost a drain statement stays under, with room below
/// `jit_above_cost`'s default of 100,000: above it, every poll compiles its
/// plan. The owner policies' subqueries once put this queue's stale-claim
/// reclaim over 600,000.
const DRAIN_COST: f64 = 50_000.0;

/// `QUEUE_OWNERS` owners with `QUEUE_JOBS_PER_OWNER` pending jobs each, every
/// job's memory a live Fact, queued round-robin across the owners, the last
/// `QUEUE_OWNERS` Facts before all others. Returns the owners and each job with its
/// owner, in queue order.
async fn seed_embedding_queue(
    pool: &sqlx::PgPool,
) -> Result<(Vec<Uuid>, Vec<(Uuid, Uuid)>), Box<dyn std::error::Error>> {
    let owners: Vec<Uuid> = (0..QUEUE_OWNERS).map(|_| Uuid::now_v7()).collect();
    let job_owners: Vec<Uuid> = (0..QUEUE_OWNERS * QUEUE_JOBS_PER_OWNER)
        .map(|n| owners[n % QUEUE_OWNERS])
        .collect();
    let entities: Vec<Uuid> = job_owners.iter().map(|_| Uuid::now_v7()).collect();
    let mut job_ids: Vec<Uuid> = job_owners.iter().map(|_| Uuid::now_v7()).collect();
    job_ids.rotate_left(QUEUE_OWNERS);
    let mut tx = pool.begin().await?;
    // One coarse lock instead of one advisory lock per memory.
    sqlx::query("LOCK TABLE proxiima_core.memory, proxiima_core.goal IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    // Raw INSERTs on purpose: bulk volume for a plan-shape test. One
    // statement per table, because `memory_align_head` reads the head back.
    sqlx::query(
        "INSERT INTO proxiima_core.owners (owner_id, kind)
         SELECT owner_id, 'personal' FROM unnest($1::uuid[]) owner_id",
    )
    .bind(&owners)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
         SELECT t, 'fact', 'queue/plan-v1', owner_id, t
           FROM unnest($1::uuid[], $2::uuid[]) AS seeded(t, owner_id)",
    )
    .bind(&entities)
    .bind(&job_owners)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
         SELECT t, t, 'fact', owner_id, 'queue/plan-v1', '{}', uuid_extract_timestamp(t),
                '00000000-0000-0000-0000-000000000509'::uuid, NULL
           FROM unnest($1::uuid[], $2::uuid[]) AS seeded(t, owner_id)",
    )
    .bind(&entities)
    .bind(&job_owners)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO proxiima_core.embedding_jobs (job_id, entity_id, model_id, dim, owner_id)
         SELECT job_id, t, $4, $5, owner_id
           FROM unnest($1::uuid[], $2::uuid[], $3::uuid[]) AS seeded(job_id, t, owner_id)",
    )
    .bind(&job_ids)
    .bind(&entities)
    .bind(&job_owners)
    .bind(QUEUE_MODEL)
    .bind(QUEUE_DIM)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    sqlx::raw_sql(
        "ANALYZE proxiima_core.embedding_jobs, proxiima_core.memory, proxiima_core.owners",
    )
    .execute(pool)
    .await?;
    let mut queue: Vec<(Uuid, Uuid)> = job_ids.into_iter().zip(job_owners).collect();
    queue.reverse();
    Ok((owners, queue))
}

/// Whether a plan node runs as a SubPlan or InitPlan of its parent, other than
/// a WITH query.
fn is_subquery(node: &serde_json::Map<String, serde_json::Value>) -> bool {
    let text = |key: &str| node.get(key).and_then(serde_json::Value::as_str);
    matches!(text("Parent Relationship"), Some("SubPlan" | "InitPlan"))
        && !text("Subplan Name").is_some_and(|name| name.starts_with("CTE "))
}

/// How many subqueries a plan runs.
fn subplans(plan: &serde_json::Value) -> usize {
    match plan {
        serde_json::Value::Array(items) => items.iter().map(subplans).sum(),
        serde_json::Value::Object(node) => {
            usize::from(is_subquery(node)) + node.values().map(subplans).sum::<usize>()
        }
        _ => 0,
    }
}

/// The tables a plan reads inside its subqueries.
fn subquery_relations(plan: &serde_json::Value) -> Vec<String> {
    let mut relations = Vec::new();
    let mut walk = vec![(plan, false)];
    while let Some((value, inside)) = walk.pop() {
        match value {
            serde_json::Value::Array(items) => {
                walk.extend(items.iter().map(|item| (item, inside)));
            }
            serde_json::Value::Object(node) => {
                let inside = inside || is_subquery(node);
                if let Some(relation) = node
                    .get("Relation Name")
                    .and_then(serde_json::Value::as_str)
                    .filter(|_| inside)
                {
                    relations.push(relation.to_owned());
                }
                walk.extend(node.values().map(|value| (value, inside)));
            }
            _ => {}
        }
    }
    relations
}

/// The estimated total cost of an `EXPLAIN (FORMAT JSON)` plan.
fn total_cost(plan: &serde_json::Value) -> f64 {
    plan[0]["Plan"]["Total Cost"].as_f64().unwrap_or(f64::MAX)
}

/// The embedding drain's platform statements plan on their partial indexes
/// with the owner policies as plain quals (#695).
///
/// Under the NOSUPERUSER NOBYPASSRLS platform role that owns the queue, so
/// FORCE ROW LEVEL SECURITY applies, over 10,000 pending jobs of 100 owners
/// with `enable_seqscan` left on: a claim, with no exclusions, with 50 Owners
/// skipped and with 50 Owner spaces blocked, walks
/// `embedding_jobs_pending_claim_idx` and takes the expected jobs in queue
/// order; the stale-claim reclaim reads `embedding_jobs_processing_idx`
/// whether no job or some are `processing`; neither, nor a debt drain, plans a
/// policy subquery of the queue, and each stays below the JIT cost.
#[tokio::test]
async fn the_embedding_drain_plans_on_its_indexes_without_policy_subqueries() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let platform = pg.platform_scope_for_host();
        let (owners, queue) = seed_embedding_queue(pool).await?;

        let mut tx = platform.begin().await?;
        let row_security_applies: bool = sqlx::query_scalar(
            "SELECT NOT r.rolsuper AND NOT r.rolbypassrls AND c.relforcerowsecurity
               FROM pg_roles r, pg_class c
              WHERE r.rolname = current_user
                AND c.oid = 'proxiima_core.embedding_jobs'::regclass",
        )
        .fetch_one(&mut *tx)
        .await?;
        assert!(row_security_applies, "the drain's plans must carry the policies");
        tx.rollback().await?;

        let (skipped, blocked) = owners.split_at(QUEUE_OWNERS / 2);
        for (label, skip, block) in [
            ("no exclusions", &[][..], &[][..]),
            ("50 skipped owners", skipped, &[][..]),
            ("50 blocked spaces", &[][..], blocked),
        ] {
            let expected: Vec<Uuid> = queue
                .iter()
                .filter(|(_, owner)| !skip.contains(owner) && !block.contains(owner))
                .take(CLAIM_LIMIT)
                .map(|(job, _)| *job)
                .collect();
            let models = vec![QUEUE_MODEL; block.len()];
            let dims = vec![QUEUE_DIM; block.len()];
            let limit = i64::try_from(CLAIM_LIMIT)?;
            let mut tx = platform.begin().await?;
            let mut explain = SqlText::new("EXPLAIN (FORMAT JSON) ");
            explain.push_text(&SqlText::from(claim_embedding_jobs_sql_for_tests()));
            let plan: serde_json::Value = sqlx::query_scalar(explain)
                .bind(limit)
                .bind(skip)
                .bind(block)
                .bind(&models)
                .bind(&dims)
                .fetch_one(&mut *tx)
                .await?;
            let rendered = plan.to_string();
            assert_plan_names(&plan, "embedding_jobs_pending_claim_idx");
            assert!(
                !seq_scans(&plan, "embedding_jobs"),
                "{label}: the claim must not scan the queue; plan:\n{rendered}"
            );
            assert_eq!(
                subquery_relations(&plan),
                Vec::<String>::new(),
                "{label}: the claim plans no subquery that reads a table; plan:\n{rendered}"
            );
            assert!(
                total_cost(&plan) < DRAIN_COST,
                "{label}: the claim costs {}; plan:\n{rendered}",
                total_cost(&plan)
            );
            let claimed: Vec<Uuid> = sqlx::query_scalar(claim_embedding_jobs_sql_for_tests())
                .bind(limit)
                .bind(skip)
                .bind(block)
                .bind(&models)
                .bind(&dims)
                .fetch_all(&mut *tx)
                .await?;
            assert_eq!(claimed, expected, "{label}: the claim takes the queue's head");
            tx.rollback().await?;
        }

        for processing in [false, true] {
            if processing {
                // A crashed drainer's claims: every 50th job, an hour old.
                sqlx::query(
                    "UPDATE proxiima_core.embedding_jobs
                        SET status = 'processing', claimed_at = now() - interval '1 hour',
                            claim_token = uuidv7()
                      WHERE job_id = ANY($1::uuid[])",
                )
                .bind(queue.iter().step_by(50).map(|(job, _)| *job).collect::<Vec<_>>())
                .execute(pool)
                .await?;
                sqlx::raw_sql("ANALYZE proxiima_core.embedding_jobs")
                    .execute(pool)
                    .await?;
            }
            let mut tx = platform.begin().await?;
            let mut explain = SqlText::new("EXPLAIN (FORMAT JSON) ");
            explain.push_text(&SqlText::from(reclaim_stale_embedding_jobs_sql_for_tests()));
            let plan: serde_json::Value = sqlx::query_scalar(explain)
                .bind(900_i64)
                .fetch_one(&mut *tx)
                .await?;
            let rendered = plan.to_string();
            assert!(
                gin_index_cond(&plan, "embedding_jobs_processing_idx")
                    .is_some_and(|cond| cond.contains("claimed_at")),
                "processing {processing}: the reclaim must search the processing index by claim age; plan:\n{rendered}"
            );
            assert!(
                !seq_scans(&plan, "embedding_jobs"),
                "processing {processing}: the reclaim must not scan the queue; plan:\n{rendered}"
            );
            assert_eq!(
                subplans(&plan),
                0,
                "processing {processing}: the reclaim plans no policy subquery; plan:\n{rendered}"
            );
            assert!(
                total_cost(&plan) < DRAIN_COST,
                "processing {processing}: the reclaim costs {}; plan:\n{rendered}",
                total_cost(&plan)
            );
            tx.rollback().await?;
        }

        let mut tx = platform.begin().await?;
        let plan: serde_json::Value = sqlx::query_scalar(
            "EXPLAIN (FORMAT JSON) DELETE FROM proxiima_core.vector_index_debt",
        )
        .fetch_one(&mut *tx)
        .await?;
        assert_eq!(
            subplans(&plan),
            0,
            "a debt drain plans no policy subquery; plan:\n{plan}"
        );
        tx.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("embedding drain EXPLAIN failed");
}

/// Host vector-index keyset sweeps walk `embedding_heads_sweep_key_idx`
/// without a sequential scan or sort under any database collation.
#[tokio::test]
async fn host_index_sweep_pages_on_c_collation_covering_index() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let platform = pg.platform_scope_for_host();
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        create_user(pool, owner.as_user()).await?;
        sqlx::query(
            "WITH s AS (SELECT uuidv7() AS handle, uuidv7() AS t FROM generate_series(1, 5000)),
             mem AS (
                 INSERT INTO proxiima_core.memory (handle, t, kind, owner_id, schema_id, occurred_at, \"by\")
                 SELECT handle, t, 'fact', $1, 'core/agent-note-v1', now(),
                        '00000000-0000-0000-0000-000000000509'::uuid FROM s),
             mh AS (
                 INSERT INTO proxiima_core.memory_head (handle, t, kind, owner_id, schema_id)
                 SELECT handle, t, 'fact', $1, 'core/agent-note-v1' FROM s)
             INSERT INTO proxiima_core.embedding_heads
                 (entity_id, model_id, dim, embedding_version, owner_id)
             SELECT t, 'sweep-model', 1024, 1, $1 FROM s",
        )
        .bind(owner.into_inner())
        .execute(pool)
        .await?;
        sqlx::query(
            "WITH g AS (SELECT uuidv7() AS handle, uuidv7() AS t, n FROM generate_series(1, 2000) AS n),
             gh AS (
                 INSERT INTO proxiima_core.goal_head (handle, schema_id, owner_id, t)
                 SELECT handle, 'core/goal-v1', $1, t FROM g)
             INSERT INTO proxiima_core.goal
                 (handle, t, owner_id, title, state, \"by\", request_id, schema_id)
             SELECT handle, t, $1, 'g-' || n, 'Active',
                    '00000000-0000-0000-0000-000000000509'::uuid, 'req-' || n, 'core/goal-v1' FROM g",
        )
        .bind(owner.into_inner())
        .execute(pool)
        .await?;
        sqlx::raw_sql(
            "ANALYZE proxiima_core.embedding_heads;
             ANALYZE proxiima_core.memory_head;
             ANALYZE proxiima_core.goal",
        )
        .execute(pool)
        .await?;
        let mut tx = platform.begin().await?;
        sqlx::query("SET LOCAL plan_cache_mode = force_generic_plan")
            .execute(&mut *tx)
            .await?;
        let first_plan: serde_json::Value = sqlx::query_scalar(explain_json(
            proxiima_storage_pg::vector_index::heads_first_sql_for_tests(),
        ))
        .bind(2_000_i64)
        .fetch_one(&mut *tx)
        .await?;
        let first_rendered = serde_json::to_string_pretty(&first_plan)?;
        assert!(
            !seq_scans(&first_plan, "embedding_heads"),
            "heads_first must not sequentially scan embedding_heads; plan:\n{first_rendered}"
        );
        assert!(
            !first_rendered.contains("\"Node Type\": \"Sort\""),
            "heads_first must not sort embedding_heads; plan:\n{first_rendered}"
        );
        let first_eh = scan_of(&first_plan, "embedding_heads")
            .unwrap_or_else(|| panic!("heads_first must scan embedding_heads; plan:\n{first_rendered}"));
        assert_eq!(
            first_eh.get("Index Name").and_then(serde_json::Value::as_str),
            Some("embedding_heads_sweep_key_idx"),
            "heads_first must use embedding_heads_sweep_key_idx; plan:\n{first_rendered}"
        );

        let sweep_plan: serde_json::Value = sqlx::query_scalar(explain_json(
            proxiima_storage_pg::vector_index::heads_after_sql_for_tests(),
        ))
        .bind(Uuid::now_v7())
        .bind("sweep-model")
        .bind(1024_i16)
        .bind(2_000_i64)
        .fetch_one(&mut *tx)
        .await?;
        let rendered = serde_json::to_string_pretty(&sweep_plan)?;
        assert!(
            !seq_scans(&sweep_plan, "embedding_heads"),
            "heads_after must not sequentially scan embedding_heads; plan:\n{rendered}"
        );
        assert!(
            !rendered.contains("\"Node Type\": \"Sort\""),
            "heads_after must not sort embedding_heads; plan:\n{rendered}"
        );
        let after_eh = scan_of(&sweep_plan, "embedding_heads")
            .unwrap_or_else(|| panic!("heads_after must scan embedding_heads; plan:\n{rendered}"));
        assert_eq!(
            after_eh.get("Index Name").and_then(serde_json::Value::as_str),
            Some("embedding_heads_sweep_key_idx"),
            "heads_after must use embedding_heads_sweep_key_idx; plan:\n{rendered}"
        );
        assert!(
            after_eh
                .get("Index Cond")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|cond| cond.contains("entity_id")),
            "heads_after generic plan must seek with a tuple Index Cond on embedding_heads_sweep_key_idx; node:\n{after_eh}"
        );

        let page_ids = vec![Uuid::now_v7(); 20];
        let page_owners = vec![owner.into_inner(); 20];
        let is_head_plan: serde_json::Value = sqlx::query_scalar(explain_json(
            proxiima_storage_pg::vector_index::heads_is_head_sql_for_tests(),
        ))
        .bind(&page_ids)
        .bind(&page_owners)
        .fetch_one(&mut *tx)
        .await?;
        let is_head_rendered = serde_json::to_string_pretty(&is_head_plan)?;
        assert!(
            !seq_scans(&is_head_plan, "memory_head"),
            "heads_is_head must probe memory_head by index rather than scanning corpus-wide; plan:\n{is_head_rendered}"
        );
        assert!(
            !seq_scans(&is_head_plan, "goal"),
            "heads_is_head must probe goal by index rather than scanning corpus-wide; plan:\n{is_head_rendered}"
        );
        tx.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("host index sweep EXPLAIN failed");
}

/// A write's capacity check reads one row however long the backlog is (#491).
///
/// With 50,000 undelivered records and a fresh estimate, the statement that
/// admits a write touches `publication_backlog` alone and returns that single
/// row. The backlog is never read: the exact probe it replaces read up to
/// `max_pending` index entries of it.
#[tokio::test]
async fn a_capacity_check_reads_one_row_whatever_the_backlog() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        create_user(pool, owner.as_user()).await?;
        // Raw INSERT on purpose: bulk volume for a query-plan test, tens of thousands of rows in one statement.
        sqlx::query(
            "INSERT INTO proxiima_core.publication_outbox
                 (t, owner_id, schema_id, schema_version, event_type, event_id,
                  envelope, envelope_digest)
             SELECT uuidv7(), $1, 'core/agent-note-v1', 1, 'type', 'event-' || n,
                    '\\x00'::bytea, decode(repeat('00', 32), 'hex')
               FROM generate_series(1, 50000) AS n",
        )
        .bind(owner.into_inner())
        .execute(pool)
        .await?;
        sqlx::query(
            "UPDATE proxiima_core.publication_backlog SET pending = 50000, measured_at = now()",
        )
        .execute(pool)
        .await?;
        sqlx::raw_sql(
            "ANALYZE proxiima_core.publication_outbox; ANALYZE proxiima_core.publication_backlog",
        )
        .execute(pool)
        .await?;

        let mut explain = SqlText::new("EXPLAIN (ANALYZE, FORMAT JSON) ");
        explain.push_text(&SqlText::from(fresh_backlog_estimate_sql_for_tests()));
        let plan: serde_json::Value = sqlx::query_scalar(explain)
            .bind(30.0_f64)
            .fetch_one(pool)
            .await?;
        let rendered = plan.to_string();
        assert!(
            scan_of(&plan, "publication_backlog").is_some(),
            "the check reads the estimate; plan:\n{rendered}"
        );
        assert!(
            scan_of(&plan, "publication_outbox").is_none(),
            "the check must not read the backlog; plan:\n{rendered}"
        );
        let rows = plan[0]["Plan"]["Actual Rows"].as_f64().unwrap_or(f64::MAX);
        assert!(rows <= 1.0, "one row, not {rows}; plan:\n{rendered}");
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("capacity check EXPLAIN failed");
}

/// An erase reads the uploads of its blobs by blob, not by scanning the store's
/// uploads (#3596).
///
/// 30,000 uploads of other owners beside the erased owner's one blob: the
/// fence-keys read and the unreferenced-blob sweep reach the upload through
/// `blob_uploads_blob_id_idx` with `enable_seqscan` left on, and a blob row
/// leaves with its foreign-key check answered by the same index.
#[tokio::test]
async fn a_blob_erase_reads_its_uploads_through_the_blob_index() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        create_user(pool, owner.as_user()).await?;
        // Raw INSERT on purpose: bulk volume for a query-plan test, tens of thousands of rows in one statement.
        sqlx::query(
            "WITH b AS (
                 INSERT INTO proxiima_core.blob (blob_id, owner_id, schema_id, content_hash)
                 SELECT uuidv7(), $1, 'blob/x', sha256(convert_to(n::text, 'UTF8'))
                   FROM generate_series(1, 30000) AS n
                 RETURNING blob_id, owner_id
             )
             INSERT INTO proxiima_core.blob_uploads
                 (upload_id, owner_id, bucket, object_key, filename, mime, expected_byte_len,
                  status, blob_id, expires_at, object_store)
             SELECT u, owner_id, 'b', 'objects/' || u::text, 'f', 'text/plain', 10,
                    'completed', blob_id, now() + interval '1 day', 'obj:main'
               FROM (SELECT uuidv7() AS u, blob_id, owner_id FROM b) AS rows",
        )
        .bind(owner.into_inner())
        .execute(pool)
        .await?;
        sqlx::raw_sql("ANALYZE proxiima_core.blob; ANALYZE proxiima_core.blob_uploads")
        .execute(pool)
        .await?;
        let blob: Uuid = sqlx::query_scalar("SELECT blob_id FROM proxiima_core.blob LIMIT 1")
            .fetch_one(pool)
            .await?;

        let mut tx = pg.platform_scope_for_host().begin().await?;
        let fence = explain_json(
            proxiima_storage_pg::access::upload_keys::upload_fence_keys_sql_for_tests(),
        );
        let plan: serde_json::Value = sqlx::query_scalar(fence)
            .bind(vec![blob])
            .bind(proxiima_core::ledger!(Proxiima.Citations.canonicalPrefix))
            .fetch_one(&mut *tx)
            .await?;
        assert!(
            !seq_scans(&plan, "blob_uploads")
                && plan.to_string().contains("blob_uploads_blob_id_idx"),
            "the fence keys must read the blob index; plan:\n{plan}"
        );
        let sweep = explain_json(
            proxiima_storage_pg::verbs::forget::gc_unreferenced_blobs_sql_for_tests(),
        );
        let plan: serde_json::Value = sqlx::query_scalar(sweep)
            .bind(vec![blob])
            .bind(owner.into_inner())
            .bind(proxiima_core::ledger!(Proxiima.Citations.canonicalPrefix))
            .bind(proxiima_core::ledger!(Proxiima.Citations.transferPrefix))
            .fetch_one(&mut *tx)
            .await?;
        assert!(
            !seq_scans(&plan, "blob_uploads"),
            "the sweep must not scan the store's uploads; plan:\n{plan}"
        );
        // The foreign-key check of a blob delete asks `blob_uploads` for the blob.
        let plan: serde_json::Value = sqlx::query_scalar(
            "EXPLAIN (FORMAT JSON, COSTS OFF)
             SELECT 1 FROM ONLY proxiima_core.blob_uploads x WHERE x.blob_id = $1 FOR KEY SHARE OF x",
        )
        .bind(blob)
        .fetch_one(&mut *tx)
        .await?;
        assert!(
            plan.to_string().contains("blob_uploads_blob_id_idx"),
            "the foreign-key check must read the blob index; plan:\n{plan}"
        );
        tx.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("blob erase EXPLAIN failed");
}

/// Sequential scans started, and rows deleted, per erased table.
async fn erase_counts(
    pool: &sqlx::PgPool,
) -> Result<std::collections::BTreeMap<String, (i64, i64)>, sqlx::Error> {
    sqlx::query("SELECT pg_stat_clear_snapshot()")
        .execute(pool)
        .await?;
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT relname::text, seq_scan, n_tup_del FROM pg_stat_user_tables
          WHERE schemaname = 'proxiima_core'
            AND relname IN ('sketch', 'embedding_heads', 'embeddings',
                            'publication_outbox', 'publication_origin')",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(n, s, d)| (n, (s, d))).collect())
}

/// An owner erase reaches the rows it deletes through their keys, not by
/// reading every owner's table (#3596).
///
/// A small group beside a bystander with 5,000 memories, each with a sketch,
/// an embedding, a publication record and its origin. Erasing the small group
/// must not start a sequential scan of those tables: each table's statistics
/// say how many scans the erase started.
#[tokio::test]
async fn an_owner_erase_does_not_scan_other_owners_tables() {
    use proxiima_core::GroupId;
    use proxiima_core::owner_inverse::{
        EraseAuthorization, OwnerEraseOutcome, OwnerEraseTarget, OwnerSurfaces,
    };
    use proxiima_core::storage_ports::OwnerInversePort;
    use proxiima_storage_pg::test_fixtures::create_group;

    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let target = GroupId::new(Uuid::now_v7());
        let bystander = GroupId::new(Uuid::now_v7());
        create_group(pool, target).await?;
        create_group(pool, bystander).await?;
        for (owner, count) in [(target, 40_i32), (bystander, 5_000_i32)] {
            // Raw INSERT on purpose: bulk volume for a query-plan test, tens of thousands of rows in one statement.
            sqlx::query(
                "WITH s AS (SELECT uuidv7() AS handle, uuidv7() AS t FROM generate_series(1, $2::int)),
                 memory AS (
                     INSERT INTO proxiima_core.memory (handle, t, kind, owner_id, schema_id, occurred_at, \"by\")
                     SELECT handle, t, 'fact', $1, 'erase/x', now(), '00000000-0000-0000-0000-000000000509'::uuid FROM s),
                 head AS (
                     INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
                     SELECT handle, 'fact', 'erase/x', $1, t FROM s),
                 sketch AS (
                     INSERT INTO proxiima_core.sketch (t, owner_id, kind, text)
                     SELECT t, $1, 'fact', 'sketch' FROM s),
                 origin AS (
                     INSERT INTO proxiima_core.publication_origin (t, original_owner_id, source_id)
                     SELECT t, $1, NULL FROM s),
                 outbox AS (
                     INSERT INTO proxiima_core.publication_outbox
                         (t, owner_id, schema_id, schema_version, event_type, event_id,
                          envelope, envelope_digest, state, published_at)
                     SELECT t, $1, 'core/x', 1, 'type', 'e-' || t, '\\x00'::bytea,
                            decode(repeat('00', 32), 'hex'), 'published', now() FROM s),
                 heads AS (
                     INSERT INTO proxiima_core.embedding_heads (entity_id, model_id, embedding_version, owner_id, dim)
                     SELECT t, 'm', 1, $1, 384 FROM s)
                 INSERT INTO proxiima_core.embeddings (entity_id, model_id, dim, embedding_version, vec, owner_id)
                 SELECT t, 'm', 384, 1, array_fill(0.5::real, ARRAY[384])::vector, $1 FROM s",
            )
            .bind(owner.into_inner())
            .bind(count)
            .execute(pool)
            .await?;
        }
        sqlx::raw_sql("ANALYZE proxiima_core.memory; ANALYZE proxiima_core.sketch;
             ANALYZE proxiima_core.publication_origin; ANALYZE proxiima_core.publication_outbox;
             ANALYZE proxiima_core.embedding_heads; ANALYZE proxiima_core.embeddings")
        .execute(pool)
        .await?;

        // Sequential scans started, and rows deleted, per table, as the
        // statistics collector has them (`erase_counts`). Another backend's
        // counts arrive when it goes idle, so the deletes are the event to wait for.
        let before = erase_counts(pool).await?;
        let auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::GroupOwner {
            group_id: target,
        });
        let outcome = pg
            .erase_group_owner(
                &auth,
                target,
                &OwnerSurfaces::for_registry(
                    &proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests(),
                ),
            )
            .await?;
        assert!(matches!(outcome, OwnerEraseOutcome::Completed { .. }));
        let mut after = erase_counts(pool).await?;
        for _ in 0..100 {
            if after.iter().all(|(table, (_, deleted))| *deleted > before[table].1) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            after = erase_counts(pool).await?;
        }
        for (table, (scans, deleted)) in &after {
            assert!(
                *deleted > before[table].1,
                "the statistics never showed the erase's deletes from {table}"
            );
            assert_eq!(
                *scans, before[table].0,
                "the erase scanned {table} sequentially"
            );
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("owner erase scan test failed");
}

/// Every table a forget deletes from by key has an index led by that key
/// (#3596).
///
/// The legs come from the declarations, so a table declared later is held to
/// the same rule. A plan cannot show this: with an index that merely contains
/// the column, the planner reads the whole index.
#[tokio::test]
async fn every_forget_leg_has_an_index_led_by_its_key() {
    use proxiima_core::owner_inverse::OwnerSurfaces;
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let surfaces = OwnerSurfaces::for_registry(
            &proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests(),
        );
        let legs = surfaces.generated_forget_legs();
        assert!(!legs.is_empty(), "the shipped spiice declares forget legs");
        for (table, key_column) in legs {
            let led: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_index i
                       JOIN pg_attribute a
                         ON a.attrelid = i.indrelid AND a.attnum = i.indkey[0]
                      WHERE i.indrelid = $1::regclass AND i.indpred IS NULL
                        AND a.attname = $2)",
            )
            .bind(table)
            .bind(key_column)
            .fetch_one(pg.pool_for_tests())
            .await?;
            assert!(
                led,
                "{table} needs an index led by {key_column} for its forget leg"
            );
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("forget leg index check failed");
}

const LONG_TALK_TURNS: i32 = 400;

/// The rows a node of an analyzed plan handled over all its loops, those it
/// filtered out counted.
fn rows_through(node: &serde_json::Value) -> f64 {
    let of = |key: &str| node[key].as_f64().unwrap_or(0.0);
    (of("Actual Rows") + of("Rows Removed by Filter") + of("Rows Removed by Join Filter"))
        * of("Actual Loops")
}

/// The turn rows the nodes of an analyzed plan read, together.
fn turns_read(node: &serde_json::Value) -> f64 {
    let here = if node["Relation Name"] == "utterance_v1" {
        rows_through(node)
    } else {
        0.0
    };
    node["Plans"]
        .as_array()
        .into_iter()
        .flatten()
        .map(turns_read)
        .fold(here, std::ops::Add::add)
}

/// The most rows any one node of an analyzed plan handled.
fn most_rows_through_a_node(node: &serde_json::Value) -> f64 {
    node["Plans"]
        .as_array()
        .into_iter()
        .flatten()
        .map(most_rows_through_a_node)
        .fold(rows_through(node), f64::max)
}

/// A page of one conversation is driven by the hash index on its ID, under
/// the reader's row security, however many turns other conversations hold.
#[tokio::test]
async fn a_conversation_page_reads_the_conversation_index() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let reader = Uuid::now_v7();
        create_user(pool, UserId::new(reader)).await?;
        // Raw INSERTs on purpose: bulk volume. Heads first, then admissions
        // and their rows in one transaction, as `seed_projection_corpus` does.
        sqlx::query(
            "INSERT INTO proxiima_core.memory_head (handle, kind, schema_id, owner_id, t)
             SELECT uuidv7(), 'fact', 'core/utterance-v1', $1, uuidv7()
               FROM generate_series(1, $2)",
        )
        .bind(reader)
        .bind(CORPUS_ROWS)
        .execute(pool)
        .await?;
        let mut stamped = pool.begin().await?;
        sqlx::query(
            "LOCK TABLE proxiima_core.memory, proxiima_core.goal IN SHARE ROW EXCLUSIVE MODE",
        )
        .execute(&mut *stamped)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.memory
                 (handle, t, kind, owner_id, schema_id, sidecar_tables, occurred_at, \"by\", via)
             SELECT h.handle, h.t, 'fact', $1, 'core/utterance-v1',
                    ARRAY['proxiima_core.utterance_v1'], uuid_extract_timestamp(h.t),
                    '00000000-0000-0000-0000-000000000509'::uuid, NULL
               FROM proxiima_core.memory_head h
              WHERE h.owner_id = $1",
        )
        .bind(reader)
        .execute(&mut *stamped)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.utterance_v1 (t, speaker, conversation_id, text)
             SELECT m.t, CASE WHEN m.n % 3 = 0 THEN 'user' ELSE 'agent' END,
                    CASE WHEN m.n <= $2 THEN 'long talk' ELSE 'conversation ' || m.n % 180 END,
                    'said'
               FROM (SELECT t, row_number() OVER (ORDER BY t) AS n
                       FROM proxiima_core.memory
                      WHERE owner_id = $1) m",
        )
        .bind(reader)
        .bind(i64::from(LONG_TALK_TURNS))
        .execute(&mut *stamped)
        .await?;
        stamped.commit().await?;
        sqlx::raw_sql(
            "VACUUM (ANALYZE) proxiima_core.memory_head, proxiima_core.memory,
                 proxiima_core.utterance_v1",
        )
        .execute(pool)
        .await?;

        let (runtime_url, _) = split_role_urls(&db_name).await?;
        let mut session = sqlx::PgConnection::connect(&runtime_url).await?;
        let mut tx = session.begin().await?;
        bind_reader_scope(&mut tx, reader, None).await?;
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut *tx)
            .await?;
        let plan: serde_json::Value =
            sqlx::query_scalar(explain_json(conversation_listing_sql_for_tests()))
                .bind(vec![reader])
                .bind(vec!["core/utterance-v1"])
                .bind("conversation 7")
                .bind(time::OffsetDateTime::UNIX_EPOCH)
                .bind(Uuid::nil())
                .fetch_one(&mut *tx)
                .await?;
        let plan = plan.to_string();
        assert!(
            plan.contains("utterance_v1_conversation_idx"),
            "the conversation index drives the page: {plan}"
        );
        let next: serde_json::Value =
            sqlx::query_scalar(explain_json(turns_around_sql_for_tests()))
                .bind(vec![Uuid::nil()])
                .bind("core/utterance-v1")
                .fetch_one(&mut *tx)
                .await?;
        let next = next.to_string();
        assert!(
            next.contains("utterance_v1_conversation_idx"),
            "the conversation index finds the next turn: {next}"
        );
        // Several hits of one long conversation read it once between them, and
        // no turn of another.
        let hits: Vec<Uuid> = sqlx::query_scalar(
            "SELECT t FROM proxiima_core.utterance_v1
              WHERE conversation_id = 'long talk' ORDER BY t LIMIT 8",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut explain = SqlText::new("EXPLAIN (ANALYZE, FORMAT JSON, COSTS OFF, TIMING OFF) ");
        explain.push_text(&turns_around_sql_for_tests());
        let run: serde_json::Value = sqlx::query_scalar(explain)
            .bind(hits.clone())
            .bind("core/utterance-v1")
            .fetch_one(&mut *tx)
            .await?;
        // The conversation once, and by key each hit, the turn after it, the
        // person's next one and the one it replies to.
        let turns = turns_read(&run[0]["Plan"]);
        let by_key = 4.0 * f64::from(u32::try_from(hits.len())?);
        assert!(
            turns <= f64::from(LONG_TALK_TURNS) + by_key,
            "no node reads turns outside the conversation ({turns} rows): {run}"
        );
        let most = most_rows_through_a_node(&run[0]["Plan"]);
        assert!(
            most <= f64::from(2 * LONG_TALK_TURNS),
            "no node handles the conversation once per hit ({most} rows): {run}"
        );
        tx.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("conversation plan check failed");
}

/// A turn write asks for the noted sentences of its conversation through the
/// index on the conversation, and a conversation without any reads no
/// sentence, however many others hold.
#[tokio::test]
async fn decision_arrival_reads_the_conversation_index() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let person = Uuid::now_v7();
        create_user(pool, UserId::new(person)).await?;
        // Raw INSERT on purpose: bulk volume. The rows stand for decisions
        // this test does not need, so their references are not checked.
        let mut seeded = pool.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *seeded)
            .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.decision_sentence_original
                 (t, slot, owner_id, noted_in, noted_by, words, speaker, proof, recorded_apart,
                  place, conversation_id)
             SELECT v.t, uuidv7(), $1, v.t, $1, 'said', 'person', 'noted', false,
                    '\\x00'::bytea, 'conversation ' || n % 200
               FROM (SELECT uuidv7() AS t, n FROM generate_series(1, $2) AS n) v",
        )
        .bind(person)
        .bind(CORPUS_ROWS)
        .execute(&mut *seeded)
        .await?;
        seeded.commit().await?;
        sqlx::raw_sql("VACUUM (ANALYZE) proxiima_core.decision_sentence_original")
            .execute(pool)
            .await?;

        let (runtime_url, _) = split_role_urls(&db_name).await?;
        let mut session = sqlx::PgConnection::connect(&runtime_url).await?;
        let mut tx = session.begin().await?;
        bind_reader_scope(&mut tx, person, None).await?;
        for (conversation, read) in [("conversation 7", 20), ("another conversation", 0)] {
            let mut explain = SqlText::new("EXPLAIN (ANALYZE, FORMAT JSON) ");
            explain.push(noted_sentences_sql_for_tests());
            let plan: serde_json::Value = sqlx::query_scalar(explain)
                .bind(vec![person])
                .bind(vec![conversation])
                .bind(vec![time::OffsetDateTime::UNIX_EPOCH])
                .bind(300.0_f64)
                .fetch_one(&mut *tx)
                .await?;
            let mut scans = Vec::new();
            sentence_scans(&plan[0]["Plan"], &mut scans);
            assert!(
                scans.iter().all(|(node, _)| !node.contains("Seq Scan")),
                "{plan:#}"
            );
            assert!(
                plan.to_string()
                    .contains("decision_sentence_original_conversation_idx"),
                "{plan:#}"
            );
            let sentences: f64 = scans.iter().map(|(_, rows)| rows).sum();
            assert!((sentences - f64::from(read)).abs() < 0.5, "{plan:#}");
        }
        tx.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("noted sentence plan check failed");
}

/// The scans of the original sentences in `plan`, with the rows each read.
fn sentence_scans(plan: &serde_json::Value, scans: &mut Vec<(String, f64)>) {
    if plan["Relation Name"] == "decision_sentence_original" {
        let number = |key: &str| plan[key].as_f64().unwrap_or_default();
        scans.push((
            plan["Node Type"].as_str().unwrap_or_default().to_owned(),
            (number("Actual Rows") + number("Rows Removed by Filter")) * number("Actual Loops"),
        ));
    }
    for child in plan["Plans"].as_array().into_iter().flatten() {
        sentence_scans(child, scans);
    }
}

/// `owners` other Owners, each with 100 embedding heads and index debt on
/// every one of them.
// Raw INSERT on purpose: bulk volume for a plan test.
async fn seed_owing_neighbours(pool: &sqlx::PgPool, owners: i32) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    // A test server commits asynchronously, and VACUUM marks a page
    // all-visible only once its rows' commit record is flushed.
    sqlx::query("SET LOCAL synchronous_commit = on")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "WITH neighbours AS (
             INSERT INTO proxiima_core.owners (owner_id, kind)
             SELECT uuidv7(), 'personal' FROM generate_series(1, $1)
             RETURNING owner_id
         ), heads AS (
             INSERT INTO proxiima_core.embedding_heads
                 (entity_id, model_id, embedding_version, owner_id, dim)
             SELECT uuidv7(), 'plan-a', 1, owner_id, 384
               FROM neighbours, generate_series(1, 100)
             RETURNING entity_id, model_id, dim, owner_id
         )
         INSERT INTO proxiima_core.vector_index_debt (entity_id, model_id, dim, owner_id, op)
         SELECT entity_id, model_id, dim, owner_id, 'head' FROM heads",
    )
    .bind(owners)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    for table in [
        "owners",
        "memory",
        "memory_head",
        "embedding_heads",
        "vector_index_debt",
    ] {
        let mut vacuum = SqlText::new("VACUUM (ANALYZE) proxiima_core.");
        vacuum.push(table);
        sqlx::raw_sql(vacuum).execute(pool).await?;
    }
    Ok(())
}

/// The rows the plan's scans of `relation` read: returned or filtered out.
fn relation_rows_read(plan: &serde_json::Value, relation: &str) -> f64 {
    let number = |key: &str| plan[key].as_f64().unwrap_or_default();
    let here = if plan["Relation Name"] == relation {
        (number("Actual Rows") + number("Rows Removed by Filter")) * number("Actual Loops")
    } else {
        0.0
    };
    here + plan["Plans"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|child| relation_rows_read(child, relation))
        .sum::<f64>()
}

/// What one run of the coverage statement read.
#[derive(Debug)]
struct CoverageRead {
    series_head_rows: f64,
    debt_rows: f64,
    head_rows: f64,
    buffers: i64,
}

/// `owner`'s coverage as the platform login runs it, under each plan mode, on
/// a host index and on pgvector.
async fn read_coverage_plans(
    pg: &PgStorage,
    owner: Uuid,
) -> Result<Vec<(&'static str, bool, CoverageRead)>, Box<dyn std::error::Error>> {
    let platform = pg.platform_scope_for_host();
    let mut reads = Vec::new();
    for (mode, set_mode) in [
        ("custom", "SET LOCAL plan_cache_mode = force_custom_plan"),
        ("generic", "SET LOCAL plan_cache_mode = force_generic_plan"),
    ] {
        for host_index in [true, false] {
            let mut tx = platform.begin().await?;
            sqlx::raw_sql(set_mode).execute(&mut *tx).await?;
            let mut prepare =
                SqlText::new("PREPARE coverage(uuid, text[], text[], smallint[], boolean) AS ");
            prepare.push(embedding_coverage_sql_for_tests());
            sqlx::raw_sql(prepare).execute(&mut *tx).await?;
            let mut explain =
                SqlText::new("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) EXECUTE coverage('");
            explain
                .push_uuid(owner)
                .push("', '{}', '{}', '{}', ")
                .push(if host_index { "true)" } else { "false)" });
            let row = sqlx::raw_sql(explain).fetch_one(&mut *tx).await?;
            let plan: serde_json::Value = sqlx::Row::try_get(&row, 0)?;
            sqlx::raw_sql("DEALLOCATE coverage")
                .execute(&mut *tx)
                .await?;
            tx.rollback().await?;
            let top = &plan[0]["Plan"];
            reads.push((
                mode,
                host_index,
                CoverageRead {
                    series_head_rows: relation_rows_read(top, "memory_head"),
                    debt_rows: relation_rows_read(top, "vector_index_debt"),
                    head_rows: relation_rows_read(top, "embedding_heads"),
                    buffers: top["Shared Hit Blocks"].as_i64().unwrap_or_default()
                        + top["Shared Read Blocks"].as_i64().unwrap_or_default(),
                },
            ));
        }
    }
    Ok(reads)
}

/// One Owner's embedding coverage reads that Owner's heads and index debt:
/// three times as many heads and debt rows of other Owners leave it reading
/// the same rows.
#[tokio::test]
async fn an_owners_embedding_coverage_reads_that_owners_rows() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        create_user(pool, owner.as_user()).await?;
        let mut notes = Vec::new();
        for _ in 0..20 {
            let note = TestNote::new("Coverage", "a memory with a head")
                .create(&pg, owner)
                .await?;
            notes.push(note.memory_id.into_inner());
        }
        // A head in one space each, five in a second; debt that names the
        // Owner with and without a head, and debt that names another on a
        // head the Owner holds.
        sqlx::query(
            "INSERT INTO proxiima_core.embedding_heads
                 (entity_id, model_id, embedding_version, owner_id, dim)
             SELECT entity, 'plan-a', 1, $1, 384 FROM unnest($2::uuid[]) AS entity
             UNION ALL
             SELECT entity, 'plan-b', 1, $1, 768 FROM unnest($2[1:5]::uuid[]) AS entity",
        )
        .bind(owner.into_inner())
        .bind(&notes)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.vector_index_debt (entity_id, model_id, dim, owner_id, op)
             SELECT entity, 'plan-a', 384, $1, 'head' FROM unnest($2[1:4]::uuid[]) AS entity
             UNION ALL
             SELECT uuidv7(), 'plan-a', 384, $1, 'delete' FROM generate_series(1, 4)
             UNION ALL
             SELECT entity, 'plan-a', 384, uuidv7(), 'owner' FROM unnest($2[5:8]::uuid[]) AS entity",
        )
        .bind(owner.into_inner())
        .bind(&notes)
        .execute(pool)
        .await?;

        seed_owing_neighbours(pool, 40).await?;
        let before = read_coverage_plans(&pg, owner.into_inner()).await?;
        seed_owing_neighbours(pool, 80).await?;
        let after = read_coverage_plans(&pg, owner.into_inner()).await?;

        for ((mode, host_index, before), (_, _, after)) in before.iter().zip(&after) {
            let label = format!("{mode} plan, host index {host_index}: {before:?} then {after:?}");
            assert_eq!(*host_index, before.debt_rows > 0.0, "{label}");
            assert!(before.head_rows > 0.0, "{label}");
            assert!(
                (after.debt_rows - before.debt_rows).abs() < 0.5,
                "other Owners' index debt is read: {label}"
            );
            assert!(
                (after.head_rows - before.head_rows).abs() < 0.5,
                "other Owners' heads are read: {label}"
            );
            assert!(
                after.buffers <= before.buffers + before.buffers / 4,
                "the read grew with other Owners' rows: {label}"
            );
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("embedding coverage plan check failed");
}

/// The reader's memories, and the neighbours that hold nearly every row of a
/// store with uneven owners.
const COVERAGE_READER_NOTES: i32 = 20;
const COVERAGE_NEIGHBOURS: usize = 11;
const COVERAGE_NEIGHBOUR_NOTES: i32 = 2_000;

/// One Owner's embedding coverage reads no other Owner's series heads, even
/// where the average Owner holds so much that a plan made for any Owner would
/// walk them all.
#[tokio::test]
async fn an_owners_embedding_coverage_walks_its_own_series_heads() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let reader = Uuid::now_v7();
        let mut owners = vec![(reader, COVERAGE_READER_NOTES)];
        owners.extend(
            (0..COVERAGE_NEIGHBOURS).map(|_| (Uuid::now_v7(), COVERAGE_NEIGHBOUR_NOTES)),
        );
        seed_owners_corpus(pool, &owners, reader, i64::from(COVERAGE_READER_NOTES)).await?;
        sqlx::raw_sql(
            "VACUUM (ANALYZE) proxiima_core.owners, proxiima_core.memory,
                 proxiima_core.memory_head, proxiima_core.embedding_heads,
                 proxiima_core.embeddings",
        )
        .execute(pool)
        .await?;
        let own = f64::from(COVERAGE_READER_NOTES);
        for (mode, host_index, read) in read_coverage_plans(&pg, reader).await? {
            assert!(
                (read.series_head_rows - own).abs() < 0.5,
                "other Owners' series heads are read: {mode} plan, host index {host_index}: {read:?}"
            );
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("embedding coverage series head check failed");
}

#[tokio::test]
async fn no_old_turns_reads_no_history() -> Result<(), Box<dyn std::error::Error>> {
    let (pg, _db) = proxiima_storage_pg::test_fixtures::fresh_pg("no_old_turns").await;
    let owner = Uuid::now_v7();
    let mut tx = pg.pool_for_tests().begin().await?;
    for size in [1_000, 9_000] {
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.memory (handle,t,kind,owner_id,schema_id,occurred_at,\"by\")
                         SELECT uuidv7(),uuidv7(),'fact',$1,'core/utterance-v1',now(),$1
                         FROM generate_series(1,$2)",
        )
        .bind(owner)
        .bind(size)
        .execute(&mut *tx)
        .await?;
        sqlx::raw_sql("SET LOCAL session_replication_role = origin; ANALYZE proxiima_core.memory")
            .execute(&mut *tx)
            .await?;
        let mut explain = SqlText::new("EXPLAIN (ANALYZE, FORMAT JSON, COSTS OFF) ");
        explain.push(proxiima_storage_pg::verbs::conversation_turns_before_sql_for_tests());
        let plan: serde_json::Value = sqlx::query_scalar(explain)
            .bind(owner)
            .bind(time::OffsetDateTime::UNIX_EPOCH)
            .bind(vec!["kept"])
            .bind(20_i64)
            .bind(None::<Vec<Uuid>>)
            .persistent(false)
            .fetch_one(&mut *tx)
            .await?;
        let root = &plan[0]["Plan"];
        assert_eq!(root["Actual Rows"].as_f64(), Some(0.0));
        assert!(relation_rows_read(root, "memory") == 0.0, "{plan}");
        assert_plan_names(root, "memory_owner_schema_occurred_idx");
    }
    Ok(())
}

#[tokio::test]
async fn inbound_page_probes_the_pin_index_under_rls() -> Result<(), Box<dyn std::error::Error>> {
    let (pg, _db) = proxiima_storage_pg::test_fixtures::fresh_pg("inbound_plan").await;
    let pool = pg.pool_for_tests();
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    create_user(pool, owner.as_user()).await?;
    let target = TestMemory::fact()
        .create(&pg, owner)
        .await?
        .memory_id
        .into_inner();
    for _ in 0..20 {
        TestMemory::fact()
            .refs(vec![target])
            .create(&pg, owner)
            .await?;
    }
    seed_projection_corpus(pool, owner, "decoy", 99_979).await?;
    sqlx::raw_sql("VACUUM ANALYZE proxiima_core.memory")
        .execute(pool)
        .await?;
    let probes = "SELECT idx_scan FROM pg_stat_user_indexes
                   WHERE schemaname='proxiima_core' AND indexrelname='memory_refs_gin'";
    let initial: i64 = sqlx::query_scalar(probes).fetch_one(pool).await?;
    let mut tx = pg.clone_pool_for_backend().begin().await?;
    bind_reader_scope(&mut tx, owner.into_inner(), None).await?;
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT row_security_active('proxiima_core.memory')")
            .fetch_one(&mut *tx)
            .await?
    );
    let mut explain = SqlText::new("EXPLAIN (ANALYZE, FORMAT JSON, COSTS OFF) ");
    explain.push_text(&inbound_pin_sql_for_tests(
        SupersessionStatus::HeadsOnly,
        proxiima_core::InboundPinFilter::Only(EdgeKind::Reference),
        PinTargetKind::Memory,
    ));
    let before = memory_tuples_read(&mut tx).await?;
    let plan: serde_json::Value = sqlx::query_scalar(explain)
        .bind(vec![target])
        .bind(vec![owner.into_inner()])
        .bind(None::<Uuid>)
        .bind(20_i64)
        .fetch_one(&mut *tx)
        .await?;
    let reads = memory_tuples_read(&mut tx).await? - before;
    eprintln!("page reads {reads}, plan {plan}");
    assert_eq!(plan[0]["Plan"]["Actual Rows"].as_f64(), Some(20.0));
    assert!(reads < 500, "read {reads} rows");
    // EXPLAIN hides the definer's nested plan. Read the actual index counters.
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let observed: i64 = sqlx::query_scalar(probes).fetch_one(pool).await?;
    assert!(observed > initial, "expected a memory_refs_gin probe");
    Ok(())
}

/// The reader's notes in a store where most rows are its own, so a plan that
/// walks the whole table looks cheap.
const MOST_NOTES: i32 = 3_000;

/// The count of a reader's current memories asks the Goal route the same few
/// times however many notes another owner holds. The row policy asks it for
/// each row of another owner that no cheaper condition has ruled out, and one
/// ask costs far more than reading the row.
#[tokio::test]
async fn a_memory_count_asks_no_goal_route_about_other_owners_rows() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        // Sessions opened from here on count function calls.
        sqlx::raw_sql(
            "DO $track$ BEGIN
                 EXECUTE format('ALTER DATABASE %I SET track_functions = ''all''',
                                current_database());
             END $track$",
        )
        .execute(pool)
        .await?;
        let reader = Uuid::now_v7();
        seed_owners_corpus(pool, &[(reader, MOST_NOTES)], reader, 0).await?;
        let (runtime_url, _) = split_role_urls(&db_name).await?;
        let mut asked = Vec::new();
        for neighbour_notes in [100, 500] {
            let neighbour = Uuid::now_v7();
            seed_owners_corpus(pool, &[(neighbour, neighbour_notes)], neighbour, 0).await?;
            sqlx::raw_sql("VACUUM (ANALYZE) proxiima_core.memory, proxiima_core.memory_head")
                .execute(pool)
                .await?;
            let mut session = sqlx::PgConnection::connect(&runtime_url).await?;
            let mut tx = session.begin().await?;
            bind_reader_scope(&mut tx, reader, Some(&reader.to_string())).await?;
            let counted = sqlx::query(live_heads_count_sql_for_tests())
                .bind(vec![reader])
                .fetch_all(&mut *tx)
                .await?;
            assert_eq!(counted.len(), 1, "every note is a Fact");
            let facts: i64 = sqlx::Row::try_get(&counted[0], 1)?;
            assert_eq!(facts, i64::from(MOST_NOTES));
            asked.push(goal_reads(&mut tx).await?.0);
        }
        assert!(asked[0] > 0, "the calls are counted: {asked:?}");
        assert_eq!(asked[0], asked[1], "calls beside 100, then 600 other notes");
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("memory count plan check failed");
}

/// A listing of current notes on the observation clock reads the rows it
/// lists, each with its head: seven times as many observations of the reader's
/// own leave it reading the same number, for the newest ones and for the last
/// ones before a day long ago.
#[tokio::test]
async fn an_observed_listing_reads_the_rows_it_lists() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone()).await?;
        let pool = pg.pool_for_tests();
        let (runtime_url, _) = split_role_urls(&db_name).await?;
        let reader = OwnerId::from(UserId::new(Uuid::now_v7()));
        for notes in [500, 3_000] {
            seed_projection_corpus(pool, reader, "observed", notes).await?;
            sqlx::raw_sql("VACUUM (ANALYZE) proxiima_core.memory, proxiima_core.memory_head")
                .execute(pool)
                .await?;
            let twentieth: time::OffsetDateTime = sqlx::query_scalar(
                "SELECT occurred_at FROM proxiima_core.memory ORDER BY occurred_at OFFSET 19 LIMIT 1",
            )
            .fetch_one(pool)
            .await?;
            let mut session = sqlx::PgConnection::connect(&runtime_url).await?;
            let mut tx = session.begin().await?;
            let id = reader.into_inner();
            bind_reader_scope(&mut tx, id, Some(&id.to_string())).await?;
            for windowed in [false, true] {
                let mut explain = SqlText::new("EXPLAIN (ANALYZE, FORMAT JSON) ");
                explain.push_text(&observed_listing_sql_for_tests(windowed));
                let mut run = sqlx::query_scalar(explain)
                    .bind(vec![id])
                    .bind(vec!["core/agent-note-v1", "core/utterance-v1"]);
                if windowed {
                    run = run
                        .bind(uuid::Uuid::nil())
                        .bind(uuid::Uuid::max())
                        .bind(time::OffsetDateTime::UNIX_EPOCH)
                        .bind(twentieth);
                }
                let plan: serde_json::Value = run.fetch_one(&mut *tx).await?;
                let top = &plan[0]["Plan"];
                assert_plan_names(&plan, "memory_owner_schema_occurred_idx");
                assert_eq!(top["Actual Rows"].as_f64(), Some(9.0));
                let read = ["memory", "memory_head"].map(|table| relation_rows_read(top, table));
                assert!(
                    read.iter().all(|rows| (rows - 9.0).abs() < 0.5),
                    "{notes} more notes, windowed {windowed}: memory and head rows {read:?}"
                );
            }
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("observed listing plan check failed");
}
