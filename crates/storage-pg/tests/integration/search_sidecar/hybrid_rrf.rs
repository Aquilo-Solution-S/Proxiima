use super::*;
use proxiima_core::verbs::query::{MemorySearchPage, SearchCursor};
use proxiima_storage_pg::test_fixtures::fresh_pg;
use std::collections::{BTreeMap, BTreeSet};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const HYBRID_WINDOW: usize = proxiima_core::ledger!(Proxiima.Search.hybridWindow);

fn assert_score(actual: f32, expected: f32) {
    assert_eq!(
        actual.to_bits(),
        expected.to_bits(),
        "expected {expected}, got {actual}"
    );
}

fn hybrid_request(owner: OwnerId, query: &str) -> MemorySearchRequest {
    let mut req = search_req(owner, query);
    req.mode = SearchMode::Hybrid;
    let mut values = vec![0.0; 1024];
    values[0] = 1.0;
    req.semantic = Some(test_semantic(values));
    req
}

fn hits_by_id(
    page: &MemorySearchPage,
) -> BTreeMap<Uuid, &proxiima_core::verbs::query::MemorySearchResult> {
    page.results
        .iter()
        .map(|hit| (hit.memory_id.into_inner(), hit))
        .collect()
}

#[tokio::test]
async fn hybrid_uses_rescue_and_ranks_real_single_leg_membership() -> TestResult {
    let (pg, _guard) = fresh_pg("hybrid_rrf_legs").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let rescue = seed_note(&pg, owner, "Partial result", "quartz").await?;
    let semantic = seed_note(&pg, owner, "Concept result", "Unrelated vocabulary").await?;
    let both = seed_note(&pg, owner, "Exact result", "quartz nebula").await?;
    let zero = seed_note(&pg, owner, "Orthogonal result", "Separate vocabulary").await?;
    seed_embedding(&pg, owner, semantic, &embed_vector()).await?;
    seed_embedding(&pg, owner, both, &embed_vector_xy(0.8, 0.6)).await?;
    seed_embedding(&pg, owner, zero, &embed_vector_xy(0.0, 1.0)).await?;
    let other_owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let foreign = seed_note(&pg, other_owner, "quartz nebula", "quartz nebula").await?;
    seed_embedding(&pg, other_owner, foreign, &embed_vector()).await?;
    let projection = note_projection();
    let mut req = hybrid_request(owner, "quartz nebula");
    let hybrid = pg
        .search_memories(
            Some(&owner_scope_for_tests(&[owner])),
            &req,
            std::slice::from_ref(&projection),
        )
        .await?;
    let hits = hits_by_id(&hybrid);
    assert_eq!(hits.len(), 4);
    assert!(
        !hits.contains_key(&foreign),
        "foreign hits cannot spend RRF ranks"
    );
    assert!(hits[&rescue].lexical_score > 0.25 && hits[&rescue].lexical_score <= 0.45);
    assert_score(hits[&rescue].similarity_score, 0.0);
    assert_score(hits[&rescue].score, 0.5 / 22.0);
    assert_score(hits[&semantic].lexical_score, 0.0);
    assert_score(hits[&semantic].score, 0.5 / 21.0);
    assert_score(hits[&both].score, 0.5 / 22.0 + 0.5 / 21.0);
    assert_eq!(hybrid.results[0].memory_id.into_inner(), both);
    assert_score(hits[&zero].similarity_score, 0.0);
    assert_score(hits[&zero].score, 0.5 / 23.0);
    assert!(!hybrid.has_more);
    for mode in [SearchMode::Lexical, SearchMode::Semantic] {
        req.mode = mode;
        let pure = pg
            .search_memories(
                Some(&owner_scope_for_tests(&[owner])),
                &req,
                std::slice::from_ref(&projection),
            )
            .await?;
        for hit in pure.results {
            let fused = hits[&hit.memory_id.into_inner()];
            let raw = if mode == SearchMode::Lexical {
                hit.lexical_score
            } else {
                hit.similarity_score
            };
            assert_score(hit.score, raw);
            assert_score(
                hit.lexical_score,
                if mode == SearchMode::Lexical {
                    fused.lexical_score
                } else {
                    0.0
                },
            );
            assert_score(
                hit.similarity_score,
                if mode == SearchMode::Semantic {
                    fused.similarity_score
                } else {
                    0.0
                },
            );
        }
    }
    Ok(())
}

/// A semantic page takes the admission rows of its leg's last round; a
/// lexical or hybrid page admits its hits in one statement. Either way a
/// result carries what a listing, which admits every head itself, reports
/// for the memory, and the scores of each leg it is in. Superseded versions
/// stay out of a heads-only page in every mode.
#[tokio::test]
async fn each_leg_admits_the_rows_a_listing_admits() -> TestResult {
    let (pg, _guard) = fresh_pg("hybrid_rrf_admission").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let lexical = seed_note(&pg, owner, "Partial result", "quartz").await?;
    let semantic = seed_note(&pg, owner, "Concept result", "Unrelated vocabulary").await?;
    let both = seed_note(&pg, owner, "Exact result", "quartz nebula").await?;
    seed_embedding(&pg, owner, semantic, &embed_vector()).await?;
    seed_embedding(&pg, owner, both, &embed_vector_xy(0.8, 0.6)).await?;
    let retired = TestNote::new("Retired result", "quartz nebula")
        .create(&pg, owner)
        .await?;
    seed_embedding(&pg, owner, retired.memory_id.into_inner(), &embed_vector()).await?;
    TestNote::new("Retired result", "Separate vocabulary")
        .handle(retired.handle)
        .create(&pg, owner)
        .await?;
    let retired = retired.memory_id.into_inner();
    let projection = note_projection();
    let scope = owner_scope_for_tests(&[owner]);
    let search = |req: MemorySearchRequest| {
        let (pg, scope, projection) = (&pg, &scope, &projection);
        async move {
            pg.search_memories(Some(scope), &req, std::slice::from_ref(projection))
                .await
        }
    };
    for supersession in [
        SupersessionStatus::HeadsOnly,
        SupersessionStatus::IncludeSuperseded,
    ] {
        let mut req = hybrid_request(owner, "quartz nebula");
        req.supersession = supersession;
        req.limit = 50;
        let mut listing = req.clone();
        listing.query = None;
        listing.semantic = None;
        let listing = search(listing).await?;
        let listed = hits_by_id(&listing);
        let admitted = |page: &MemorySearchPage| {
            for hit in &page.results {
                let t = hit.memory_id.into_inner();
                let listed = listed
                    .get(&t)
                    .unwrap_or_else(|| panic!("{t} is a result the listing does not admit"));
                assert_eq!(
                    *hit,
                    proxiima_core::verbs::query::MemorySearchResult {
                        score: hit.score,
                        lexical_score: hit.lexical_score,
                        similarity_score: hit.similarity_score,
                        ..(*listed).clone()
                    },
                    "a result carries the row admission read for it"
                );
            }
        };
        let expected = |ids: &[Uuid]| {
            let mut ids = ids.to_vec();
            if supersession == SupersessionStatus::IncludeSuperseded {
                ids.push(retired);
            }
            ids.into_iter().collect::<BTreeSet<_>>()
        };

        let hybrid = search(req.clone()).await?;
        admitted(&hybrid);
        let fused = hits_by_id(&hybrid);
        assert_eq!(
            fused.keys().copied().collect::<BTreeSet<_>>(),
            expected(&[lexical, semantic, both])
        );
        req.mode = SearchMode::Lexical;
        let lexical_page = search(req.clone()).await?;
        admitted(&lexical_page);
        assert_eq!(
            hits_by_id(&lexical_page)
                .keys()
                .copied()
                .collect::<BTreeSet<_>>(),
            expected(&[lexical, both])
        );
        req.mode = SearchMode::Semantic;
        let semantic_page = search(req.clone()).await?;
        admitted(&semantic_page);
        assert_eq!(
            hits_by_id(&semantic_page)
                .keys()
                .copied()
                .collect::<BTreeSet<_>>(),
            expected(&[semantic, both])
        );
        for hit in &lexical_page.results {
            let t = hit.memory_id.into_inner();
            assert_score(fused[&t].lexical_score, hit.lexical_score);
            assert_score(hit.score, hit.lexical_score);
            assert_score(hit.similarity_score, 0.0);
        }
        for hit in &semantic_page.results {
            let t = hit.memory_id.into_inner();
            assert_score(fused[&t].similarity_score, hit.similarity_score);
            assert_score(hit.score, hit.similarity_score);
            assert_score(hit.lexical_score, 0.0);
        }
        assert_score(fused[&lexical].similarity_score, 0.0);
        assert_score(fused[&semantic].lexical_score, 0.0);
        assert!(fused[&both].lexical_score > 0.0 && fused[&both].similarity_score > 0.0);
        if supersession == SupersessionStatus::HeadsOnly {
            assert_score(fused[&both].score, 0.5 / 22.0 + 0.5 / 21.0);
            assert_score(fused[&semantic].score, 0.5 / 21.0);
            assert_score(fused[&lexical].score, 0.5 / 22.0);
        }
    }
    Ok(())
}

#[tokio::test]
async fn hybrid_min_score_keeps_either_raw_leg_and_drops_both_below_floor() -> TestResult {
    let (pg, _guard) = fresh_pg("hybrid_rrf_floor").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let lexical = seed_note(&pg, owner, "Lexical winner", "quartz nebula").await?;
    let semantic = seed_note(&pg, owner, "Semantic winner", "Unrelated vocabulary").await?;
    let both_low = seed_note(&pg, owner, "Weak winner", "quartz").await?;
    let lexical_high = seed_note(&pg, owner, "Strong phrase", "quartz nebula").await?;
    seed_embedding(&pg, owner, semantic, &embed_vector_xy(0.8, 0.6)).await?;
    seed_embedding(&pg, owner, both_low, &embed_vector_xy(0.4, 0.916_515_1)).await?;
    seed_embedding(&pg, owner, lexical_high, &embed_vector_xy(0.4, 0.916_515_1)).await?;
    let mut req = hybrid_request(owner, "quartz nebula");
    req.min_score = Some(0.5);
    let page = pg
        .search_memories(
            Some(&owner_scope_for_tests(&[owner])),
            &req,
            &[note_projection()],
        )
        .await?;
    let hits = hits_by_id(&page);
    assert_eq!(hits.len(), 3);
    assert!(!hits.contains_key(&both_low));
    assert!(hits[&lexical].lexical_score >= 0.5);
    assert!(hits[&semantic].similarity_score >= 0.5);
    assert_score(hits[&semantic].score, 0.5 / 21.0);
    assert!(hits[&lexical_high].similarity_score < 0.5);
    assert!(
        hits[&lexical_high].similarity_score > 0.0,
        "keep raw score even when its leg fails the floor"
    );
    let mut lexical_hits = [hits[&lexical], hits[&lexical_high]];
    lexical_hits.sort_by(|a, b| {
        b.lexical_score
            .total_cmp(&a.lexical_score)
            .then_with(|| b.memory_id.cmp(&a.memory_id))
    });
    assert_score(lexical_hits[0].score, 0.5 / 21.0);
    assert_score(lexical_hits[1].score, 0.5 / 22.0);
    assert!(
        page.results.iter().all(|hit| hit.score < 0.5),
        "the floor does not apply to RRF values"
    );
    Ok(())
}

async fn seed_window_notes(
    pool: &sqlx::PgPool,
    owner: OwnerId,
) -> Result<Vec<Uuid>, Box<dyn std::error::Error>> {
    let ids: Vec<_> = (0..=HYBRID_WINDOW).map(|_| Uuid::now_v7()).collect();
    create_user(pool, owner.as_user()).await?;
    let mut stamped = pool.begin().await?;
    // Raw INSERT on purpose: bulk volume, a window of notes in one transaction.
    sqlx::query(
        "INSERT INTO proxiima_core.memory_head (handle, t, kind, schema_id, owner_id)
         SELECT t, t, 'fact', 'core/agent-note-v1', $2 FROM unnest($1::uuid[]) AS t",
    )
    .bind(&ids)
    .bind(owner.into_inner())
    .execute(&mut *stamped)
    .await?;
    // Raw INSERT on purpose: bulk volume, a window of notes in one transaction.
    sqlx::query(
        "INSERT INTO proxiima_core.memory
             (handle, t, kind, schema_id, owner_id, sidecar_tables, occurred_at, \"by\", via)
         SELECT t, t, 'fact', 'core/agent-note-v1', $2,
                ARRAY['proxiima_core.agent_note_v1'], uuid_extract_timestamp(t), '00000000-0000-0000-0000-000000000509'::uuid, NULL
           FROM unnest($1::uuid[]) AS t",
    )
    .bind(&ids)
    .bind(owner.into_inner())
    .execute(&mut *stamped)
    .await?;
    // Raw INSERT on purpose: bulk volume, a window of notes in one transaction.
    sqlx::query(
        "INSERT INTO proxiima_core.agent_note_v1 (t, note_id, title, body, tags)
         SELECT t, t, 'quartz', 'Window membership', '{}'::text[] FROM unnest($1::uuid[]) AS t",
    )
    .bind(&ids)
    .execute(&mut *stamped)
    .await?;
    stamped.commit().await?;
    for &t in &ids {
        project(pool, t, "core/agent-note-v1", None).await?;
    }
    Ok(ids)
}

/// More than one leg's fixed window. Both orders must exhaust exactly the
/// same eligible union, retaining ranks when page sizes and cursors change.
#[tokio::test]
async fn hybrid_cursor_pages_end_at_fixed_window_in_both_orders() -> TestResult {
    let (pg, _guard) = fresh_pg("hybrid_rrf_window").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let mut ids = seed_window_notes(pg.pool_for_tests(), owner).await?;
    ids.sort_unstable_by(|a, b| b.cmp(a));
    let expected: BTreeSet<_> = ids[..HYBRID_WINDOW].iter().copied().collect();
    let projection = note_projection();
    let mut req = hybrid_request(owner, "quartz");
    for order in [SearchOrder::Relevance, SearchOrder::Recency] {
        req.order = order;
        req.after = None;
        req.limit = 1;
        let mut seen = BTreeSet::new();
        loop {
            let page = pg
                .search_memories(
                    Some(&owner_scope_for_tests(&[owner])),
                    &req,
                    std::slice::from_ref(&projection),
                )
                .await?;
            assert!(!page.results.is_empty());
            assert_eq!(
                page.candidate_bound,
                proxiima_core::storage_ports::CandidateBound::Bounded
            );
            for hit in &page.results {
                let t = hit.memory_id.into_inner();
                assert!(seen.insert(t), "cursor pages must be disjoint");
                let rank = ids.iter().position(|id| *id == t).expect("seeded result") + 1;
                let rank = u16::try_from(rank).expect("fixed window rank");
                assert_score(hit.score, 0.5 / (20.0 + f32::from(rank)));
            }
            let last = page.results.last().expect("nonempty page");
            let count = u32::try_from(seen.len()).expect("fixed window count");
            req.after = Some(match order {
                SearchOrder::Relevance => SearchCursor::Relevance {
                    time_basis: req.time_basis,
                    score_bits: last.score.to_bits(),
                    memory_id: last.memory_id,
                    seen: count,
                },
                SearchOrder::Recency => SearchCursor::Recency {
                    time_basis: req.time_basis,
                    recency_at: req.time_basis.timestamp(last),
                    memory_id: last.memory_id,
                    seen: count,
                },
            });
            if !page.has_more {
                break;
            }
            req.limit = 50;
        }
        assert_eq!(
            seen, expected,
            "the fixed window is complete and excludes the hit just past it"
        );
        let exhausted = pg
            .search_memories(
                Some(&owner_scope_for_tests(&[owner])),
                &req,
                std::slice::from_ref(&projection),
            )
            .await?;
        assert!(exhausted.results.is_empty());
        assert!(!exhausted.has_more);
        assert_eq!(
            exhausted.candidate_bound,
            proxiima_core::storage_ports::CandidateBound::Bounded,
            "ending the ranking horizon does not prove corpus exhaustion"
        );
    }
    Ok(())
}
