use super::*;
use proxiima_core::verbs::query::SearchCursor;

#[tokio::test]
async fn listing_pages_heads_newest_first_with_owner_isolation()
-> Result<(), Box<dyn std::error::Error>> {
    let (pg, _guard) = proxiima_storage_pg::test_fixtures::fresh_pg("listing_heads").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let other = OwnerId::from(UserId::new(Uuid::now_v7()));
    let old = TestNote::new("Old version", "old listing text")
        .create(&pg, owner)
        .await?;
    let head = TestNote::new("Current version", "current listing text")
        .handle(old.handle)
        .create(&pg, owner)
        .await?;
    let mut expected = vec![head.memory_id.into_inner()];
    for title in ["Second", "Third", "Fourth"] {
        expected.push(seed_note(&pg, owner, title, "listing body").await?);
    }
    let foreign = seed_note(&pg, other, "Foreign", "listing body").await?;
    expected.sort_unstable_by(|a, b| b.cmp(a));
    let scope = owner_scope_for_tests(&[owner]);
    let mut req = search_req(owner, "unused");
    req.query = None;
    req.order = SearchOrder::Recency;
    req.limit = 2;
    // A broader selector still cannot exceed the serving role's witness.
    req.read_owners.push(other);
    let mut actual = Vec::new();
    let mut continued = Vec::new();
    for _ in 0..expected.len() {
        let page = pg
            .search_memories(Some(&scope), &req, &[note_projection()])
            .await?;
        for hit in &page.results {
            assert_eq!(
                (hit.score, hit.lexical_score, hit.similarity_score),
                (0.0, 0.0, 0.0)
            );
            assert!(!hit.snippet.is_empty(), "listing hydrates snippets");
            actual.push(hit.memory_id.into_inner());
        }
        continued.push(page.has_more);
        if !page.has_more {
            break;
        }
        let last = page
            .results
            .last()
            .expect("a continued page contains a row");
        req.after = Some(SearchCursor::Recency {
            time_basis: req.time_basis,
            recency_at: req.time_basis.timestamp(last),
            memory_id: last.memory_id,
            seen: u32::try_from(actual.len())?,
        });
    }
    assert_eq!(actual, expected, "keysets neither repeat nor skip heads");
    assert_eq!(continued, [true, false], "four heads fill two pages of two");
    assert!(!actual.contains(&old.memory_id.into_inner()));
    assert!(!actual.contains(&foreign));
    req.after = None;
    req.limit = 8;
    req.supersession = SupersessionStatus::IncludeSuperseded;
    let all = pg
        .search_memories(Some(&scope), &req, &[note_projection()])
        .await?;
    assert_eq!(all.results.len(), expected.len() + 1);
    assert!(all.results.iter().any(|hit| hit.memory_id == old.memory_id));
    Ok(())
}

#[tokio::test]
async fn listing_and_query_exclude_schemas_before_limit_and_share_tag_filters()
-> Result<(), Box<dyn std::error::Error>> {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&db_name).await?;
    let result: Result<(), Box<dyn std::error::Error>> = async {
        split_role_urls_for(&db_name, &["proxiima_docs"]).await?;
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        let pool = pg.pool_for_tests();
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let other = OwnerId::from(UserId::new(Uuid::now_v7()));
        create_docs_search_surface(pool).await?;
        let first =
            seed_note_lang(&pg, owner, "First", "quartz listing", None, &["shared"]).await?;
        let second = seed_note_lang(
            &pg,
            owner,
            "Second",
            "quartz listing",
            None,
            &["shared", "selected"],
        )
        .await?;
        let mut allowed = vec![first, second];
        allowed.sort_unstable_by(|a, b| b.cmp(a));
        let mut docs = Vec::new();
        for _ in 0..4 {
            docs.push(
                seed_docs_note(&pg, owner, first, "quartz docs", &["shared", "selected"]).await?,
            );
        }
        let foreign = seed_note(&pg, other, "Foreign", "quartz listing").await?;
        let projections = [note_projection(), docs_projection()];
        let scope = owner_scope_for_tests(&[owner]);
        let mut req = search_req(owner, "quartz");
        req.kind = None;
        req.order = SearchOrder::Recency;
        req.limit = 2;
        req.query = None;
        let newest = pg.search_memories(Some(&scope), &req, &projections).await?;
        assert_eq!(newest.results.len(), 2);
        assert!(
            newest
                .results
                .iter()
                .all(|hit| docs.contains(&hit.memory_id.into_inner())),
            "newest rows have the schema to exclude"
        );
        req.exclude_schema_ids = vec!["proxiima-docs/section-text-v1".into()];
        for query in [None, Some("quartz".into())] {
            req.query = query;
            let page = pg.search_memories(Some(&scope), &req, &projections).await?;
            assert_eq!(
                page.results
                    .iter()
                    .map(|hit| hit.memory_id.into_inner())
                    .collect::<Vec<_>>(),
                allowed,
                "exclusions are applied before the limit"
            );
            assert!(!page.has_more);
            assert!(
                !page
                    .results
                    .iter()
                    .any(|hit| hit.memory_id.into_inner() == foreign)
            );
        }
        for id in allowed.iter().chain(&docs) {
            seed_embedding(&pg, owner, *id, &embed_vector()).await?;
        }
        req.query = Some("quartz".into());
        req.mode = SearchMode::Semantic;
        req.semantic = Some(test_semantic(embed_vector().to_vec()));
        let semantic = pg.search_memories(Some(&scope), &req, &projections).await?;
        assert_eq!(
            semantic
                .results
                .iter()
                .map(|hit| hit.memory_id.into_inner())
                .collect::<Vec<_>>(),
            allowed,
            "semantic admission uses the excluded projection set"
        );
        req.mode = SearchMode::Lexical;
        req.semantic = None;
        req.query = None;
        for (tag_match, tags, expected) in [
            (TagMatch::Any, vec!["selected", "absent"], vec![second]),
            (TagMatch::All, vec!["shared", "selected"], vec![second]),
            (TagMatch::All, vec!["shared", "absent"], Vec::new()),
        ] {
            req.tag_match = tag_match;
            req.tags = tags.into_iter().map(str::to_owned).collect();
            let page = pg.search_memories(Some(&scope), &req, &projections).await?;
            assert_eq!(
                page.results
                    .iter()
                    .map(|hit| hit.memory_id.into_inner())
                    .collect::<Vec<_>>(),
                expected
            );
        }
        // Every optional narrowing at once: time bounds, the keyset and tags.
        req.tag_match = TagMatch::Any;
        req.tags = vec!["shared".into()];
        let page = pg.search_memories(Some(&scope), &req, &projections).await?;
        let newer = &page.results[0];
        assert_eq!(newer.memory_id.into_inner(), second);
        req.since = Some(newer.created_at - time::Duration::hours(1));
        req.until = Some(newer.created_at + time::Duration::hours(1));
        req.after = Some(SearchCursor::Recency {
            time_basis: req.time_basis,
            recency_at: req.time_basis.timestamp(newer),
            memory_id: newer.memory_id,
            seen: 1,
        });
        let page = pg.search_memories(Some(&scope), &req, &projections).await?;
        assert_eq!(
            page.results
                .iter()
                .map(|hit| hit.memory_id.into_inner())
                .collect::<Vec<_>>(),
            vec![first]
        );
        Ok(())
    }
    .await;
    drop_db(&db_name).await?;
    result
}

/// A listing that skips the newest `k` answers what the unskipped listing
/// answers from position `k` on, across a page boundary, and counts only
/// rows it would list: a newer memory of an Owner the caller cannot read
/// moves nothing.
#[tokio::test]
async fn a_skipped_listing_starts_at_the_kth_row_it_would_list()
-> Result<(), Box<dyn std::error::Error>> {
    let (pg, _guard) = proxiima_storage_pg::test_fixtures::fresh_pg("listing_skip").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let other = OwnerId::from(UserId::new(Uuid::now_v7()));
    let mut unreadable = Vec::new();
    for index in 0..6 {
        seed_note(&pg, owner, &format!("Note {index}"), "listing body").await?;
        if index >= 3 {
            unreadable.push(seed_note(&pg, other, "Foreign", "listing body").await?);
        }
    }
    let scope = owner_scope_for_tests(&[owner]);
    let mut req = search_req(owner, "unused");
    req.query = None;
    req.order = SearchOrder::Recency;
    req.read_owners.push(other);
    req.limit = 50;
    let whole: Vec<_> = pg
        .search_memories(Some(&scope), &req, &[note_projection()])
        .await?
        .results
        .iter()
        .map(|hit| hit.memory_id.into_inner())
        .collect();
    assert_eq!(whole.len(), 6, "the listing reads the owner's notes only");
    assert!(!whole.iter().any(|id| unreadable.contains(id)));

    req.limit = 2;
    req.skip = 3;
    let mut actual = Vec::new();
    let mut continued = Vec::new();
    loop {
        let page = pg
            .search_memories(Some(&scope), &req, &[note_projection()])
            .await?;
        actual.extend(page.results.iter().map(|hit| hit.memory_id.into_inner()));
        continued.push(page.has_more);
        if !page.has_more {
            break;
        }
        let last = page.results.last().expect("a continued page has a row");
        req.skip = 0;
        req.after = Some(SearchCursor::Recency {
            time_basis: req.time_basis,
            recency_at: req.time_basis.timestamp(last),
            memory_id: last.memory_id,
            seen: u32::try_from(actual.len())?,
        });
    }
    assert_eq!(
        actual,
        whole[3..],
        "the window is the listing from row 3 on"
    );
    assert_eq!(continued, [true, false], "three rows fill two pages of two");

    req.after = None;
    req.skip = 6;
    let past_end = pg
        .search_memories(Some(&scope), &req, &[note_projection()])
        .await?;
    assert!(past_end.results.is_empty() && !past_end.has_more);
    Ok(())
}

#[tokio::test]
async fn observed_search_seeks_across_candidate_batches() -> Result<(), Box<dyn std::error::Error>>
{
    let (pg, _guard) = proxiima_storage_pg::test_fixtures::fresh_pg("observed_batches").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let other = OwnerId::from(UserId::new(Uuid::now_v7()));
    let at = |day| time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(day);
    let note = |day| {
        TestNote::new("Counter", "entrance reading")
            .tags(&["library"])
            .occurred_at(at(day))
    };
    // The highest occurrence is in the last creation-ordered batch. Several
    // ties straddle both the batch and page boundaries.
    let mut expected = Vec::new();
    for day in [9, 3, 5, 5, 2, 5, 1, 4, 5] {
        let written = note(day).create(&pg, owner).await?;
        if day >= 2 {
            expected.push((at(day), written.memory_id.into_inner()));
        }
    }
    expected.sort_unstable_by(|a, b| b.cmp(a));
    note(10).create(&pg, other).await?;
    note(11).tags(&["park"]).create(&pg, owner).await?;
    let scope = owner_scope_for_tests(&[owner]);
    let mut projection = note_projection();
    projection.overfetch_k = 3;
    for text in ["entrance", "ntranc"] {
        for limit in [2, 3, 5] {
            let mut req = search_req(owner, text);
            req.time_basis = proxiima_core::verbs::query::SearchTimeBasis::Observed;
            req.order = SearchOrder::Recency;
            req.read_owners.push(other);
            req.tags = vec!["library".into()];
            req.limit = limit;
            req.since = Some(at(2));
            let mut seen = Vec::new();
            loop {
                let page = pg
                    .search_memories(Some(&scope), &req, std::slice::from_ref(&projection))
                    .await?;
                let remaining = expected.len() - seen.len();
                assert_eq!(page.results.len(), remaining.min(usize::try_from(limit)?));
                assert_eq!(
                    page.has_more,
                    remaining > page.results.len(),
                    "{text} limit={limit}"
                );
                seen.extend(
                    page.results
                        .iter()
                        .map(|row| (row.occurred_at.expect("Fact"), row.memory_id.into_inner())),
                );
                if !page.has_more {
                    break;
                }
                assert!(seen.len() < expected.len());
                let last = page.results.last().expect("continued page");
                req.after = Some(SearchCursor::Recency {
                    time_basis: req.time_basis,
                    recency_at: last.occurred_at.expect("Fact"),
                    memory_id: last.memory_id,
                    seen: u32::try_from(seen.len())?,
                });
            }
            assert_eq!(seen, expected, "{text} limit={limit}");
        }
    }
    Ok(())
}

/// Drain a relevance search using the last emitted score and id for each seek.
async fn relevance_ids(
    pg: &PgStorage,
    owners: &[OwnerId],
    projections: &[MemorySearchProjection],
    mut req: MemorySearchRequest,
) -> Result<Vec<Uuid>, Box<dyn std::error::Error>> {
    let scope = owner_scope_for_tests(owners);
    req.read_owners = owners.to_vec();
    let mut ids = Vec::new();
    loop {
        let page = pg.search_memories(Some(&scope), &req, projections).await?;
        for hit in &page.results {
            let id = hit.memory_id.into_inner();
            assert!(!ids.contains(&id), "repeated relevance hit");
            ids.push(id);
        }
        if !page.has_more {
            return Ok(ids);
        }
        let last = page.results.last().expect("relevance continuation");
        req.after = Some(SearchCursor::Relevance {
            time_basis: req.time_basis,
            score_bits: last.score.to_bits(),
            memory_id: last.memory_id,
            seen: u32::try_from(ids.len())?,
        });
    }
}

#[tokio::test]
async fn observed_relevance_preserves_ranked_and_fallback_windows()
-> Result<(), Box<dyn std::error::Error>> {
    use proxiima_core::verbs::query::SearchTimeBasis;
    let (pg, _guard) = proxiima_storage_pg::test_fixtures::fresh_pg("observed_relevance").await;
    let a = OwnerId::from(UserId::new(Uuid::now_v7()));
    let b = OwnerId::from(UserId::new(Uuid::now_v7()));
    let at = time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
    let mut ranked = Vec::new();
    for _ in 0..3 {
        ranked.push(
            TestNote::new("Counter", "quartz")
                .occurred_at(at)
                .create(&pg, a)
                .await?
                .memory_id
                .into_inner(),
        );
    }
    ranked.sort_unstable_by(|a, b| b.cmp(a));
    let partial = TestNote::new("Counter", "quartzite")
        .occurred_at(at)
        .create(&pg, b)
        .await?
        .memory_id
        .into_inner();
    let mut projection = note_projection();
    projection.overfetch_k = 3;
    let projections = [projection];
    let mut req = search_req(a, "quartz");
    req.limit = 3;
    let mut expected = ranked.clone();
    expected.push(partial);
    for basis in [SearchTimeBasis::Created, SearchTimeBasis::Observed] {
        req.time_basis = basis;
        assert_eq!(
            relevance_ids(&pg, &[a, b], &projections, req.clone()).await?,
            expected,
            "{basis:?}"
        );
    }
    // A fused leg still shares its cap across ranked and fallback hits.
    let mut hybrid = req.clone();
    hybrid.mode = SearchMode::Hybrid;
    hybrid.semantic = Some(test_semantic(embed_vector().to_vec()));
    assert_eq!(
        relevance_ids(&pg, &[a, b], &projections, hybrid).await?,
        ranked
    );
    // A ranked hit outside the inclusive occurrence window cannot suppress
    // this owner's fallback inside it.
    seed_note(&pg, b, "Later", "quartz").await?;
    req.since = Some(at);
    req.until = Some(at);
    assert_eq!(
        relevance_ids(&pg, &[a, b], &projections, req).await?,
        expected
    );
    Ok(())
}

#[tokio::test]
async fn observed_relevance_shares_one_fallback_window_per_missing_schema_set()
-> Result<(), Box<dyn std::error::Error>> {
    use proxiima_core::verbs::query::SearchTimeBasis;
    let (pg, _guard) = proxiima_storage_pg::test_fixtures::fresh_pg("fallback_groups").await;
    let a = OwnerId::from(UserId::new(Uuid::now_v7()));
    let b = OwnerId::from(UserId::new(Uuid::now_v7()));
    let c = OwnerId::from(UserId::new(Uuid::now_v7()));
    let exact = seed_note(&pg, a, "Counter", "quartz").await?;
    // A lacks only uploads. B and C lack both schemas and share one cap.
    let upload = TestUpload::new("quartzite")
        .create(&pg, a)
        .await?
        .memory_id
        .into_inner();
    let mut partials = Vec::new();
    for owner in [b, c, b, c] {
        partials.push(seed_note(&pg, owner, "Counter", "quartzite").await?);
    }
    partials.sort_unstable_by(|a, b| b.cmp(a));
    partials.truncate(3);
    partials.push(upload);
    partials.sort_unstable_by(|a, b| b.cmp(a));
    let mut expected = vec![exact];
    expected.extend(partials);
    let mut projections = [note_projection(), core_projection("core/upload-v1")];
    for projection in &mut projections {
        projection.overfetch_k = 3;
    }
    let mut req = search_req(a, "quartz");
    req.limit = 3;
    for basis in [SearchTimeBasis::Created, SearchTimeBasis::Observed] {
        req.time_basis = basis;
        assert_eq!(
            relevance_ids(&pg, &[a, b, c], &projections, req.clone()).await?,
            expected,
            "{basis:?}"
        );
    }
    Ok(())
}
