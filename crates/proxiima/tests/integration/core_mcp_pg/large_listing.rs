//! A queryless recency listing pages past the search page size: a group's
//! whole window comes in one page with every edge that touches it, and an
//! older window continues through its cursor without repeating or dropping a
//! row.

use super::{
    AgentMemoryApp, GroupId, OwnerId, PgStorage, Proxiima, Relation, Role, UserId, Uuid,
    call_test_model_tool, clone_split_core_db, seed_group_membership,
    server_issued_group_space_selector, space_authz,
};
use proxiima::MAX_SEARCH_PAGE_LIMIT;
use proxiima_core::engine::SearchReadRequest;
use proxiima_core::verbs::query::{
    MemorySearchRequest, MemorySearchScope, SearchMode, SearchOrder, SupersessionStatus, TagMatch,
};

/// Facts under each Abstraction: every episode adds this many origin edges.
const SOURCES: usize = 4;
/// Episodes enough that one page holds more rows than a search page and
/// more edges than one search page's edge budget.
const EPISODES: usize = 60;
/// Rows a window passes over before its first page.
const SKIP: usize = 7;
/// A window's page: above the search page size, below the rows it lists.
const WINDOW_PAGE: usize = 200;

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one group fixture, its whole listing and one window over it"
)]
async fn a_group_listing_pages_past_the_search_page_size() {
    let split_db = clone_split_core_db("proxiima_large_listing")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let member = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(member)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let scope = proxiima_storage_pg::PgPlatformScope::new(
            sqlx::PgPool::connect(&platform_url).await?,
            &["proxiima_core"],
        )
        .await?;
        let pg = PgStorage::connect_with_config(
            &runtime_url,
            proxiima_storage_pg::PgPoolConfig::from_env()?,
            proxiima_storage_pg::PgTuning::from_env()?,
            scope,
            0,
        )
        .await?;
        seed_group_membership(&pg, &group, Relation::Admin, &member).await;
        let authz = space_authz(member, vec![member, group], Role::admin());
        let group_key = server_issued_group_space_selector(&tools, authz.clone(), member).await;

        // A note in the member's own space stays out of the group's listing.
        call_test_model_tool(
            &tools,
            authz.clone(),
            member,
            "core_remember",
            serde_json::json!({"title": "Own note", "body": "own", "tags": []}),
        )
        .await?;
        let mut written = std::collections::HashSet::new();
        for episode in 0..EPISODES {
            let remember: Vec<_> = (0..SOURCES)
                .map(|source| {
                    serde_json::json!({
                        "title": format!("Fact {episode}.{source}"),
                        "body": "listed body",
                        "tags": [],
                    })
                })
                .collect();
            let committed = call_test_model_tool(
                &tools,
                authz.clone(),
                member,
                "core_episode_commit",
                serde_json::json!({
                    "space": group_key,
                    "remember": remember,
                    "derive": {
                        "title": format!("Abstraction {episode}"),
                        "body": "derived body",
                        "source_handles": (0..SOURCES)
                            .map(|source| format!("remember:{source}"))
                            .collect::<Vec<_>>(),
                        "model_id": "test-model",
                    },
                }),
            )
            .await?;
            for handle in committed["remembered"]
                .as_array()
                .expect("remembered handles")
                .iter()
                .chain([&committed["derived"]])
            {
                written.insert(handle.as_str().expect("handle").to_owned());
            }
        }
        let rows = EPISODES * (SOURCES + 1);
        assert!(rows > WINDOW_PAGE && WINDOW_PAGE > MAX_SEARCH_PAGE_LIMIT as usize);

        let whole = call_test_model_tool(
            &tools,
            authz.clone(),
            member,
            "core_search_memories",
            serde_json::json!({
                "order": "recency", "spaces": [group_key], "limit": rows,
                "include_body": true, "neighbor_edges": "structural",
            }),
        )
        .await?;
        let listed = ids(&whole);
        assert_eq!(listed.len(), rows, "the whole group window is one page");
        assert_eq!(
            listed
                .iter()
                .cloned()
                .collect::<std::collections::HashSet<_>>(),
            written,
            "the page lists the group's rows and nothing else"
        );
        assert_eq!(whole["has_more"], false);
        assert!(whole["next_cursor"].is_null());
        assert!(
            whole["memories"]
                .as_array()
                .expect("memories")
                .iter()
                .all(|hit| hit["body"].is_string()),
            "every listed row carries its body"
        );
        assert_eq!(
            whole["neighbor_edges"].as_array().expect("edges").len(),
            EPISODES * SOURCES,
            "every origin edge on the page is hydrated"
        );
        // The engine's own search reads the same edges for the same page.
        let engine_page = built
            .host()
            .engine()
            .search(
                &authz,
                &SearchReadRequest {
                    search: MemorySearchRequest {
                        skip: 0,
                        scope: MemorySearchScope::Owners(vec![group]),
                        read_owners: Vec::new(),
                        query: None,
                        mode: SearchMode::Lexical,
                        supersession: SupersessionStatus::HeadsOnly,
                        limit: u32::try_from(rows)?,
                        kind: None,
                        schema_id: None,
                        exclude_schema_ids: Vec::new(),
                        tags: Vec::new(),
                        tag_match: TagMatch::default(),
                        since: None,
                        until: None,
                        order: SearchOrder::Recency,
                        min_score: None,
                        semantic_weight: None,
                        after: None,
                        route_revisions: Vec::new(),
                        semantic: None,
                    },
                    include_body: false,
                    neighbor_edges: proxiima::NeighborEdges::Structural,
                },
            )
            .await?;
        assert_eq!(engine_page.memories.len(), rows);
        assert_eq!(engine_page.neighbor_edges.len(), EPISODES * SOURCES);

        let mut window_args = serde_json::json!({
            "order": "recency", "spaces": [group_key], "limit": WINDOW_PAGE, "skip": SKIP,
        });
        let mut windowed = Vec::new();
        let mut pages = Vec::new();
        loop {
            let page = call_test_model_tool(
                &tools,
                authz.clone(),
                member,
                "core_search_memories",
                window_args.clone(),
            )
            .await?;
            pages.push(ids(&page).len());
            windowed.extend(ids(&page));
            if page["has_more"] == false {
                break;
            }
            window_args["cursor"] = page["next_cursor"].clone();
        }
        assert_eq!(pages, [WINDOW_PAGE, rows - SKIP - WINDOW_PAGE]);
        assert_eq!(
            windowed,
            listed[SKIP..],
            "the window is the listing from row {SKIP} on"
        );

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("large listing test failed");
}

fn ids(page: &serde_json::Value) -> Vec<String> {
    page["memories"]
        .as_array()
        .expect("listing memories")
        .iter()
        .map(|hit| hit["memory"].as_str().expect("listed id").to_owned())
        .collect()
}
