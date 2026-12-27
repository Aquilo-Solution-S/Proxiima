use super::*;
use proxiima_core::embedding::BoundEmbeddingClient;
use proxiima_core::test_fixtures::TestEmbeddingRouter;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn remember(
    tools: &CoreMcpTools,
    authz: &AuthzContext,
    owner: OwnerId,
    title: &str,
    body: &str,
) -> Result<Uuid, Box<dyn std::error::Error>> {
    let result = call_test_model_tool(
        tools,
        authz.clone(),
        owner,
        "core_remember",
        serde_json::json!({"title": title, "body": body, "language": "english"}),
    )
    .await?;
    Ok(result["handle"].as_str().ok_or("memory handle")?.parse()?)
}

async fn search(
    tools: &CoreMcpTools,
    authz: &AuthzContext,
    owner: OwnerId,
    query: &str,
    cursor: Option<&str>,
    floor: Option<f32>,
) -> Result<serde_json::Value, CoreMcpError> {
    call_test_model_tool(
        tools,
        authz.clone(),
        owner,
        "core_search_memories",
        serde_json::json!({
            "query": query, "mode": "hybrid", "kind": "Fact", "limit": 1,
            "semantic_weight": 0.75, "cursor": cursor, "min_score": floor,
        }),
    )
    .await
}

fn number(hit: &serde_json::Value, field: &str) -> f64 {
    hit[field].as_f64().expect("numeric search score")
}

#[tokio::test]
async fn served_hybrid_rescues_bilingual_queries_and_pages_with_raw_leg_floors() -> TestResult {
    let split_db = clone_split_core_db("proxiima_served_hybrid_rrf").await?;
    let name = split_db.name().to_owned();
    let result: TestResult = async {
        let (runtime_url, platform_url) = split_role_urls(&name).await?;
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        // Admit Facts while the route has no client, so no background job
        // can replace the deliberately distinct vectors below.
        let router = Arc::new(TestEmbeddingRouter::default());
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| b.database_url(runtime_url).store_number(0).platform_database_url(platform_url).owner(owner).served_surface(proxiima_core::ServedSurface::All).embedding_router(router.clone()))
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = host_authz(&owner, ToolScope::All);
        let lexical = remember(&tools, &authz, owner, "Partial result", "checkpoint").await?;
        let semantic = remember(&tools, &authz, owner, "Concept result", "Unrelated vocabulary").await?;
        let admin = sqlx::PgPool::connect(&db_url(&name)).await?;
        // Raw INSERT: the only writers are the `remember_lexical_language` trigger on a memory insert and
        // `set_lexical_config`, which also moves the deployment default; this test needs neither.
        sqlx::query("INSERT INTO proxiima_core.lexical_languages(config) VALUES ('german') ON CONFLICT DO NOTHING")
            .execute(&admin).await?;
        let mut vector = vec![0.0_f32; 1024];
        vector[0] = 0.8;
        vector[1] = 0.6;
        proxiima_storage_pg::test_fixtures::create_embedding_of(
            &admin,
            owner,
            proxiima_core::MemoryId::new(semantic),
            "test-embed",
            vec![vector],
        )
        .await?;
        router.set_default(BoundEmbeddingClient::bind(test_embedding())?);

        for query in [
            "How does the checkpoint recovery commit work?",
            "Wie wird ein checkpoint recovery commit work?",
        ] {
            let first = search(&tools, &authz, owner, query, None, None).await?;
            let hit = &first["memories"][0];
            assert_eq!(hit["memory_id"], semantic.to_string());
            assert!((number(hit, "score") - 0.75 / 21.0).abs() < 0.000_001);
            assert!((number(hit, "similarity_score") - 0.8).abs() < 0.000_001);
            assert_eq!(number(hit, "lexical_score").to_bits(), 0.0_f64.to_bits());
            assert_eq!(first["has_more"], true);
            let cursor = first["next_cursor"].as_str().expect("hybrid cursor");
            let second = search(&tools, &authz, owner, query, Some(cursor), None).await?;
            let hit = &second["memories"][0];
            assert_eq!(hit["memory_id"], lexical.to_string());
            assert!((number(hit, "score") - 0.25 / 21.0).abs() < 0.000_001);
            assert!(number(hit, "lexical_score") > 0.0, "rescue term must contribute");
            assert_eq!(number(hit, "similarity_score").to_bits(), 0.0_f64.to_bits());
            assert_eq!(second["degraded_to_lexical"], false);
            assert_eq!(second["has_more"], false);
            assert!(second["next_cursor"].is_null());
            let floored = search(&tools, &authz, owner, query, None, Some(0.5)).await?;
            assert_eq!(floored["memories"].as_array().expect("hits").len(), 1);
            assert_eq!(floored["memories"][0]["memory_id"], semantic.to_string());
            assert!(number(&floored["memories"][0], "score") < 0.5);
            assert_eq!(floored["has_more"], false);
        }
        admin.close().await;
        built.shutdown().await;
        Ok(())
    }.await;
    result
}

/// Word search leaves undated turns out as it reads; a search by meaning only
/// at admission.
#[tokio::test]
async fn a_window_by_meaning_holds_no_turn_without_a_time() -> TestResult {
    use time::format_description::well_known::Rfc3339;

    let split_db = clone_split_core_db("proxiima_semantic_undated").await?;
    let name = split_db.name().to_owned();
    let (runtime_url, platform_url) = split_role_urls(&name).await?;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let router = Arc::new(TestEmbeddingRouter::default());
    let built = Proxiima::<AgentMemoryApp>::app()
        .configure(|b| {
            b.database_url(runtime_url)
                .store_number(0)
                .platform_database_url(platform_url)
                .owner(owner)
                .served_surface(proxiima_core::ServedSurface::All)
                .embedding_router(router.clone())
        })
        .build()
        .await?;
    let tools = built.host().core_mcp_tools();
    let authz = host_authz(&owner, ToolScope::All);
    let call = |name: &'static str, args: serde_json::Value| {
        call_test_model_tool(&tools, authz.clone(), owner, name, args)
    };
    let admin = sqlx::PgPool::connect(&db_url(&name)).await?;
    let day =
        |days: i64| (time::OffsetDateTime::now_utc() + time::Duration::days(days)).format(&Rfc3339);
    let mut said = Vec::new();
    for turn in [
        serde_json::json!({"speaker": "user", "conversation_id": "codex/dated",
            "text": "with a time", "observed_at": day(-1)?}),
        serde_json::json!({"speaker": "user", "conversation_id": "codex/undated",
            "text": "without one"}),
    ] {
        let stored = call("core_record_utterance", turn).await?;
        let handle: Uuid = stored["handle"].as_str().ok_or("handle")?.parse()?;
        let mut vector = vec![0.0_f32; 1024];
        vector[0] = 1.0;
        proxiima_storage_pg::test_fixtures::create_embedding_of(
            &admin,
            owner,
            proxiima_core::MemoryId::new(handle),
            "test-embed",
            vec![vector],
        )
        .await?;
        said.push(handle.to_string());
    }
    router.set_default(BoundEmbeddingClient::bind(test_embedding())?);
    let ask = serde_json::json!({"query": "unrelated words", "mode": "semantic",
        "schema_id": "core/utterance-v1"});
    let ids = |found: &serde_json::Value| -> std::collections::BTreeSet<String> {
        found["memories"]
            .as_array()
            .expect("memories")
            .iter()
            .map(|hit| hit["memory_id"].as_str().expect("memory").to_owned())
            .collect()
    };

    let found = call("core_search_memories", ask.clone()).await?;
    assert_eq!(
        ids(&found),
        said.iter().cloned().collect(),
        "control: {found}"
    );
    let mut windowed = ask;
    windowed["since"] = serde_json::json!(day(-2)?);
    windowed["until"] = serde_json::json!(day(1)?);
    let found = call("core_search_memories", windowed).await?;
    assert_eq!(ids(&found), [said[0].clone()].into(), "{found}");
    assert_eq!(found["degraded_to_lexical"], false, "{found}");
    admin.close().await;
    built.shutdown().await;
    Ok(())
}
