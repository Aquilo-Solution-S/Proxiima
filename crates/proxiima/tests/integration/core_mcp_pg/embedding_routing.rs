//! Per-Owner embedding routing through the facade: each Owner embeds and
//! searches through its own route, a route failure stays with its owner, and
//! an Owner moves to a new model without a search gap.

use super::*;

#[path = "later_turns.rs"]
mod later_turns;

const RETRY_RECOVERY_PATIENCE: std::time::Duration = std::time::Duration::from_secs(30);

/// Holds the facade's embedding worker for a whole test, so the test's own
/// drains are the only ones and each drain's count is exact.
///
/// A configured router starts the worker in `build()`. It reconciles before
/// its first drain, and reconcile routes every registered Owner before it
/// queues anything. [`Self::boot`] registers an Owner before `build()`, so
/// the worker's first route call always comes from that reconcile; it waits
/// here until [`Self::release`]. The test's own calls run in `block_on`,
/// outside any task, and pass straight through.
#[derive(Debug)]
struct HeldWorker {
    inner: Arc<dyn proxiima_core::embedding::EmbeddingRouter>,
    held: std::sync::atomic::AtomicBool,
    parked: tokio::sync::Notify,
    released: tokio::sync::Notify,
}

impl HeldWorker {
    /// Registers `owner`, boots through `start`, and returns once the worker
    /// is parked.
    async fn boot<F, Fut>(
        db_name: &str,
        owner: OwnerId,
        inner: Arc<dyn proxiima_core::embedding::EmbeddingRouter>,
        start: F,
    ) -> Result<(proxiima::BuiltProxiima, Arc<Self>), Box<dyn std::error::Error>>
    where
        F: FnOnce(Arc<dyn proxiima_core::embedding::EmbeddingRouter>) -> Fut,
        Fut: std::future::Future<Output = Result<proxiima::BuiltProxiima, proxiima::ProxiimaError>>,
    {
        let admin = sqlx::PgPool::connect(&db_url(db_name)).await?;
        proxiima_storage_pg::test_fixtures::create_user(
            &admin,
            proxiima_core::UserId::new(owner.into_inner()),
        )
        .await?;
        admin.close().await;
        let held = Arc::new(Self {
            inner,
            held: std::sync::atomic::AtomicBool::new(false),
            parked: tokio::sync::Notify::new(),
            released: tokio::sync::Notify::new(),
        });
        let built = start(held.clone()).await?;
        tokio::time::timeout(std::time::Duration::from_mins(1), held.parked.notified())
            .await
            .map_err(|_| "the embedding worker never reconciled")?;
        Ok((built, held))
    }

    /// Lets the worker go; `shutdown()` joins it.
    fn release(&self) {
        self.released.notify_one();
    }
}

#[async_trait::async_trait]
impl proxiima_core::embedding::EmbeddingRouter for HeldWorker {
    async fn route(
        &self,
        owner: &OwnerId,
    ) -> Result<
        proxiima_core::embedding::EmbeddingRoute,
        proxiima_core::embedding::EmbeddingRouteError,
    > {
        if tokio::task::try_id().is_some()
            && !self.held.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            self.parked.notify_one();
            self.released.notified().await;
        }
        self.inner.route(owner).await
    }

    async fn route_fresh(
        &self,
        owner: &OwnerId,
    ) -> Result<
        proxiima_core::embedding::EmbeddingRoute,
        proxiima_core::embedding::EmbeddingRouteError,
    > {
        self.inner.route_fresh(owner).await
    }
}

/// A client at a non-default width whose vectors separate two topics, so a
/// semantic search ranks correctly only by reading its own width lane.
#[derive(Debug)]
struct LaneEmbedding(proxiima_core::embedding::EmbeddingDim);

#[async_trait::async_trait]
impl proxiima_core::embedding::EmbeddingClient for LaneEmbedding {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, proxiima_core::embedding::LlmError> {
        let mut vector = vec![0.0; self.0.width()];
        vector[usize::from(!text.contains("alpha"))] = 1.0;
        Ok(vector)
    }

    fn model_id(&self) -> &'static str {
        "lane-embed"
    }

    fn dim(&self) -> usize {
        self.0.width()
    }
}

/// One `vector` lane and one `halfvec` lane, each end to end through the
/// facade: `core_remember` queues jobs in the client's space, the drain
/// stores vectors at that width, and `core_search_memories` embeds the query
/// in the same space and ranks through that lane.
#[tokio::test]
async fn facade_embeds_and_searches_at_a_non_default_width() {
    for dim in [
        proxiima_core::embedding::EmbeddingDim::D768,
        proxiima_core::embedding::EmbeddingDim::D3072,
    ] {
        let split_db = clone_split_core_db("proxiima_core_width_lane")
            .await
            .expect("PG required for tests");
        let db_name = split_db.name().to_owned();
        let (runtime_url, platform_url) = (
            split_db.runtime_url().to_owned(),
            split_db.platform_url().to_owned(),
        );

        let result: Result<(), Box<dyn std::error::Error>> = async {
            let owner = company_owner(Uuid::now_v7());
            let (built, held) = HeldWorker::boot(
                &db_name,
                owner,
                Arc::new(proxiima_core::embedding::SingleClientRouter::bind(
                    Arc::new(LaneEmbedding(dim)),
                )?),
                |router| {
                    Proxiima::<AgentMemoryApp>::app()
                        .configure(|b| {
                            b.database_url(runtime_url.clone())
                                .store_number(0)
                                .platform_database_url(platform_url.clone())
                                .owner(owner)
                                .embedding_router(router)
                                .served_surface(proxiima_core::ServedSurface::All)
                        })
                        .build()
                },
            )
            .await?;
            let tools = built.host().core_mcp_tools();
            let authz = host_authz(&owner, ToolScope::All);

            let mut handles = Vec::new();
            for topic in ["alpha", "beta"] {
                let remembered = call_test_model_tool(
                    &tools,
                    authz.clone(),
                    owner,
                    "core_remember",
                    serde_json::json!({
                        "title": format!("{topic} lane fact"),
                        "body": format!("{topic} survey notes"),
                        "idempotency_key": format!("width-lane-{topic}")
                    }),
                )
                .await?;
                handles.push(remembered["handle"].as_str().expect("handle").to_owned());
            }

            let drained = built.host().engine().drain_embedding_jobs(10).await?;
            assert_eq!((drained.processed, drained.failed), (2, 0), "{dim}");
            let admin_pool = sqlx::PgPool::connect(&db_url(&db_name)).await?;
            let stored: Vec<(String, i16, i32)> = sqlx::query_as(
                "SELECT model_id, dim, vector_dims(vec)
                   FROM proxiima_core.embeddings ORDER BY entity_id",
            )
            .fetch_all(&admin_pool)
            .await?;
            let width = i16::try_from(dim.width())?;
            assert_eq!(
                stored,
                vec![("lane-embed".to_owned(), width, i32::from(width)); 2],
                "vectors land in the client's space"
            );

            for (query, expected) in [("alpha", &handles[0]), ("beta", &handles[1])] {
                let found = call_test_model_tool(
                    &tools,
                    authz.clone(),
                    owner,
                    "core_search_memories",
                    serde_json::json!({
                        "query": query, "mode": "semantic", "kind": "Fact", "limit": 5
                    }),
                )
                .await?;
                assert_eq!(found["memories"][0]["memory"], **expected, "{dim}: {query}");
                assert_eq!(found["memories"].as_array().map(Vec::len), Some(2));
            }

            held.release();
            built.shutdown().await;
            Ok(())
        }
        .await;

        result.unwrap_or_else(|err| panic!("width lane {dim} end to end failed: {err}"));
    }
}

/// Records every text it embeds. Every vector carries axis 0; a text that
/// says `far` also carries axis 1, so a `needle` query scores `near` rows
/// above `far` ones.
#[derive(Debug)]
struct RecordingRouteEmbedding {
    model: &'static str,
    dim: proxiima_core::embedding::EmbeddingDim,
    texts: std::sync::Mutex<Vec<String>>,
}

impl RecordingRouteEmbedding {
    fn new(model: &'static str, dim: proxiima_core::embedding::EmbeddingDim) -> Arc<Self> {
        Arc::new(Self {
            model,
            dim,
            texts: std::sync::Mutex::default(),
        })
    }

    fn texts(&self) -> Vec<String> {
        self.texts.lock().expect("recorder lock").clone()
    }

    fn bound(self: &Arc<Self>) -> proxiima_core::embedding::BoundEmbeddingClient {
        proxiima_core::embedding::BoundEmbeddingClient::bind(self.clone()).expect("lane width")
    }
}

#[async_trait::async_trait]
impl proxiima_core::embedding::EmbeddingClient for RecordingRouteEmbedding {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, proxiima_core::embedding::LlmError> {
        self.texts
            .lock()
            .expect("recorder lock")
            .push(text.to_owned());
        let mut vector = vec![0.0; self.dim.width()];
        vector[0] = 1.0;
        if text.contains("far") {
            vector[1] = 1.0;
        }
        Ok(vector)
    }

    fn model_id(&self) -> &str {
        self.model
    }

    fn dim(&self) -> usize {
        self.dim.width()
    }
}

/// Memory search and recall embed their query in the route's default
/// instruction, not a spiice's; the Fact they find was embedded as it is
/// (#354).
#[tokio::test]
async fn memory_search_embeds_its_query_in_the_default_instruction() {
    use proxiima_core::embedding::{
        QueryInstruction, QueryInstructions, QueryTask, SingleClientRouter,
    };

    let split_db = clone_split_core_db("proxiima_core_query_instruction")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = company_owner(Uuid::now_v7());
        let recorder = RecordingRouteEmbedding::new(
            "instructed-embed",
            proxiima_core::embedding::EmbeddingDim::D1024,
        );
        let instructions = QueryInstructions::default()
            .with_instruction(QueryTask::DEFAULT, QueryInstruction::new("note: {query}")?)
            .with_instruction(
                QueryTask::named("notes"),
                QueryInstruction::new("code: {query}")?,
            );
        let (built, held) = HeldWorker::boot(
            &db_name,
            owner,
            Arc::new(SingleClientRouter::new(
                recorder.bound().with_query_instructions(instructions),
            )),
            |router| {
                Proxiima::<AgentMemoryApp>::app()
                    .configure(|b| {
                        b.database_url(runtime_url.clone())
                            .store_number(0)
                            .platform_database_url(platform_url.clone())
                            .owner(owner)
                            .embedding_router(router)
                            .served_surface(proxiima_core::ServedSurface::All)
                    })
                    .build()
            },
        )
        .await?;
        let tools = built.host().core_mcp_tools();
        let authz = host_authz(&owner, ToolScope::All);

        let remembered = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_remember",
            serde_json::json!({
                "title": "needle fact",
                "body": "needle survey notes",
                "idempotency_key": "query-instruction-needle"
            }),
        )
        .await?;
        built.host().engine().drain_embedding_jobs(10).await?;
        let stored = recorder.texts();
        assert!(
            !stored.is_empty() && stored.iter().all(|text| !text.starts_with("note: ")),
            "a Fact embeds as it is: {stored:?}"
        );

        let found = call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_search_memories",
            serde_json::json!({ "query": "needle", "mode": "semantic", "kind": "Fact" }),
        )
        .await?;
        assert_eq!(
            found["memories"][0]["memory"], remembered["handle"],
            "{found}"
        );
        call_test_model_tool(
            &tools,
            authz,
            owner,
            "core_recall",
            serde_json::json!({ "query": "needle" }),
        )
        .await?;
        assert_eq!(
            recorder.texts()[stored.len()..],
            [
                "note: needle",
                "note: needle",
                "note: needle\nneedle fact needle survey notes"
            ],
            "the search, the recall, and the recall's question for newer memories"
        );

        held.release();
        built.shutdown().await;
        Ok(())
    }
    .await;

    result.unwrap_or_else(|err| panic!("query instruction end to end failed: {err}"));
}

/// No sentence of a decision reaches the embedder, given or withheld: a share,
/// a take back, a correction that joined and a rebuild embed the statement
/// alone. A sentence in a vector would steer a colleague's search after it was
/// taken back.
// `Proxiima.Decisions.foundByWords`.
#[tokio::test]
async fn decision_vectors_hold_no_sentence() -> Result<(), Box<dyn std::error::Error>> {
    use super::decisions::{DECIDE, FIFTEEN, QUEUE, SLOTS, Shop, slot};
    use super::goal_evidence_kinds::{Env, handle_of};

    const MINE: &str = "Open a second counter";
    let recorder = RecordingRouteEmbedding::new(
        "decision-embed",
        proxiima_core::embedding::EmbeddingDim::D1024,
    );
    let env = Env::embedding("proxiima_decision_vectors", recorder.clone()).await?;
    let shop = Shop::in_env(env, Role::admin(), Role::admin()).await?;
    let engine = shop.env.engine();
    // The embedder has been handed the text of every job.
    let embedded = async || -> Result<(), Box<dyn std::error::Error>> {
        let jobs = "SELECT count(*) FROM proxiima_core.embedding_jobs";
        for _ in 0..200 {
            engine.drain_embedding_jobs(100).await?;
            if shop.count(jobs).await? == 0 {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Err("jobs are left".into())
    };
    let said = |words: &str| serde_json::json!({"said": words, "speaker": "person"});
    let share = async |args: serde_json::Value| shop.call("core_share", args).await;
    let group = shop.group.into_inner();

    let made = shop
        .call(
            DECIDE,
            serde_json::json!({"statement": SLOTS, "rests_on": [said(QUEUE), said(FIFTEEN)]}),
        )
        .await?;
    let (decision, given) = (handle_of(&made)?, slot(&made, 1));
    embedded().await?;
    share(
        serde_json::json!({"action": "share", "decision": decision, "give": [given],
                             "to": group}),
    )
    .await?;
    embedded().await?;
    for action in ["take_back", "give"] {
        share(serde_json::json!({"action": action, "decision": decision, "sentence": given}))
            .await?;
        embedded().await?;
    }
    let ours = shop
        .call(
            DECIDE,
            serde_json::json!({"statement": MINE, "supersedes": decision,
                               "rests_on": [said("It rained.")]}),
        )
        .await?;
    embedded().await?;
    let joined = share(
        serde_json::json!({"action": "share", "decision": handle_of(&ours)?,
                                          "give": [given], "to": group}),
    )
    .await?;
    embedded().await?;
    let before = recorder.texts().len();
    engine
        .reconcile_embeddings(proxiima_core::EmbeddingReconcileScope::IncludeStale, None)
        .await?;
    embedded().await?;
    let joined = MemoryId::new(Uuid::parse_str(&handle_of(&joined)?)?);
    engine.ensure_fact_embedding(&shop.group, joined).await?;
    let texts = recorder.texts();
    assert!(texts.len() > before, "the rebuild embeds");
    let known: std::collections::BTreeSet<_> = texts.iter().map(String::as_str).collect();
    assert_eq!(known, [MINE, SLOTS].into());
    shop.env.shutdown().await;
    Ok(())
}

/// A caller with a personal space and a group space, each its own data
/// owner, served by one runtime whose router the test rewires.
struct TwoOwnerFixture {
    built: proxiima::BuiltProxiima,
    tools: CoreMcpTools,
    authz: AuthzContext,
    personal: OwnerId,
    shared: OwnerId,
    shared_space: String,
    router: Arc<proxiima_core::test_fixtures::TestEmbeddingRouter>,
    held: Arc<HeldWorker>,
    admin_pool: sqlx::PgPool,
}

impl TwoOwnerFixture {
    async fn boot(db_name: &str) -> Result<Self, Box<dyn std::error::Error>> {
        Self::boot_with_policy(db_name, proxiima_core::EmbeddingRuntimePolicy::default()).await
    }

    async fn boot_with_policy(
        db_name: &str,
        policy: proxiima_core::EmbeddingRuntimePolicy,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::boot_with(db_name, policy, None).await
    }

    /// `index` keeps the store's vectors in a host index instead of its
    /// database.
    async fn boot_with(
        db_name: &str,
        policy: proxiima_core::EmbeddingRuntimePolicy,
        index: Option<Arc<dyn VectorIndex>>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (runtime_url, platform_url) = split_role_urls(db_name).await?;
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
        let shared = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let router = Arc::new(proxiima_core::test_fixtures::TestEmbeddingRouter::default());
        let (built, held) = HeldWorker::boot(db_name, personal, router.clone(), |router| {
            let app = Proxiima::<AgentMemoryApp>::app().configure(|b| {
                b.database_url(runtime_url)
                    .store_number(0)
                    .platform_database_url(platform_url)
                    .owner(personal)
                    .embedding_router(router)
                    .embedding_runtime_policy(policy)
                    .served_surface(proxiima_core::ServedSurface::All)
            });
            match index {
                Some(index) => app.configure(|b| b.vector_index(index)).build(),
                None => app.build(),
            }
        })
        .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(personal, vec![personal, shared], Role::admin());
        let shared_space =
            server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let admin_pool = sqlx::PgPool::connect(&db_url(db_name)).await?;
        proxiima::testkit::store_sealed_memberships(&admin_pool, &authz).await?;
        Ok(Self {
            built,
            tools,
            authz,
            personal,
            shared,
            shared_space,
            router,
            held,
            admin_pool,
        })
    }

    async fn shutdown(self) {
        self.held.release();
        self.built.shutdown().await;
    }

    async fn remember(&self, space: &str, body: &str) -> Result<String, CoreMcpError> {
        let remembered = call_test_model_tool(
            &self.tools,
            self.authz.clone(),
            self.personal,
            "core_remember",
            serde_json::json!({"space": space, "title": "routed note", "body": body}),
        )
        .await?;
        Ok(remembered["handle"].as_str().expect("handle").to_owned())
    }

    async fn search(
        &self,
        mode: &str,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<serde_json::Value, CoreMcpError> {
        let mut args = serde_json::json!({
            "query": "needle", "mode": mode, "kind": "Fact", "limit": limit,
            "spaces": ["current", self.shared_space],
        });
        if let Some(cursor) = cursor {
            args["cursor"] = serde_json::json!(cursor);
        }
        call_test_model_tool(
            &self.tools,
            self.authz.clone(),
            self.personal,
            "core_search_memories",
            args,
        )
        .await
    }

    /// Every page of a search, in order.
    async fn search_all_pages(
        &self,
        mode: &str,
        limit: u32,
    ) -> Result<(Vec<String>, Vec<serde_json::Value>), Box<dyn std::error::Error>> {
        let mut handles = Vec::new();
        let mut pages = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..16 {
            let page = self.search(mode, limit, cursor.as_deref()).await?;
            handles.extend(
                page["memories"]
                    .as_array()
                    .expect("memories")
                    .iter()
                    .map(|memory| memory["memory"].as_str().expect("handle").to_owned()),
            );
            cursor = page["next_cursor"].as_str().map(str::to_owned);
            pages.push(page);
            if cursor.is_none() {
                return Ok((handles, pages));
            }
        }
        Err("search did not finish paging".into())
    }

    /// `(model_id, dim)` of stored chunks or a published head for `handle`.
    async fn stored_space(
        &self,
        handle: &str,
    ) -> Result<Option<(String, i16)>, Box<dyn std::error::Error>> {
        let memory_id = handle.parse::<Uuid>()?;
        Ok(sqlx::query_as(
            "SELECT model_id, dim FROM proxiima_core.embeddings WHERE entity_id = $1
                 UNION
                 SELECT model_id, dim FROM proxiima_core.embedding_heads WHERE entity_id = $1",
        )
        .bind(memory_id)
        .fetch_optional(&self.admin_pool)
        .await?)
    }

    async fn job_statuses(&self, handle: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        Ok(self
            .jobs(handle)
            .await?
            .into_iter()
            .map(|(status, _)| status)
            .collect())
    }

    async fn jobs(
        &self,
        handle: &str,
    ) -> Result<Vec<(String, Option<String>)>, Box<dyn std::error::Error>> {
        let memory_id = handle.parse::<Uuid>()?;
        Ok(sqlx::query_as(
            "SELECT status::text, last_error FROM proxiima_core.embedding_jobs WHERE entity_id = $1",
        )
        .bind(memory_id)
        .fetch_all(&self.admin_pool)
        .await?)
    }
}

/// Two data Owners on two models: each Owner's texts and queries reach only
/// its own endpoint, its vectors land in its own space, and a search over
/// both interleaves them by rank — scores from two models are not one scale
/// — while paging through every row exactly once.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn each_owner_embeds_and_searches_through_its_own_route() {
    use proxiima_core::embedding::EmbeddingDim;
    let split_db = clone_split_core_db("proxiima_core_route_owners")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let personal_client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        let shared_client = RecordingRouteEmbedding::new("route-b", EmbeddingDim::D1024);
        fixture
            .router
            .set_owner(fixture.personal, Some(personal_client.bound()));
        fixture
            .router
            .set_owner(fixture.shared, Some(shared_client.bound()));

        let personal_near = fixture.remember("current", "personal needle near").await?;
        let personal_far = fixture.remember("current", "personal needle far").await?;
        let shared_near = fixture
            .remember(&fixture.shared_space, "shared needle near")
            .await?;
        let shared_far = fixture
            .remember(&fixture.shared_space, "shared needle far")
            .await?;
        let drained = fixture
            .built
            .host()
            .engine()
            .drain_embedding_jobs(10)
            .await?;
        assert_eq!((drained.processed, drained.failed), (4, 0));

        let personal_texts = personal_client.texts();
        let shared_texts = shared_client.texts();
        assert_eq!(personal_texts.len(), 2, "{personal_texts:?}");
        assert_eq!(shared_texts.len(), 2, "{shared_texts:?}");
        assert!(personal_texts.iter().all(|text| text.contains("personal")));
        assert!(shared_texts.iter().all(|text| text.contains("shared")));
        for handle in [&personal_near, &personal_far] {
            assert_eq!(
                fixture.stored_space(handle).await?,
                Some(("route-a".to_owned(), 768))
            );
        }
        for handle in [&shared_near, &shared_far] {
            assert_eq!(
                fixture.stored_space(handle).await?,
                Some(("route-b".to_owned(), 1024))
            );
        }

        let whole = fixture.search("semantic", 10, None).await?;
        assert_eq!(whole["ranking"], "rank", "{whole}");
        let (visited, pages) = fixture.search_all_pages("semantic", 1).await?;
        // Rank 1 of each list, then rank 2; ties go to the later memory.
        let expected = vec![
            shared_near.clone(),
            personal_near.clone(),
            shared_far.clone(),
            personal_far.clone(),
        ];
        assert_eq!(visited, expected, "one row per page, every row once");
        assert!(pages.iter().all(|page| page["ranking"] == "rank"));
        let whole_handles: Vec<&str> = whole["memories"]
            .as_array()
            .expect("memories")
            .iter()
            .map(|memory| memory["memory"].as_str().expect("handle"))
            .collect();
        assert_eq!(whole_handles, expected, "paging matches the one-page order");

        // One query embed for `whole` plus one for page 1 of `search_all_pages`;
        // continuation pages reuse page 1's query vectors from the cursor.
        let queries = |texts: Vec<String>| texts.iter().filter(|text| *text == "needle").count();
        assert_eq!(pages.len(), 4);
        assert_eq!(queries(personal_client.texts()), 2);
        assert_eq!(queries(shared_client.texts()), 2);
        assert!(
            personal_client
                .texts()
                .iter()
                .all(|text| !text.contains("shared")),
            "no shared text reaches the personal endpoint"
        );
        assert!(
            shared_client
                .texts()
                .iter()
                .all(|text| !text.contains("personal")),
            "no personal text reaches the shared endpoint"
        );

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("per-owner routing test failed");
}

/// A client that, once armed, answers only after another client has also been
/// asked: the two queries of a search over two spaces must be in flight at the
/// same time. Sequential embedding leaves the first waiting until it gives up,
/// and the search degrades to lexical.
#[derive(Debug)]
struct RendezvousEmbedding {
    inner: Arc<RecordingRouteEmbedding>,
    armed: Arc<std::sync::atomic::AtomicBool>,
    meeting: Arc<tokio::sync::Barrier>,
}

#[async_trait::async_trait]
impl proxiima_core::embedding::EmbeddingClient for RendezvousEmbedding {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, proxiima_core::embedding::LlmError> {
        if self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::timeout(std::time::Duration::from_secs(5), self.meeting.wait())
                .await
                .map_err(|_| {
                    proxiima_core::embedding::LlmError::Internal(
                        "the other query never arrived".to_owned(),
                    )
                })?;
        }
        self.inner.embed(text).await
    }

    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    fn dim(&self) -> usize {
        self.inner.dim()
    }
}

/// A search over two spaces on two routes embeds its query once per route,
/// both at once: the providers' latencies overlap instead of adding up.
#[tokio::test]
async fn a_search_over_two_routes_embeds_its_query_on_both_at_once() {
    use proxiima_core::embedding::EmbeddingDim;
    let split_db = clone_split_core_db("proxiima_core_route_concurrent")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let meeting = Arc::new(tokio::sync::Barrier::new(2));
        let client = |model, dim| {
            let inner = RecordingRouteEmbedding::new(model, dim);
            let rendezvous = Arc::new(RendezvousEmbedding {
                inner,
                armed: armed.clone(),
                meeting: meeting.clone(),
            });
            proxiima_core::embedding::BoundEmbeddingClient::bind(rendezvous).expect("lane width")
        };
        fixture.router.set_owner(
            fixture.personal,
            Some(client("route-a", EmbeddingDim::D768)),
        );
        fixture
            .router
            .set_owner(fixture.shared, Some(client("route-b", EmbeddingDim::D1024)));
        fixture.remember("current", "personal needle near").await?;
        fixture
            .remember(&fixture.shared_space, "shared needle near")
            .await?;
        let drained = fixture
            .built
            .host()
            .engine()
            .drain_embedding_jobs(10)
            .await?;
        assert_eq!((drained.processed, drained.failed), (2, 0));

        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let found = fixture.search("hybrid", 10, None).await?;
        assert_eq!(found["degraded_to_lexical"], false, "{found}");
        assert_eq!(found["ranking"], "rank", "{found}");
        assert_eq!(found["memories"].as_array().expect("memories").len(), 2);

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("concurrent query embedding test failed");
}

/// One Owner's refused route refuses that Owner's writes and parks its
/// queued jobs, while the other Owner keeps writing and draining. An Owner
/// routed to no client writes without queuing anything.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_route_failure_stays_with_its_owner() {
    use proxiima_core::embedding::EmbeddingDim;
    let split_db = clone_split_core_db("proxiima_core_route_refusal")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let personal_client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        let shared_client = RecordingRouteEmbedding::new("route-b", EmbeddingDim::D1024);
        fixture
            .router
            .set_owner(fixture.personal, Some(personal_client.bound()));
        fixture
            .router
            .set_owner(fixture.shared, Some(shared_client.bound()));
        let queued = fixture
            .remember("current", "personal needle queued")
            .await?;

        fixture
            .router
            .refuse(fixture.personal, "no key for this owner");
        assert!(
            fixture
                .remember("current", "personal needle refused")
                .await
                .is_err(),
            "a write the route refuses must fail, not land unsearchable"
        );
        assert_eq!(
            fixture.router.refusals(),
            1,
            "each lookup may wait out the host's deadline"
        );
        let shared = fixture
            .remember(&fixture.shared_space, "shared needle routed")
            .await?;
        let drained = fixture
            .built
            .host()
            .engine()
            .drain_embedding_jobs(10)
            .await?;
        assert_eq!((drained.processed, drained.failed), (1, 0));
        assert!(personal_client.texts().is_empty());
        assert_eq!(shared_client.texts().len(), 1);
        assert_eq!(fixture.job_statuses(&queued).await?, vec!["pending"]);
        assert_eq!(fixture.stored_space(&queued).await?, None);
        assert_eq!(
            fixture.stored_space(&shared).await?,
            Some(("route-b".to_owned(), 1024))
        );

        let hybrid = fixture.search("hybrid", 10, None).await?;
        assert_eq!(hybrid["degraded_to_lexical"], true, "{hybrid}");
        assert_eq!(hybrid["ranking"], "rank", "{hybrid}");
        assert_eq!(hybrid["memories"].as_array().map(Vec::len), Some(2));
        let semantic = fixture.search("semantic", 10, None).await;
        assert!(
            matches!(&semantic, Err(CoreMcpError::SpacesUnsearched { unsearched_spaces, .. })
                if unsearched_spaces == &["current"]),
            "{semantic:?}"
        );
        assert!(
            personal_client.texts().is_empty(),
            "a refused route sends nothing"
        );

        fixture.router.set_owner(fixture.personal, None);
        let unrouted = fixture
            .remember("current", "personal needle unrouted")
            .await?;
        assert!(fixture.job_statuses(&unrouted).await?.is_empty());

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("route refusal isolation test failed");
}

/// Owners that share one client share one scale: the page merges by score,
/// as before routing, and the query is embedded once for both.
#[tokio::test]
async fn one_client_across_owners_ranks_by_score() {
    use proxiima_core::embedding::EmbeddingDim;
    let split_db = clone_split_core_db("proxiima_core_route_shared")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D1024);
        fixture.router.set_default(client.bound());

        let first = fixture.remember("current", "personal needle near").await?;
        let second = fixture
            .remember("current", "personal needle near again")
            .await?;
        let far = fixture
            .remember(&fixture.shared_space, "shared needle far")
            .await?;
        let drained = fixture
            .built
            .host()
            .engine()
            .drain_embedding_jobs(10)
            .await?;
        assert_eq!((drained.processed, drained.failed), (3, 0));

        let page = fixture.search("semantic", 10, None).await?;
        assert_eq!(page["ranking"], "score", "{page}");
        let handles: Vec<&str> = page["memories"]
            .as_array()
            .expect("memories")
            .iter()
            .map(|memory| memory["memory"].as_str().expect("handle"))
            .collect();
        // By rank this would be [second, far, first]; by score both near
        // rows outrank the far one.
        assert_eq!(handles, [second.as_str(), first.as_str(), far.as_str()]);
        let queries = client
            .texts()
            .iter()
            .filter(|text| *text == "needle")
            .count();
        assert_eq!(queries, 1, "one shared client embeds the query once");

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("shared-client ranking test failed");
}

impl TwoOwnerFixture {
    /// A search over the personal space only.
    async fn search_personal(&self, mode: &str) -> Result<serde_json::Value, CoreMcpError> {
        call_test_model_tool(
            &self.tools,
            self.authz.clone(),
            self.personal,
            "core_search_memories",
            serde_json::json!({
                "query": "needle", "mode": mode, "limit": 10, "spaces": ["current"],
            }),
        )
        .await
    }

    /// `(model_id, dim)` of every vector and every job for `handle`.
    #[allow(clippy::type_complexity)]
    async fn embedding_rows(
        &self,
        handle: &str,
    ) -> Result<(Vec<(String, i16)>, Vec<(String, i16)>), Box<dyn std::error::Error>> {
        let memory_id = handle.parse::<Uuid>()?;
        let vectors = sqlx::query_as(
            "SELECT model_id, dim FROM proxiima_core.embeddings
              WHERE entity_id = $1 ORDER BY model_id",
        )
        .bind(memory_id)
        .fetch_all(&self.admin_pool)
        .await?;
        let jobs = sqlx::query_as(
            "SELECT model_id, dim FROM proxiima_core.embedding_jobs
              WHERE entity_id = $1 ORDER BY model_id",
        )
        .bind(memory_id)
        .fetch_all(&self.admin_pool)
        .await?;
        Ok((vectors, jobs))
    }
}

fn returned_handles(page: &serde_json::Value) -> Vec<String> {
    page["memories"]
        .as_array()
        .expect("memories")
        .iter()
        .map(|memory| memory["memory"].as_str().expect("handle").to_owned())
        .collect()
}

/// An Owner moves to a new model with no search gap: while its route is
/// moving, every write is queued for both spaces and backfill fills the new
/// one, search stays on the old space until the host flips the route and
/// then moves with it, and purge leaves only the new space.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn an_owner_moves_to_a_new_model_without_a_search_gap() {
    use proxiima_core::EmbeddingSpaceRole;
    use proxiima_core::embedding::{EmbeddingDim, EmbeddingRoute};
    let split_db = clone_split_core_db("proxiima_core_route_move")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = &fixture.built.host().engine();
        let owner = fixture.personal;
        let old = RecordingRouteEmbedding::new("route-old", EmbeddingDim::D768);
        let new = RecordingRouteEmbedding::new("route-new", EmbeddingDim::D1024);
        let old_space = ("route-old".to_owned(), 768_i16);
        let new_space = ("route-new".to_owned(), 1024_i16);
        fixture.router.set_owner(owner, Some(old.bound()));

        let before = fixture
            .remember("current", "needle before the move")
            .await?;
        let drained = engine.drain_embedding_jobs(10).await?;
        assert_eq!((drained.processed, drained.failed), (1, 0));

        // Moving: new Facts and derived memories are queued for both spaces.
        fixture.router.set_route(
            owner,
            EmbeddingRoute::moving(Some(old.bound()), new.bound())?,
        );
        let during = fixture
            .remember("current", "needle during the move")
            .await?;
        assert_eq!(
            fixture.embedding_rows(&during).await?,
            (vec![], vec![new_space.clone(), old_space.clone()]),
            "a write while moving is queued for both spaces"
        );
        let derived = call_test_model_tool(
            &fixture.tools,
            fixture.authz.clone(),
            owner,
            "core_derive",
            serde_json::json!({
                "space": "current",
                "kind": "Abstraction",
                "title": "moved pattern",
                "body": "needle pattern across the move",
                "tags": [],
                "source_handles": [before, during],
                "model_id": "test-model"
            }),
        )
        .await?;
        let derived = derived["handle"].as_str().expect("handle").to_owned();
        assert_eq!(
            fixture.embedding_rows(&derived).await?,
            (vec![], vec![new_space.clone(), old_space.clone()]),
            "a derived memory queues current and next without a provider call"
        );

        engine
            .backfill_missing_embeddings(&fixture.authz, &owner, 100)
            .await?;
        let drained = engine.drain_embedding_jobs(20).await?;
        assert_eq!(drained.failed, 0);
        for handle in [&before, &during, &derived] {
            assert_eq!(
                fixture.embedding_rows(handle).await?,
                (vec![new_space.clone(), old_space.clone()], vec![]),
                "{handle} is embedded in both spaces"
            );
        }
        let coverage = engine.embedding_coverage(&owner).await?;
        let roles: Vec<_> = coverage
            .iter()
            .map(|row| (row.space.model_id().to_owned(), row.role))
            .collect();
        assert_eq!(
            roles,
            vec![
                ("route-new".to_owned(), EmbeddingSpaceRole::Next),
                ("route-old".to_owned(), EmbeddingSpaceRole::Current),
            ]
        );
        for row in &coverage {
            assert!(row.counts.embeddable >= 3, "{row:?}");
            assert_eq!(row.counts.embedded, row.counts.embeddable, "{row:?}");
            assert_eq!(row.counts.pending + row.counts.processing, 0, "{row:?}");
        }

        // Search reads the old space until the flip.
        let (old_seen, new_seen) = (old.texts().len(), new.texts().len());
        let page = fixture.search_personal("semantic").await?;
        assert_eq!(page["ranking"], "score", "{page}");
        let found = returned_handles(&page);
        for handle in [&before, &during] {
            assert!(found.contains(handle), "{page}");
        }
        assert_eq!(
            old.texts().len(),
            old_seen + 1,
            "the query embeds through current"
        );
        assert_eq!(new.texts().len(), new_seen, "next serves no query");

        // The flip: search moves with the route, with every memory already
        // embedded in the new space.
        fixture.router.set_owner(owner, Some(new.bound()));
        let (old_seen, new_seen) = (old.texts().len(), new.texts().len());
        let page = fixture.search_personal("semantic").await?;
        let found = returned_handles(&page);
        for handle in [&before, &during] {
            assert!(found.contains(handle), "{page}");
        }
        assert_eq!(
            new.texts().len(),
            new_seen + 1,
            "the query embeds through the new model"
        );
        assert_eq!(
            old.texts().len(),
            old_seen,
            "the old model sees nothing after the flip"
        );

        let coverage = engine.embedding_coverage(&owner).await?;
        let unrouted = coverage
            .iter()
            .find(|row| row.role == EmbeddingSpaceRole::Unrouted)
            .expect("the old space is left over until purged");
        assert_eq!(unrouted.space.model_id(), "route-old");
        assert!(unrouted.counts.vectors >= 3, "{unrouted:?}");

        let purged = engine.purge_embedding_spaces(&owner).await?.deleted;
        assert_eq!(purged.vectors, unrouted.counts.vectors);
        assert_eq!(purged.heads, unrouted.counts.embedded);
        let coverage = engine.embedding_coverage(&owner).await?;
        assert_eq!(coverage.len(), 1, "{coverage:?}");
        assert_eq!(coverage[0].role, EmbeddingSpaceRole::Current);
        assert_eq!(coverage[0].space.model_id(), "route-new");
        for handle in [&before, &during, &derived] {
            assert_eq!(
                fixture.embedding_rows(handle).await?,
                (vec![new_space.clone()], vec![]),
                "{handle} keeps only its new vector"
            );
        }
        let after = fixture.remember("current", "needle after the move").await?;
        assert_eq!(
            fixture.embedding_rows(&after).await?,
            (vec![], vec![new_space.clone()]),
            "after the flip a write is queued for the new space only"
        );
        Ok(())
    }
    .await;
    result.expect("model move test failed");
}

/// A transferred memory is embedded under its new Owner's route: its vector
/// in a space the destination does not route goes with the transfer, and it
/// is queued for the destination's space. A destination the host cannot
/// route refuses the transfer.
#[tokio::test]
async fn a_transferred_memory_moves_to_the_destinations_space() {
    use proxiima_core::embedding::EmbeddingDim;
    let split_db = clone_split_core_db("proxiima_core_route_transfer")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = &fixture.built.host().engine();
        let personal_client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        let shared_client = RecordingRouteEmbedding::new("route-b", EmbeddingDim::D1024);
        fixture
            .router
            .set_owner(fixture.personal, Some(personal_client.bound()));
        fixture
            .router
            .refuse(fixture.shared, "tenant config unavailable");

        let moved = fixture
            .remember("current", "needle that changes hands")
            .await?;
        engine.drain_embedding_jobs(10).await?;
        let personal_space = ("route-a".to_owned(), 768_i16);
        let shared_space = ("route-b".to_owned(), 1024_i16);
        assert_eq!(
            fixture.embedding_rows(&moved).await?,
            (vec![personal_space.clone()], vec![])
        );
        let entity = proxiima_core::EntityId::Memory(MemoryId::new(moved.parse::<Uuid>()?));

        let refused = engine
            .transfer_to_owner(&fixture.authz, entity, fixture.shared)
            .await
            .expect_err("an unroutable destination refuses the transfer");
        assert!(
            refused.to_string().contains("no embedding route"),
            "{refused}"
        );
        assert_eq!(
            fixture.embedding_rows(&moved).await?,
            (vec![personal_space.clone()], vec![]),
            "a refused transfer moves nothing"
        );

        fixture
            .router
            .set_owner(fixture.shared, Some(shared_client.bound()));
        engine
            .transfer_to_owner(&fixture.authz, entity, fixture.shared)
            .await?;
        assert_eq!(
            fixture.embedding_rows(&moved).await?,
            (vec![], vec![shared_space.clone()]),
            "the source's vector goes; the destination's space is queued"
        );
        let job_owner: Uuid = sqlx::query_scalar(
            "SELECT owner_id FROM proxiima_core.embedding_jobs WHERE model_id = 'route-b'",
        )
        .fetch_one(&fixture.admin_pool)
        .await?;
        assert_eq!(job_owner, fixture.shared.into_inner());

        let drained = engine.drain_embedding_jobs(10).await?;
        assert_eq!((drained.processed, drained.failed), (1, 0));
        assert!(
            shared_client
                .texts()
                .iter()
                .any(|text| text.contains("changes hands")),
            "the destination's endpoint embeds the moved text"
        );
        assert_eq!(
            fixture.embedding_rows(&moved).await?,
            (vec![shared_space], vec![])
        );
        Ok(())
    }
    .await;
    result.expect("transfer retarget test failed");
}

/// A purge for an Owner the host cannot route deletes nothing.
#[tokio::test]
async fn an_unroutable_owner_is_never_purged() {
    use proxiima_core::embedding::EmbeddingDim;
    let split_db = clone_split_core_db("proxiima_core_route_purge_refusal")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = &fixture.built.host().engine();
        let owner = fixture.personal;
        let client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        fixture.router.set_owner(owner, Some(client.bound()));
        let kept = fixture.remember("current", "needle kept").await?;
        engine.drain_embedding_jobs(10).await?;

        fixture.router.refuse(owner, "tenant config unavailable");
        let err = engine
            .purge_embedding_spaces(&owner)
            .await
            .expect_err("a route error purges nothing");
        assert!(
            err.to_string().contains("tenant config unavailable"),
            "{err}"
        );
        assert_eq!(
            fixture.embedding_rows(&kept).await?.0,
            vec![("route-a".to_owned(), 768)]
        );
        Ok(())
    }
    .await;
    result.expect("purge refusal test failed");
}

/// Resolve once `count` backends wait on an advisory lock in this database.
async fn wait_for_advisory_waiters(
    pool: &sqlx::PgPool,
    count: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(RETRY_RECOVERY_PATIENCE, async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT pid) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            )
            .fetch_one(pool)
            .await?;
            if waiting >= count {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| format!("{count} backends never waited on an advisory lock"))??;
    Ok(())
}

/// Owners B < A. A unit writes to A and stays open; a transfer from B to A
/// holds B's owner fence and waits for A's, which the unit holds; a purge of
/// B holds B's route revision lock and waits for B's fence. The unit's next
/// write, to B, is retryable at once instead of waiting on the purge, which
/// would close the cycle, and once the unit is dropped the transfer and the
/// purge both finish.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_unit_does_not_wait_on_a_purge_behind_a_transfer_it_blocks() {
    use proxiima_core::embedding::EmbeddingDim;
    let split_db = clone_split_core_db("proxiima_core_route_unit_purge")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = Arc::clone(fixture.built.host().engine());
        let client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        for owner in [fixture.personal, fixture.shared] {
            fixture.router.set_owner(owner, Some(client.bound()));
        }
        let (b, b_space, a) = if fixture.personal < fixture.shared {
            (fixture.personal, "current".to_owned(), fixture.shared)
        } else {
            (
                fixture.shared,
                fixture.shared_space.clone(),
                fixture.personal,
            )
        };
        let moved = fixture
            .remember(&b_space, "needle that changes hands")
            .await?;
        let entity = proxiima_core::EntityId::Memory(MemoryId::new(moved.parse::<Uuid>()?));
        let note = |title: &str| proxiima_core::AgentNoteV1 {
            note_id: Uuid::now_v7(),
            title: title.into(),
            body: title.into(),
            tags: Vec::new(),
            idempotency_key: None,
        };
        let (first, second) = (note("written to A"), note("written to B"));

        let mut unit = engine.unit_of_work(&fixture.authz).await?;
        unit.ingest_fact(proxiima_core::FactWrite::new(a, "unit-first", &first))
            .await?;
        let transfer = tokio::spawn({
            let (engine, authz) = (Arc::clone(&engine), fixture.authz.clone());
            async move { engine.transfer_to_owner(&authz, entity, a).await }
        });
        wait_for_advisory_waiters(&fixture.admin_pool, 1).await?;
        let purge = tokio::spawn({
            let engine = Arc::clone(&engine);
            async move { engine.purge_embedding_spaces(&b).await }
        });
        wait_for_advisory_waiters(&fixture.admin_pool, 2).await?;

        let refused = tokio::time::timeout(
            RETRY_RECOVERY_PATIENCE,
            unit.ingest_fact(proxiima_core::FactWrite::new(b, "unit-second", &second)),
        )
        .await
        .map_err(|_| "the unit waited on the purge")?
        .expect_err("the purge holds B's route revision lock");
        assert!(
            refused
                .to_string()
                .contains("concurrent embedding route maintenance"),
            "{refused}"
        );
        drop(unit);
        tokio::time::timeout(RETRY_RECOVERY_PATIENCE, transfer)
            .await
            .map_err(|_| "the transfer never finished")??
            .map_err(|err| err.to_string())?;
        tokio::time::timeout(RETRY_RECOVERY_PATIENCE, purge)
            .await
            .map_err(|_| "the purge never finished")??
            .map_err(|err| err.to_string())?;
        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("unit, transfer and purge test failed");
}

/// Route both Owners of `fixture` through `client` at `revision`.
fn route_both_at(fixture: &TwoOwnerFixture, client: &Arc<RecordingRouteEmbedding>, revision: u64) {
    for owner in [fixture.personal, fixture.shared] {
        fixture.router.set_route(
            owner,
            proxiima_core::embedding::EmbeddingRoute::current(client.bound())
                .with_revision(revision),
        );
    }
}

fn unit_note(title: &str) -> proxiima_core::AgentNoteV1 {
    proxiima_core::AgentNoteV1 {
        note_id: Uuid::now_v7(),
        title: title.into(),
        body: title.into(),
        tags: Vec::new(),
        idempotency_key: None,
    }
}

/// Two Owners with no minimum route revision row yet. Two open units each
/// write one Owner at revision 1, inserting its row; the first unit's write
/// to the other Owner is retryable at once instead of waiting on the row
/// the other unit inserted, and the second unit then writes the first's
/// Owner and commits.
#[tokio::test]
async fn crossed_units_raising_absent_floors_retry_instead_of_deadlocking() {
    use proxiima_core::embedding::EmbeddingDim;
    let split_db = clone_split_core_db("proxiima_core_route_floor_absent")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = Arc::clone(fixture.built.host().engine());
        let client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        route_both_at(&fixture, &client, 1);
        let (a, b) = (fixture.personal, fixture.shared);
        let (n1, n2, n3, n4) = (
            unit_note("one writes A"),
            unit_note("two writes B"),
            unit_note("one writes B"),
            unit_note("two writes A"),
        );

        let mut one = engine.unit_of_work(&fixture.authz).await?;
        one.ingest_fact(proxiima_core::FactWrite::new(a, "one-a", &n1))
            .await?;
        let mut two = engine.unit_of_work(&fixture.authz).await?;
        two.ingest_fact(proxiima_core::FactWrite::new(b, "two-b", &n2))
            .await?;
        let refused = tokio::time::timeout(
            RETRY_RECOVERY_PATIENCE,
            one.ingest_fact(proxiima_core::FactWrite::new(b, "one-b", &n3)),
        )
        .await
        .map_err(|_| "unit one waited on B's floor row")?
        .expect_err("unit two holds B's floor-write lock");
        assert!(
            refused
                .to_string()
                .contains("concurrent embedding route floor raise"),
            "{refused}"
        );
        drop(one);
        tokio::time::timeout(
            RETRY_RECOVERY_PATIENCE,
            two.ingest_fact(proxiima_core::FactWrite::new(a, "two-a", &n4)),
        )
        .await
        .map_err(|_| "unit two waited on A's floor")??;
        two.commit().await?;
        let floors: Vec<Option<i64>> = sqlx::query_scalar(
            "SELECT min_revision FROM proxiima_core.embedding_route_revisions
              WHERE owner_id = ANY($1) ORDER BY owner_id",
        )
        .bind(vec![a.into_inner(), b.into_inner()])
        .fetch_all(&fixture.admin_pool)
        .await?;
        assert_eq!(floors, vec![Some(1), Some(1)]);
        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("crossed absent floor test failed");
}

/// An Owner at minimum revision 1. A unit writes it at revision 1, raising
/// nothing and holding the floor-write lock shared, and stays open; a
/// transfer into it at revision 2 waits for that lock to raise the minimum.
/// The unit's second write of the same Owner, at revision 2, never waits on
/// the transfer: `PostgreSQL` grants its raise ahead of the waiting
/// transfer, or the session refuses it as retryable at once. Once the unit
/// ends, the transfer finishes.
#[tokio::test]
async fn a_unit_does_not_wait_on_a_same_owner_raise_behind_its_fence() {
    use proxiima_core::embedding::EmbeddingDim;
    let split_db = clone_split_core_db("proxiima_core_route_floor_same_owner")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = Arc::clone(fixture.built.host().engine());
        let client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        route_both_at(&fixture, &client, 1);
        let a = fixture.shared;
        fixture
            .remember(&fixture.shared_space, "sets A's floor to 1")
            .await?;
        let moved = fixture.remember("current", "moves into A").await?;
        let entity = proxiima_core::EntityId::Memory(MemoryId::new(moved.parse::<Uuid>()?));
        let (first, second) = (
            unit_note("first write of A"),
            unit_note("second write of A"),
        );

        let mut unit = engine.unit_of_work(&fixture.authz).await?;
        unit.ingest_fact(proxiima_core::FactWrite::new(a, "unit-first", &first))
            .await?;
        route_both_at(&fixture, &client, 2);
        let transfer = tokio::spawn({
            let (engine, authz) = (Arc::clone(&engine), fixture.authz.clone());
            async move { engine.transfer_to_owner(&authz, entity, a).await }
        });
        wait_for_advisory_waiters(&fixture.admin_pool, 1).await?;

        let raised = tokio::time::timeout(
            RETRY_RECOVERY_PATIENCE,
            unit.ingest_fact(proxiima_core::FactWrite::new(a, "unit-second", &second)),
        )
        .await
        .map_err(|_| "the unit waited on the transfer's floor raise")?;
        match raised {
            Ok(_) => unit.commit().await?,
            Err(refused) => {
                assert!(
                    refused
                        .to_string()
                        .contains("concurrent embedding route floor raise"),
                    "{refused}"
                );
                drop(unit);
            }
        }
        tokio::time::timeout(RETRY_RECOVERY_PATIENCE, transfer)
            .await
            .map_err(|_| "the transfer never finished")??
            .map_err(|err| err.to_string())?;
        let floor: Option<i64> = sqlx::query_scalar(
            "SELECT min_revision FROM proxiima_core.embedding_route_revisions WHERE owner_id = $1",
        )
        .bind(a.into_inner())
        .fetch_one(&fixture.admin_pool)
        .await?;
        assert_eq!(floor, Some(2));
        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("same-owner floor raise test failed");
}

/// An Owner with no minimum route revision row, routed through no space
/// and no revision. A unit forgets one of its memories, holding the memory's
/// series lock, and stays open; a writer appending to that series through
/// the Owner's first revisioned route takes the floor-write lock exclusively
/// to raise the minimum and waits on the series. The unit's next write, an
/// ingest through the unrevisioned route that names no space, is unrouted
/// (`Proxiima.Embeddings.storedWithoutRoute`): it takes no floor-write lock,
/// so it is stored at once instead of waiting on the raise, which would
/// close the cycle, and once the unit commits the writer raises the minimum.
#[tokio::test]
async fn an_unrevisioned_write_with_no_space_does_not_wait_on_a_raise_behind_its_forget() {
    use proxiima_core::embedding::{EmbeddingDim, EmbeddingRoute};
    let split_db = clone_split_core_db("proxiima_core_route_floor_empty_route")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = Arc::clone(fixture.built.host().engine());
        let client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        let owner = fixture.personal;
        fixture.router.set_route(owner, EmbeddingRoute::none());
        let forgotten = fixture
            .remember("current", "the series both sides lock")
            .await?;
        let forgotten_id = MemoryId::new(forgotten.parse::<Uuid>()?);
        let note = unit_note("written through no route");

        let mut unit = engine.unit_of_work(&fixture.authz).await?;
        unit.forget(owner, forgotten_id).await?;
        fixture.router.set_route(
            owner,
            EmbeddingRoute::current(client.bound()).with_revision(1),
        );
        let append = tokio::spawn({
            let (tools, authz) = (fixture.tools.clone(), fixture.authz.clone());
            async move {
                call_test_model_tool(
                    &tools,
                    authz,
                    owner,
                    "core_remember",
                    serde_json::json!({
                        "space": "current", "title": "next version", "body": "next version",
                        "supersedes": forgotten, "idempotency_key": "append-behind-forget",
                    }),
                )
                .await
            }
        });
        wait_for_advisory_waiters(&fixture.admin_pool, 1).await?;
        fixture.router.set_route(owner, EmbeddingRoute::none());

        let stored = tokio::time::timeout(
            RETRY_RECOVERY_PATIENCE,
            unit.ingest_fact(proxiima_core::FactWrite::new(
                owner,
                "unit-empty-route",
                &note,
            )),
        )
        .await
        .map_err(|_| "the unit waited on the appender's floor raise")??;
        unit.commit().await?;
        let handle = stored.memory_id.into_inner().to_string();
        assert!(
            fixture.job_statuses(&handle).await?.is_empty(),
            "an unrouted ingest queues no job"
        );
        tokio::time::timeout(RETRY_RECOVERY_PATIENCE, append)
            .await
            .map_err(|_| "the appender never finished")??
            .map_err(|err| err.to_string())?;
        let floor: Option<i64> = sqlx::query_scalar(
            "SELECT min_revision FROM proxiima_core.embedding_route_revisions WHERE owner_id = $1",
        )
        .bind(owner.into_inner())
        .fetch_one(&fixture.admin_pool)
        .await?;
        assert_eq!(floor, Some(1));
        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("empty unrevisioned route test failed");
}

/// `Proxiima.Embeddings.storedWithoutRoute` end to end: an Owner fenced at
/// revision 1 whose router then answers no route, as a gateway does while its
/// provider is off, still remembers. The memory is searchable by words at
/// once and queues no job, and the catch-up embeds it once a route names a
/// space again.
#[tokio::test]
async fn a_memory_remembered_while_the_route_names_nothing_is_embedded_once_one_returns() {
    use proxiima_core::embedding::{EmbeddingDim, EmbeddingRoute};
    let split_db = clone_split_core_db("proxiima_core_stored_without_route")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = Arc::clone(fixture.built.host().engine());
        let client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        let owner = fixture.personal;
        fixture.router.set_route(
            owner,
            EmbeddingRoute::current(client.bound()).with_revision(1),
        );
        assert!(matches!(
            engine.fence_embedding_writes_at_revision(&owner, 1).await?,
            proxiima_core::AtRevision::Done(_)
        ));

        fixture.router.set_route(owner, EmbeddingRoute::none());
        // Another write holds the Owner's route revision lock shared: the
        // ingest takes it shared too and does not wait.
        let mut writer = fixture.admin_pool.begin().await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock_shared(hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0))",
        )
        .bind(owner.into_inner())
        .execute(&mut *writer)
        .await?;
        tokio::time::timeout(
            RETRY_RECOVERY_PATIENCE,
            fixture.remember("current", "a note remembered beside another write"),
        )
        .await
        .map_err(|_| "the ingest waited on a shared route revision lock")??;
        writer.rollback().await?;
        // A purge stand-in holds it exclusively: the ingest waits for it.
        let mut purge = fixture.admin_pool.begin().await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0))",
        )
        .bind(owner.into_inner())
        .execute(&mut *purge)
        .await?;
        let handle = {
            let remembered =
                fixture.remember("current", "a needle remembered while the provider is off");
            tokio::pin!(remembered);
            tokio::select! {
                stored = &mut remembered => {
                    return Err(format!("stored without the route revision lock: {stored:?}").into());
                }
                waited = wait_for_advisory_waiters(&fixture.admin_pool, 1) => waited?,
            }
            purge.rollback().await?;
            remembered.await?
        };
        assert!(
            fixture.job_statuses(&handle).await?.is_empty(),
            "no route, no job"
        );
        let found = fixture.search("lexical", 10, None).await?;
        assert!(
            found["memories"]
                .as_array()
                .expect("memories")
                .iter()
                .any(|memory| memory["memory"] == handle.as_str()),
            "a search by words finds it: {found}"
        );

        fixture.router.set_route(
            owner,
            EmbeddingRoute::current(client.bound()).with_revision(2),
        );
        let reconciled = engine
            .reconcile_embeddings(proxiima_core::EmbeddingReconcileScope::MissingOnly, None)
            .await?;
        assert_eq!(reconciled.enqueued, 2, "{reconciled:?}");
        engine.drain_embedding_jobs(10).await?;
        assert_eq!(
            fixture.stored_space(&handle).await?,
            Some(("route-a".to_owned(), 768))
        );
        fixture.shutdown().await;
        Ok(())
    })
    .await;
    result.expect("a memory stored without a route was not embedded once one returned");
}

/// `Proxiima.Embeddings.catchUpOwed` end to end: an ingest reads a route
/// that names nothing, as a gateway answers while its provider is off, and
/// stays open in a unit. The provider returns and the host's catch-up sweep
/// finishes, finding nothing to queue, before the unit commits. The write
/// recorded the Owner's catch-up in its own transaction, so the next drain
/// queues and embeds the memory with no further sweep, and clears it.
#[tokio::test]
async fn a_memory_committed_after_the_catch_up_sweep_is_embedded_by_the_drain() {
    use proxiima_core::embedding::{EmbeddingDim, EmbeddingRoute};
    let split_db = clone_split_core_db("proxiima_core_catch_up_owed")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = Arc::clone(fixture.built.host().engine());
        let client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        let owner = fixture.personal;
        fixture.router.set_route(owner, EmbeddingRoute::none());
        let note = unit_note("remembered while the provider is off");
        let mut unit = engine.unit_of_work(&fixture.authz).await?;
        let stored = unit
            .ingest_fact(proxiima_core::FactWrite::new(owner, "catch-up-owed", &note))
            .await?;

        fixture.router.set_route(
            owner,
            EmbeddingRoute::current(client.bound()).with_revision(1),
        );
        let swept = engine
            .reconcile_embeddings(proxiima_core::EmbeddingReconcileScope::MissingOnly, None)
            .await?;
        assert_eq!(swept.enqueued, 0, "the sweep sees no uncommitted memory");
        unit.commit().await?;
        let handle = stored.memory_id.into_inner().to_string();
        assert!(
            fixture.job_statuses(&handle).await?.is_empty(),
            "an unrouted ingest queues no job"
        );
        let owed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.embedding_catch_ups WHERE owner_id = $1",
        )
        .bind(owner.into_inner())
        .fetch_one(&fixture.admin_pool)
        .await?;
        assert_eq!(owed, 1, "the write recorded the Owner's catch-up");

        engine.drain_embedding_jobs(10).await?;
        assert_eq!(
            fixture.stored_space(&handle).await?,
            Some(("route-a".to_owned(), 768)),
            "the drain queued and embedded the memory"
        );
        let owed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.embedding_catch_ups WHERE owner_id = $1",
        )
        .bind(owner.into_inner())
        .fetch_one(&fixture.admin_pool)
        .await?;
        assert_eq!(owed, 0, "the catch-up is cleared");
        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("a memory committed after the catch-up sweep was not embedded");
}

/// The database roles a host runs with embed a Goal as they embed a memory. A
/// member who works a group's Goals and writes none of its memories sets two:
/// one while the route names nothing, one through a route with a revision. The
/// drain embeds both, and a search beside them returns the memory alone.
#[tokio::test]
async fn a_members_goals_are_embedded_in_the_groups_space() {
    use proxiima_core::embedding::{EmbeddingDim, EmbeddingRoute};
    let split_db = clone_split_core_db("proxiima_core_goal_embeddings")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = Arc::clone(fixture.built.host().engine());
        let client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        let member = OwnerId::from(UserId::new(Uuid::now_v7()));
        let works_goals = Role::viewer().with_goals(proxiima_core::GoalAccess::Works);
        let authz = space_authz(member, vec![member, fixture.shared], works_goals);
        proxiima::testkit::store_sealed_memberships(&fixture.admin_pool, &authz).await?;
        let set = async |title: &str| -> Result<String, Box<dyn std::error::Error>> {
            let goal = call_test_model_tool(
                &fixture.tools,
                authz.clone(),
                member,
                "core_goal",
                serde_json::json!({
                    "action": "set", "schema_id": "core/simple-text-v1",
                    "space": fixture.shared_space, "title": title, "text": "a needle",
                }),
            )
            .await?;
            Ok(goal["handle"].as_str().ok_or("handle")?.to_owned())
        };

        fixture
            .router
            .set_route(fixture.shared, EmbeddingRoute::none());
        let unrouted = set("Set while the provider is off").await?;
        assert_eq!(fixture.embedding_rows(&unrouted).await?, (vec![], vec![]));

        route_both_at(&fixture, &client, 1);
        let routed = set("Set while the route names a space").await?;
        let space = vec![("route-a".to_owned(), 768)];
        assert_eq!(
            fixture.embedding_rows(&routed).await?,
            (vec![], space.clone())
        );
        let note = fixture.remember(&fixture.shared_space, "a needle").await?;
        engine.drain_embedding_jobs(10).await?;
        engine.drain_embedding_jobs(10).await?;
        for handle in [&unrouted, &routed, &note] {
            assert_eq!(
                fixture.embedding_rows(handle).await?,
                (space.clone(), vec![])
            );
        }
        assert!(
            client
                .texts()
                .contains(&"Set while the provider is off\na needle".to_owned())
        );
        let found = fixture.search("semantic", 10, None).await?;
        assert_eq!(returned_handles(&found), [note]);
        fixture.shutdown().await;
        Ok(())
    })
    .await;
    result.expect("a member's Goals were not embedded in the group's space");
}

/// A person with whom one Goal of another space is shared asks for it in words
/// it does not have. They find it by the vector the question gets for their own
/// space, where the two spaces share a model, and the other space's provider
/// never sees the question. With another model of their own the Goal's words
/// alone find it. A store with a host's vector index answers the same.
#[tokio::test]
async fn a_recall_finds_a_shared_goal_by_meaning_and_asks_no_other_provider() {
    use proxiima_core::embedding::{EmbeddingDim, EmbeddingRoute};
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        for hosted in [false, true] {
            let split_db = if hosted {
                clone_split_core_db_host_index("proxiima_core_shared_goal_index").await?
            } else {
                clone_split_core_db("proxiima_core_shared_goal_meaning").await?
            };
            let index = hosted.then(|| {
                Arc::new(proxiima_core::storage_ports::InMemoryVectorIndex::default()) as _
            });
            let policy = proxiima_core::EmbeddingRuntimePolicy::default();
            let fixture = TwoOwnerFixture::boot_with(split_db.name(), policy, index).await?;
            let theirs = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
            route_both_at(&fixture, &theirs, 1);
            let call = |authz: &AuthzContext, owner, tool, args| {
                call_test_model_tool(&fixture.tools, authz.clone(), owner, tool, args)
            };
            let set = serde_json::json!({ "action": "set", "schema_id": "core/simple-text-v1",
                "title": "Repair the boathouse roof", "text": "Before winter" });
            let goal = call(&fixture.authz, fixture.personal, "core_goal", set).await?;
            let person = OwnerId::from(UserId::new(Uuid::now_v7()));
            let share = serde_json::json!({ "action": "grant_access", "goal": goal["handle"],
                "subject": person.into_inner(), "read_ceiling": "None",
                "write_ceiling": "None", "works_goals": false, "manage": false });
            call(&fixture.authz, fixture.personal, "core_goal", share).await?;
            fixture
                .built
                .host()
                .engine()
                .drain_embedding_jobs(10)
                .await?;

            let guest = space_authz(person, vec![person], Role::admin());
            proxiima::testkit::store_sealed_memberships(&fixture.admin_pool, &guest).await?;
            let finds = async |question: &str| -> Result<bool, CoreMcpError> {
                let asked = serde_json::json!({ "query": question });
                let recalled = call(&guest, person, "core_recall", asked).await?;
                let sketches = recalled["sketches"].as_array().cloned().unwrap_or_default();
                Ok(sketches
                    .iter()
                    .any(|sketch| sketch["handle"] == goal["handle"]))
            };
            let question = "Is the hut by the water still leaking?";
            for (model, by_meaning) in [("route-a", true), ("route-b", false)] {
                let own = RecordingRouteEmbedding::new(model, EmbeddingDim::D768);
                let route = EmbeddingRoute::current(own.bound()).with_revision(1);
                fixture.router.set_route(person, route);
                assert_eq!(finds(question).await?, by_meaning, "{hosted} {model}");
                assert!(finds("boathouse").await?, "{hosted} {model}");
                assert_eq!(own.texts().len(), 2, "the question goes to their provider");
            }
            assert_eq!(theirs.texts(), ["Repair the boathouse roof\nBefore winter"]);
            fixture.shutdown().await;
        }
        Ok(())
    })
    .await;
    result.expect("a shared Goal was not found by its meaning");
}

/// Who holds a grant on one Goal has no role in its space. An edit of theirs
/// that waits while another replica raises the space's minimum revision is
/// refused as the owner's own is, not queued in the space the owner left.
#[tokio::test]
async fn an_edit_on_a_goal_grant_is_refused_below_the_controllers_minimum_revision() {
    use proxiima_core::embedding::EmbeddingDim;
    use proxiima_core::verbs::goal_write::{
        GoalAuthorship, GoalPayloadWrite, GoalTopologyWrite, IdempotencyKey,
    };
    use proxiima_core::{
        GoalAudienceGrantInput, GoalCreatePayloadWriteRequest, GoalModifyRequest, SimpleTextGoalV1,
    };
    let split_db = clone_split_core_db("proxiima_core_goal_grant_route")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = Arc::clone(fixture.built.host().engine());
        let client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        route_both_at(&fixture, &client, 1);
        let owner = fixture.personal;
        let payload = |title| GoalPayloadWrite::from_payload(title, "It sticks", SimpleTextGoalV1 {});
        let create = GoalCreatePayloadWriteRequest {
            owner,
            topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())?,
            payload: payload("Fix the gate")?,
            request_id: IdempotencyKey::new("set")?,
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        };
        let goal = engine
            .create_goal_from_payload_write(&fixture.authz, &create)
            .await?;
        let guest = UserId::new(Uuid::now_v7());
        let grant = GoalAudienceGrantInput {
            goal: goal.goal_handle,
            subject: guest.into(),
            role: Role::editor(),
            expires_at: None,
        };
        engine.grant_goal_access(&fixture.authz, &grant).await?;
        let guest = verified(AuthzContext::for_subject(guest, AuthPath::HostBearer));

        let mut fence = fixture.admin_pool.begin().await?;
        for raise in [
            "SELECT pg_advisory_xact_lock(proxiima_core.route_revision_lock_key($1))",
            "UPDATE proxiima_core.embedding_route_revisions SET min_revision = 2 WHERE owner_id = $1",
        ] {
            let raised = sqlx::query(raise).bind(owner.into_inner());
            assert_eq!(raised.execute(&mut *fence).await?.rows_affected(), 1);
        }
        let edit = GoalModifyRequest {
            prerequisites: None,
            owner,
            prior_goal_id: goal.goal_id,
            replacement: payload("Fix the gate and the fence")?,
            authorship: GoalAuthorship::User,
            request_id: IdempotencyKey::new("edit")?,
            evidence: None,
            motivated_by: None,
            author_self_perspective_id: None,
        };
        let edited = engine.modify_goal(&guest, &edit);
        let raise = async {
            wait_for_advisory_waiters(&fixture.admin_pool, 1).await?;
            fence.commit().await?;
            Ok::<(), Box<dyn std::error::Error>>(())
        };
        let (edited, raised) = futures::future::join(edited, raise).await;
        raised?;
        let refused = edited.expect_err("the edit's route lags the minimum").to_string();
        assert!(refused.contains("lags this owner's minimum revision"), "{refused}");
        let versions = || {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM proxiima_core.goal")
                .fetch_one(&fixture.admin_pool)
        };
        assert_eq!(versions().await?, 1);
        route_both_at(&fixture, &client, 2);
        engine.modify_goal(&guest, &edit).await?;
        assert_eq!(versions().await?, 2, "the same edit through the current route");
        fixture.shutdown().await;
        Ok(())
    })
    .await;
    result.expect("an edit on a Goal grant passed the minimum revision");
}

/// A turn queued for no space makes its Owner owe a catch-up, and a call
/// whose only turn was erased stored nothing to catch up on.
#[tokio::test]
async fn a_call_of_erased_turns_owes_no_catch_up() {
    use proxiima_core::embedding::EmbeddingRoute;
    let split_db = clone_split_core_db("proxiima_core_catch_up_erased")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let owner = fixture.personal;
        fixture.router.set_route(owner, EmbeddingRoute::none());
        fixture
            .built
            .host()
            .engine()
            .begin_conversation_erase(fixture.built.system_authority(), owner, "gone")
            .await?;
        let old = serde_json::json!({
            "idempotency_key": "old", "conversation_id": "gone", "speaker": "user",
            "text": "Said long ago", "observed_at": "2026-01-01T00:00:00Z",
        });
        let new = serde_json::json!({
            "idempotency_key": "new", "conversation_id": "kept", "speaker": "user",
            "text": "Said just now",
        });
        for (turns, owed) in [(vec![old.clone()], 0_i64), (vec![old, new], 1)] {
            let reply = call_test_model_tool(
                &fixture.tools,
                fixture.authz.clone(),
                owner,
                "core_record_utterance_batch",
                serde_json::json!({"turns": turns}),
            )
            .await?;
            assert_eq!(
                reply["results"][0],
                serde_json::json!({"erased": true}),
                "{reply}"
            );
            let catch_ups: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM proxiima_core.embedding_catch_ups WHERE owner_id = $1",
            )
            .bind(owner.into_inner())
            .fetch_one(&fixture.admin_pool)
            .await?;
            assert_eq!(catch_ups, owed, "{reply}");
        }
        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("a call of erased turns left its Owner's route rows alone");
}

/// The minimum route revision and retired spaces of `owner`.
async fn route_row(
    admin: &sqlx::PgPool,
    owner: OwnerId,
) -> Result<(Option<i64>, Vec<String>), sqlx::Error> {
    sqlx::query_as(
        "SELECT min_revision, retired_model_ids FROM proxiima_core.embedding_route_revisions
          WHERE owner_id = $1",
    )
    .bind(owner.into_inner())
    .fetch_one(admin)
    .await
}

/// An Owner at minimum revision 2 whose purge kept a claim in `route-a`,
/// retired. A unit forgets a memory, then derives from it through a route
/// at revision 3 that names `route-a` again: storage refuses the derive,
/// whose origin the unit forgot, after admitting its route. The unit then
/// commits the forget, and the refused derive left the minimum at 2 and
/// `route-a` retired.
#[tokio::test]
async fn a_refused_derive_in_a_committed_unit_moves_no_route_row() {
    use proxiima_core::embedding::{EmbeddingDim, EmbeddingRoute};
    let split_db = clone_split_core_db("proxiima_core_route_floor_refused_derive")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = Arc::clone(fixture.built.host().engine());
        let (route_a, route_b) = (
            RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768),
            RecordingRouteEmbedding::new("route-b", EmbeddingDim::D768),
        );
        let owner = fixture.personal;
        fixture.router.set_route(
            owner,
            EmbeddingRoute::current(route_a.bound()).with_revision(1),
        );
        let source = fixture
            .remember("current", "the origin the unit forgets")
            .await?;
        let source_id = MemoryId::new(source.parse::<Uuid>()?);
        sqlx::query(
            "UPDATE proxiima_core.embedding_jobs
                SET status = 'processing', claimed_at = now(), claim_token = gen_random_uuid()
              WHERE entity_id = $1",
        )
        .bind(source_id.into_inner())
        .execute(&fixture.admin_pool)
        .await?;
        fixture.router.set_route(
            owner,
            EmbeddingRoute::current(route_b.bound()).with_revision(2),
        );
        engine
            .purge_embedding_spaces_at_revision(&owner, 2)
            .await?
            .done()
            .expect("the route is at the revision the test names");
        assert_eq!(
            route_row(&fixture.admin_pool, owner).await?,
            (Some(2), vec!["route-a".to_owned()])
        );

        fixture.router.set_route(
            owner,
            EmbeddingRoute::current(route_a.bound()).with_revision(3),
        );
        let mut unit = engine.unit_of_work(&fixture.authz).await?;
        unit.forget(owner, source_id).await?;
        unit.derive_memory(proxiima_core::DerivedMemory::abstraction(
            proxiima_core::MemoryTarget::Series(proxiima_core::SeriesHandle::new(Uuid::now_v7())),
            owner,
            "derived from a forgotten origin",
            proxiima_core::memory::payloads::AgentDerivationV1 {
                title: "derived from a forgotten origin".into(),
                body: "refused after its route was admitted".into(),
                tags: Vec::new(),
                idempotency_key: None,
                model_id: "refused-derive".into(),
                client_name: "refused-derive".into(),
                client_version: "1".into(),
            },
            [source_id],
            proxiima_core::DerivationIdentity::new(
                proxiima_core::OperatorId::new(Uuid::now_v7()),
                proxiima_core::InputContractId::new(Uuid::now_v7()),
            ),
        )?)
        .await
        .expect_err("the unit forgot the derive's origin");
        unit.commit().await?;

        let forgotten: bool = sqlx::query_scalar(
            "SELECT forgotten_at IS NOT NULL FROM proxiima_core.memory WHERE t = $1",
        )
        .bind(source_id.into_inner())
        .fetch_one(&fixture.admin_pool)
        .await?;
        assert!(forgotten, "the unit committed its forget");
        assert_eq!(
            route_row(&fixture.admin_pool, owner).await?,
            (Some(2), vec!["route-a".to_owned()]),
            "the refused derive raised no minimum and routed no retired space again"
        );
        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("refused derive route row test failed");
}

/// A router answers a revision the stored `bigint` cannot hold. A unit's
/// write through it is refused at its route's admission, before it writes
/// anything; the unit then writes through revision 1 and commits, and only
/// that write's memory and embedding job are stored.
#[tokio::test]
async fn an_unstorable_revision_writes_no_memory_in_a_committed_unit() {
    use proxiima_core::embedding::{EmbeddingDim, EmbeddingRoute};
    let split_db = clone_split_core_db("proxiima_core_route_floor_unstorable")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let engine = Arc::clone(fixture.built.host().engine());
        let client = RecordingRouteEmbedding::new("route-a", EmbeddingDim::D768);
        let owner = fixture.personal;
        let (refused_note, kept_note) = (unit_note("refused"), unit_note("kept"));

        fixture.router.set_route(
            owner,
            EmbeddingRoute::current(client.bound()).with_revision(u64::MAX),
        );
        let mut unit = engine.unit_of_work(&fixture.authz).await?;
        let refused = unit
            .ingest_fact(proxiima_core::FactWrite::new(
                owner,
                "unit-refused",
                &refused_note,
            ))
            .await
            .expect_err("the stored bigint cannot hold the revision");
        assert!(refused.to_string().contains("bigint range"), "{refused}");
        fixture.router.set_route(
            owner,
            EmbeddingRoute::current(client.bound()).with_revision(1),
        );
        let kept = unit
            .ingest_fact(proxiima_core::FactWrite::new(
                owner,
                "unit-kept",
                &kept_note,
            ))
            .await?;
        unit.commit().await?;

        let memories: Vec<Uuid> =
            sqlx::query_scalar("SELECT t FROM proxiima_core.memory WHERE owner_id = $1")
                .bind(owner.into_inner())
                .fetch_all(&fixture.admin_pool)
                .await?;
        assert_eq!(memories, vec![kept.memory_id.into_inner()]);
        let jobs: Vec<Uuid> = sqlx::query_scalar(
            "SELECT entity_id FROM proxiima_core.embedding_jobs WHERE owner_id = $1",
        )
        .bind(owner.into_inner())
        .fetch_all(&fixture.admin_pool)
        .await?;
        assert_eq!(jobs, vec![kept.memory_id.into_inner()]);
        assert_eq!(
            route_row(&fixture.admin_pool, owner).await?,
            (Some(1), Vec::new())
        );
        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("unstorable revision test failed");
}

#[derive(Debug, Clone, Copy)]
enum RoutedRefusal {
    Configuration(proxiima_core::embedding::EmbeddingConfigurationFault),
    Input {
        first: proxiima_core::embedding::EmbeddingInputRefusal,
        later: proxiima_core::embedding::EmbeddingInputRefusal,
    },
}

#[derive(Debug)]
struct RefusingRouteEmbedding {
    refusal: RoutedRefusal,
    lengths: std::sync::Mutex<Vec<usize>>,
}

impl RefusingRouteEmbedding {
    fn new(refusal: RoutedRefusal) -> Arc<Self> {
        Arc::new(Self {
            refusal,
            lengths: std::sync::Mutex::default(),
        })
    }

    fn lengths(&self) -> Vec<usize> {
        self.lengths.lock().expect("refusal recorder lock").clone()
    }

    fn bound(self: &Arc<Self>) -> proxiima_core::embedding::BoundEmbeddingClient {
        proxiima_core::embedding::BoundEmbeddingClient::bind(self.clone()).expect("lane width")
    }
}

#[async_trait::async_trait]
impl proxiima_core::embedding::EmbeddingClient for RefusingRouteEmbedding {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, proxiima_core::embedding::LlmError> {
        use proxiima_core::embedding::LlmError;
        let mut lengths = self.lengths.lock().expect("refusal recorder lock");
        let first_call = lengths.is_empty();
        lengths.push(text.len());
        Err(match self.refusal {
            RoutedRefusal::Configuration(fault) => LlmError::Configuration(fault),
            RoutedRefusal::Input { first, later } => {
                LlmError::InputRefused(if first_call { first } else { later })
            }
        })
    }

    fn model_id(&self) -> &'static str {
        "route-failure"
    }

    fn dim(&self) -> usize {
        proxiima_core::embedding::EmbeddingDim::D1024.width()
    }
}

async fn shared_configuration_fault_case(
    fixture: &TwoOwnerFixture,
    fault: proxiima_core::embedding::EmbeddingConfigurationFault,
) -> Result<(), Box<dyn std::error::Error>> {
    use proxiima_core::embedding::EmbeddingDim;
    let engine = fixture.built.host().engine();
    let refused = RefusingRouteEmbedding::new(RoutedRefusal::Configuration(fault));
    for owner in [fixture.personal, fixture.shared] {
        fixture.router.set_owner(owner, Some(refused.bound()));
    }
    let personal = fixture
        .remember("current", "needle configuration one")
        .await?;
    let another = fixture
        .remember("current", "needle configuration two")
        .await?;
    let shared = fixture
        .remember(&fixture.shared_space, "needle configuration shared")
        .await?;
    assert!(
        refused.lengths().is_empty(),
        "admission must not call the client"
    );
    let first = engine.drain_embedding_jobs(10).await?;
    assert_eq!(first.failed, 0, "configuration faults keep jobs retryable");
    assert_eq!(first.configuration_faults, vec![fault]);
    assert_eq!(engine.embedding_configuration_faults(), vec![fault]);
    assert_eq!(
        refused.lengths().len(),
        1,
        "already-claimed owners share one pause"
    );
    for handle in [&personal, &another, &shared] {
        assert_eq!(fixture.job_statuses(handle).await?, ["pending"]);
        assert_eq!(fixture.stored_space(handle).await?, None);
    }
    let (left, right) = tokio::join!(
        engine.drain_embedding_jobs(10),
        engine.drain_embedding_jobs(10)
    );
    for paused in [left?, right?] {
        assert_eq!(paused.processed, 0);
        assert_eq!(paused.configuration_faults, vec![fault]);
    }
    assert_eq!(refused.lengths().len(), 1, "paused drains must not probe");

    // Rebinding one Owner resumes that identical space without clearing the
    // fault still used by the other Owner.
    let healthy = RecordingRouteEmbedding::new("route-failure", EmbeddingDim::D1024);
    fixture
        .router
        .set_owner(fixture.personal, Some(healthy.bound()));
    let resumed = engine.drain_embedding_jobs(10).await?;
    assert_eq!((resumed.processed, resumed.failed), (2, 0));
    assert_eq!(resumed.configuration_faults, vec![fault]);
    assert_eq!(healthy.texts().len(), 2);
    assert_eq!(fixture.job_statuses(&shared).await?, ["pending"]);
    assert_eq!(engine.embedding_configuration_faults(), vec![fault]);
    fixture
        .router
        .set_owner(fixture.shared, Some(healthy.bound()));
    let resumed = engine.drain_embedding_jobs(10).await?;
    assert_eq!((resumed.processed, resumed.failed), (1, 0));
    assert!(resumed.configuration_faults.is_empty());
    assert!(engine.embedding_configuration_faults().is_empty());
    for handle in [&personal, &another, &shared] {
        assert!(fixture.job_statuses(handle).await?.is_empty());
        assert_eq!(
            fixture.stored_space(handle).await?,
            Some(("route-failure".to_owned(), 1024))
        );
    }

    // A still-live original Arc carries its pause if the host selects it again.
    fixture
        .router
        .set_owner(fixture.personal, Some(refused.bound()));
    let returned = fixture
        .remember("current", "needle old client returned")
        .await?;
    let paused = engine.drain_embedding_jobs(1).await?;
    assert_eq!(paused.processed, 0);
    assert_eq!(paused.configuration_faults, vec![fault]);
    assert_eq!(refused.lengths().len(), 1);
    assert_eq!(fixture.job_statuses(&returned).await?, ["pending"]);
    fixture
        .router
        .set_owner(fixture.personal, Some(healthy.bound()));
    let resumed = engine.drain_embedding_jobs(1).await?;
    assert_eq!((resumed.processed, resumed.failed), (1, 0));
    assert!(engine.embedding_configuration_faults().is_empty());
    Ok(())
}

#[tokio::test]
async fn configuration_faults_pause_shared_clients_until_their_bindings_change() {
    use proxiima_core::embedding::EmbeddingConfigurationFault;
    let split_db = clone_split_core_db("proxiima_core_route_configuration")
        .await
        .expect("PG required for tests");
    let fixture = TwoOwnerFixture::boot(split_db.name())
        .await
        .expect("routing fixture");
    for fault in [
        EmbeddingConfigurationFault::BadRequest,
        EmbeddingConfigurationFault::Unauthorized,
        EmbeddingConfigurationFault::Forbidden,
        EmbeddingConfigurationFault::NotFound,
    ] {
        shared_configuration_fault_case(&fixture, fault)
            .await
            .expect("shared client configuration case");
    }
    fixture.shutdown().await;
}

#[tokio::test]
async fn paused_jobs_allow_limit_one_progress_in_other_owner_and_next_spaces() {
    use proxiima_core::embedding::{EmbeddingConfigurationFault, EmbeddingDim, EmbeddingRoute};
    let split_db = clone_split_core_db("proxiima_core_route_paused_progress")
        .await
        .expect("PG required for tests");
    let fixture = TwoOwnerFixture::boot(split_db.name())
        .await
        .expect("routing fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let engine = fixture.built.host().engine();
        let fault = EmbeddingConfigurationFault::Forbidden;
        let refused = RefusingRouteEmbedding::new(RoutedRefusal::Configuration(fault));
        fixture
            .router
            .set_owner(fixture.personal, Some(refused.bound()));
        let oldest = fixture
            .remember("current", "needle oldest paused job")
            .await?;
        let paused = engine.drain_embedding_jobs(1).await?;
        assert_eq!(paused.configuration_faults, vec![fault]);
        assert_eq!(fixture.job_statuses(&oldest).await?, ["pending"]);

        let healthy = RecordingRouteEmbedding::new("route-next", EmbeddingDim::D768);
        fixture.router.set_route(
            fixture.personal,
            EmbeddingRoute::moving(Some(refused.bound()), healthy.bound())?,
        );
        fixture
            .router
            .set_owner(fixture.shared, Some(healthy.bound()));
        let moving = fixture
            .remember("current", "needle healthy next space")
            .await?;
        let shared = fixture
            .remember(&fixture.shared_space, "needle later healthy owner")
            .await?;
        for _ in 0..2 {
            let drained = engine.drain_embedding_jobs(1).await?;
            assert_eq!((drained.processed, drained.failed), (1, 0));
            assert_eq!(drained.configuration_faults, vec![fault]);
        }
        assert_eq!(healthy.texts().len(), 2);
        assert_eq!(refused.lengths().len(), 1);
        assert_eq!(
            fixture.embedding_rows(&moving).await?,
            (
                vec![("route-next".to_owned(), 768)],
                vec![("route-failure".to_owned(), 1024)]
            )
        );
        assert_eq!(
            fixture.stored_space(&shared).await?,
            Some(("route-next".to_owned(), 768))
        );
        for handle in [&oldest, &moving] {
            assert_eq!(fixture.job_statuses(handle).await?, ["pending"]);
        }
        assert_eq!(engine.embedding_configuration_faults(), vec![fault]);
        let replacement = RecordingRouteEmbedding::new("route-failure", EmbeddingDim::D1024);
        fixture
            .router
            .set_owner(fixture.personal, Some(replacement.bound()));
        let resumed = engine.drain_embedding_jobs(10).await?;
        assert_eq!((resumed.processed, resumed.failed), (2, 0));
        assert!(resumed.configuration_faults.is_empty());
        assert!(engine.embedding_configuration_faults().is_empty());
        Ok(())
    }
    .await;
    fixture.shutdown().await;
    result.expect("paused queue progress");
}

async fn terminal_input_refusal_case(
    fixture: &TwoOwnerFixture,
    later: proxiima_core::embedding::EmbeddingInputRefusal,
) -> Result<(), Box<dyn std::error::Error>> {
    use proxiima_core::embedding::{EmbeddingInputRefusal, MIN_EMBED_INPUT_CAP_CHARS};
    let refused = RefusingRouteEmbedding::new(RoutedRefusal::Input {
        first: EmbeddingInputRefusal::PayloadTooLarge,
        later,
    });
    fixture
        .router
        .set_owner(fixture.personal, Some(refused.bound()));
    let handle = fixture
        .remember("current", &"x".repeat(2 * MIN_EMBED_INPUT_CAP_CHARS))
        .await?;
    let engine = fixture.built.host().engine();
    let drained = engine.drain_embedding_jobs(1).await?;
    assert_eq!(drained.failed, 1);
    assert!(drained.configuration_faults.is_empty());
    let jobs = fixture.jobs(&handle).await?;
    assert_eq!(jobs.len(), 1);
    let (status, last_error) = &jobs[0];
    assert_eq!(status, "failed_permanent");
    assert!(
        last_error.as_deref().is_some_and(
            |error| error.contains(&format!("HTTP {}", later.status().expect("HTTP refusal")))
        ),
        "terminal job must record its final refusal: {last_error:?}"
    );
    let lengths = refused.lengths();
    assert!(
        lengths.len() > 2,
        "long input must pass through chunk isolation: {lengths:?}"
    );
    assert!(
        lengths.last() < lengths.first(),
        "the final refusal belongs to a smaller segment: {lengths:?}"
    );
    assert_eq!(fixture.stored_space(&handle).await?, None);
    engine
        .reconcile_embeddings(
            proxiima_core::EmbeddingReconcileScope::MissingOnly,
            Some(100),
        )
        .await?;
    assert_eq!(fixture.job_statuses(&handle).await?, ["failed_permanent"]);
    let calls = refused.lengths().len();
    let drained = engine.drain_embedding_jobs(1).await?;
    assert_eq!(drained.processed, 0);
    assert_eq!(
        refused.lengths().len(),
        calls,
        "terminal input must not be retried"
    );
    Ok(())
}

#[tokio::test]
async fn terminal_jobs_record_the_final_typed_input_refusal() {
    use proxiima_core::embedding::EmbeddingInputRefusal;
    let split_db = clone_split_core_db("proxiima_core_route_input_status")
        .await
        .expect("PG required for tests");
    let fixture = TwoOwnerFixture::boot(split_db.name())
        .await
        .expect("routing fixture");
    for later in [
        EmbeddingInputRefusal::PayloadTooLarge,
        EmbeddingInputRefusal::UnprocessableContent,
    ] {
        terminal_input_refusal_case(&fixture, later)
            .await
            .expect("terminal input status");
    }
    fixture.shutdown().await;
}

#[derive(Debug, Clone, Copy)]
enum RetryFailure {
    Http(u16),
    Network,
    Timeout,
}

impl RetryFailure {
    fn error(self) -> proxiima_core::embedding::LlmError {
        use proxiima_core::embedding::LlmError;
        match self {
            Self::Http(status) => LlmError::Retryable {
                status: Some(status),
                retry_after: None,
                message: format!("HTTP {status} temporary failure"),
            },
            Self::Network => LlmError::retryable("network unavailable"),
            Self::Timeout => LlmError::retryable("request timed out"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum RetryStage {
    Batch,
    IsolatedItem,
    LaterChunk,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RetryCalls {
    batches: Vec<Vec<usize>>,
    singles: Vec<usize>,
    accepted_singles: usize,
}

#[derive(Debug)]
struct RetryRouteEmbedding {
    stage: RetryStage,
    failure: RetryFailure,
    calls: std::sync::Mutex<RetryCalls>,
}

impl RetryRouteEmbedding {
    fn new(stage: RetryStage, failure: RetryFailure) -> Arc<Self> {
        Arc::new(Self {
            stage,
            failure,
            calls: std::sync::Mutex::default(),
        })
    }

    fn calls(&self) -> RetryCalls {
        self.calls.lock().expect("retry recorder lock").clone()
    }

    fn bound(self: &Arc<Self>) -> proxiima_core::embedding::BoundEmbeddingClient {
        proxiima_core::embedding::BoundEmbeddingClient::bind(self.clone()).expect("lane width")
    }

    fn assert_failed_attempt(&self) {
        use proxiima_core::embedding::CHUNKED_EMBED_MIN_BYTES;
        let calls = self.calls();
        assert_eq!(calls.batches.len(), 1, "one actual batch: {calls:?}");
        match self.stage {
            RetryStage::Batch => {
                assert_eq!(calls.batches[0].len(), 2);
                assert!(
                    calls.singles.is_empty(),
                    "a transient batch must never probe or isolate: {calls:?}"
                );
                assert_eq!(calls.accepted_singles, 0);
            }
            RetryStage::IsolatedItem => {
                assert_eq!(calls.batches[0].len(), 2);
                assert_eq!(
                    calls.singles,
                    [calls.batches[0][0]],
                    "only the first full item is tried; no probe/split: {calls:?}"
                );
                assert_eq!(calls.accepted_singles, 0);
            }
            RetryStage::LaterChunk => {
                assert_eq!(calls.batches[0].len(), 1);
                assert_eq!(
                    calls.singles.len(),
                    2,
                    "no full-text replay or probe: {calls:?}"
                );
                let full = calls.batches[0][0];
                assert_eq!(
                    calls.singles.iter().sum::<usize>(),
                    full,
                    "two halves cover the entire input"
                );
                assert!(
                    calls
                        .singles
                        .iter()
                        .all(|length| *length >= CHUNKED_EMBED_MIN_BYTES && *length < full)
                );
                assert_eq!(
                    calls.accepted_singles, 1,
                    "a chunk succeeded before the transient failure"
                );
            }
        }
    }
}

#[async_trait::async_trait]
impl proxiima_core::embedding::EmbeddingClient for RetryRouteEmbedding {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, proxiima_core::embedding::LlmError> {
        let mut calls = self.calls.lock().expect("retry recorder lock");
        calls.singles.push(text.len());
        let accepted = text == "ok"
            || matches!(self.stage, RetryStage::LaterChunk) && calls.singles.len() == 1;
        if accepted {
            calls.accepted_singles += 1;
            let mut vector = vec![0.0; proxiima_core::embedding::EmbeddingDim::D1024.width()];
            vector[0] = 1.0;
            return Ok(vector);
        }
        Err(self.failure.error())
    }

    async fn embed_many(
        &self,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, proxiima_core::embedding::LlmError> {
        use proxiima_core::embedding::{EmbeddingInputRefusal, LlmError};
        self.calls
            .lock()
            .expect("retry recorder lock")
            .batches
            .push(texts.iter().map(String::len).collect());
        Err(match self.stage {
            RetryStage::Batch => self.failure.error(),
            RetryStage::IsolatedItem | RetryStage::LaterChunk => {
                LlmError::InputRefused(EmbeddingInputRefusal::PayloadTooLarge)
            }
        })
    }

    fn batches_requests(&self) -> bool {
        true
    }

    fn model_id(&self) -> &'static str {
        "route-retry"
    }
    fn dim(&self) -> usize {
        proxiima_core::embedding::EmbeddingDim::D1024.width()
    }
}

async fn remember_retry_case(
    fixture: &TwoOwnerFixture,
    stage: RetryStage,
    failure: RetryFailure,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let marker = format!("needle retry {stage:?} {failure:?}");
    match stage {
        RetryStage::Batch | RetryStage::IsolatedItem => Ok(vec![
            fixture
                .remember("current", &format!("{marker} first"))
                .await?,
            fixture
                .remember("current", &format!("{marker} second"))
                .await?,
        ]),
        RetryStage::LaterChunk => {
            let mut body = "x".repeat(2 * proxiima_core::embedding::MIN_EMBED_INPUT_CAP_CHARS);
            body.replace_range(..marker.len(), &marker);
            Ok(vec![fixture.remember("current", &body).await?])
        }
    }
}

async fn assert_retry_jobs_pending(
    fixture: &TwoOwnerFixture,
    handles: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    for handle in handles {
        let jobs = fixture.jobs(handle).await?;
        assert_eq!(jobs.len(), 1, "one retained job for {handle}");
        assert_eq!(
            jobs[0].0, "pending",
            "transient failure keeps {handle} pending"
        );
        assert_eq!(
            fixture.stored_space(handle).await?,
            None,
            "no partial chunk or embedding head for {handle}"
        );
    }
    Ok(())
}

async fn retryable_job_case(
    fixture: &TwoOwnerFixture,
    stage: RetryStage,
    failure: RetryFailure,
) -> Result<(), Box<dyn std::error::Error>> {
    use proxiima_core::embedding::EmbeddingDim;
    let client = RetryRouteEmbedding::new(stage, failure);
    for owner in [fixture.personal, fixture.shared] {
        fixture.router.set_owner(owner, Some(client.bound()));
    }
    let handles = remember_retry_case(fixture, stage, failure).await?;
    assert_eq!(
        client.calls(),
        RetryCalls::default(),
        "admission never calls the provider"
    );
    let engine = fixture.built.host().engine();
    let first = engine.drain_embedding_jobs(10).await?;
    assert_eq!(
        (first.processed, first.failed),
        (0, 0),
        "{stage:?}/{failure:?}: first drain {first:?}; provider calls {:?}",
        client.calls()
    );
    assert!(first.configuration_faults.is_empty());
    client.assert_failed_attempt();
    assert_retry_jobs_pending(fixture, &handles).await?;

    let before = client.calls();
    let blocked = engine.drain_embedding_jobs(10).await?;
    assert_eq!((blocked.processed, blocked.failed), (0, 0));
    assert!(blocked.configuration_faults.is_empty());
    assert_eq!(
        client.calls(),
        before,
        "shared backoff makes no provider calls or probes"
    );
    assert_retry_jobs_pending(fixture, &handles).await?;

    let healthy = RecordingRouteEmbedding::new("route-retry", EmbeddingDim::D1024);
    for owner in [fixture.personal, fixture.shared] {
        fixture.router.set_owner(owner, Some(healthy.bound()));
    }
    let recovered = engine.drain_embedding_jobs(10).await?;
    assert_eq!((recovered.processed, recovered.failed), (handles.len(), 0));
    assert!(recovered.configuration_faults.is_empty());
    assert_eq!(healthy.texts().len(), handles.len());
    assert_eq!(
        client.calls(),
        before,
        "recovery uses a new original client"
    );
    for handle in handles {
        assert!(
            fixture.jobs(&handle).await?.is_empty(),
            "all retained work is drained before the next case"
        );
        assert_eq!(
            fixture.stored_space(&handle).await?,
            Some(("route-retry".to_owned(), 1024))
        );
    }
    Ok(())
}

/// Retry timing is covered with injected time in core. This test keeps its
/// own retry interval long while real PG proves durable retention and rebind.
/// One fixture covers all 24 cases and drains each before admitting the next.
#[tokio::test]
async fn retryable_failures_retain_jobs_without_partial_embeddings() {
    use proxiima_core::embedding::EmbeddingRuntimePolicy;
    let split_db = clone_split_core_db("proxiima_core_route_retry_retention")
        .await
        .expect("PG required for tests");
    let default = EmbeddingRuntimePolicy::default();
    let policy = EmbeddingRuntimePolicy::new(
        default.request_timeout(),
        default.batch_size(),
        std::time::Duration::from_hours(1),
        default.stale_claim_timeout(),
    )
    .expect("valid isolated retry policy");
    let fixture = TwoOwnerFixture::boot_with_policy(split_db.name(), policy)
        .await
        .expect("routing fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        for stage in [
            RetryStage::Batch,
            RetryStage::IsolatedItem,
            RetryStage::LaterChunk,
        ] {
            for failure in [
                RetryFailure::Http(408),
                RetryFailure::Http(429),
                RetryFailure::Http(500),
                RetryFailure::Http(502),
                RetryFailure::Http(503),
                RetryFailure::Http(504),
                RetryFailure::Network,
                RetryFailure::Timeout,
            ] {
                retryable_job_case(&fixture, stage, failure)
                    .await
                    .map_err(|error| format!("{stage:?}/{failure:?}: {error}"))?;
            }
        }
        Ok(())
    }
    .await;
    fixture.shutdown().await;
    result.expect("retryable durable retention table");
}

#[derive(Debug, Default)]
struct RecoveringRetryEmbedding {
    first_batch: std::sync::OnceLock<tokio::time::Instant>,
    batches: std::sync::atomic::AtomicUsize,
    singles: std::sync::atomic::AtomicUsize,
}

impl RecoveringRetryEmbedding {
    fn bound(self: &Arc<Self>) -> proxiima_core::embedding::BoundEmbeddingClient {
        proxiima_core::embedding::BoundEmbeddingClient::bind(self.clone()).expect("lane width")
    }

    fn calls(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering;
        (
            self.batches.load(Ordering::SeqCst),
            self.singles.load(Ordering::SeqCst),
        )
    }

    fn in_failure_window(&self, now: tokio::time::Instant) -> bool {
        self.first_batch.get().is_none_or(|start| {
            now.saturating_duration_since(*start) < std::time::Duration::from_secs(1)
        })
    }

    fn vector() -> Vec<f32> {
        vec![1.0; proxiima_core::embedding::EmbeddingDim::D1024.width()]
    }
}

#[async_trait::async_trait]
impl proxiima_core::embedding::EmbeddingClient for RecoveringRetryEmbedding {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, proxiima_core::embedding::LlmError> {
        self.singles
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if text == "ok" || !self.in_failure_window(tokio::time::Instant::now()) {
            return Ok(Self::vector());
        }
        Err(RetryFailure::Http(429).error())
    }

    async fn embed_many(
        &self,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, proxiima_core::embedding::LlmError> {
        self.batches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let now = tokio::time::Instant::now();
        self.first_batch.get_or_init(|| now);
        if self.in_failure_window(now) {
            return Err(RetryFailure::Http(429).error());
        }
        Ok(texts.iter().map(|_| Self::vector()).collect())
    }

    fn batches_requests(&self) -> bool {
        true
    }

    fn model_id(&self) -> &'static str {
        "route-retry"
    }
    fn dim(&self) -> usize {
        proxiima_core::embedding::EmbeddingDim::D1024.width()
    }
}

/// One second of real time is intentional: durable jobs complete after the
/// original client's busy window without rebinding or an acceptance-time call.
#[tokio::test]
async fn retryable_jobs_complete_after_the_same_clients_window_passes() {
    use proxiima_core::embedding::EmbeddingRuntimePolicy;
    let split_db = clone_split_core_db("proxiima_core_route_retry_expiry")
        .await
        .expect("PG required for tests");
    let default = EmbeddingRuntimePolicy::default();
    let policy = EmbeddingRuntimePolicy::new(
        default.request_timeout(),
        default.batch_size(),
        std::time::Duration::from_secs(1),
        default.stale_claim_timeout(),
    )
    .expect("valid minimum retry interval");
    let fixture = TwoOwnerFixture::boot_with_policy(split_db.name(), policy)
        .await
        .expect("routing fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let client = Arc::new(RecoveringRetryEmbedding::default());
        let original = client.bound();
        fixture
            .router
            .set_owner(fixture.personal, Some(original.clone()));
        let handles = [
            fixture
                .remember("current", "needle retry expiry first")
                .await?,
            fixture
                .remember("current", "needle retry expiry second")
                .await?,
        ];
        assert_eq!(client.calls(), (0, 0), "admission never calls the provider");
        assert!(
            client.first_batch.get().is_none(),
            "seeding does not start the failure window"
        );
        let engine = fixture.built.host().engine();
        let first = engine.drain_embedding_jobs(handles.len()).await?;
        assert_eq!((first.processed, first.failed), (0, 0));
        assert!(first.configuration_faults.is_empty());
        assert_eq!(client.calls(), (1, 0), "one batch, no probe or isolation");
        assert_retry_jobs_pending(&fixture, &handles).await?;

        tokio::time::timeout(RETRY_RECOVERY_PATIENCE, async {
            loop {
                let drained = engine.drain_embedding_jobs(handles.len()).await?;
                assert_eq!(drained.failed, 0);
                assert!(drained.configuration_faults.is_empty());
                if drained.processed > 0 {
                    assert_eq!(
                        drained.processed,
                        handles.len(),
                        "every retained job completes"
                    );
                    break;
                }
                assert_eq!(
                    client.calls(),
                    (1, 0),
                    "backed-off drains make no provider requests or probes"
                );
                tokio::task::yield_now().await;
            }
            Ok::<(), Box<dyn std::error::Error>>(())
        })
        .await??;
        // The failed batch deferred its jobs, and the drain sends a deferred
        // job alone (`EmbeddingJobClaim::deferred`).
        assert_eq!(
            client.calls(),
            (1, 2),
            "the same client embeds each deferred job once its window passes"
        );
        let route = engine.embedding_route(&fixture.personal).await?;
        assert!(
            route
                .current_client()
                .expect("current client")
                .same_client(&original)
        );
        for handle in handles {
            assert!(fixture.jobs(&handle).await?.is_empty());
            assert_eq!(
                fixture.stored_space(&handle).await?,
                Some(("route-retry".to_owned(), 1024))
            );
        }
        Ok(())
    }
    .await;
    fixture.shutdown().await;
    result.expect("same-original retry expiry completion");
}

/// Answers a batch only once `width` batches are at the provider together.
#[derive(Debug)]
struct ConcurrentBatchesEmbedding {
    together: tokio::sync::Barrier,
    /// The size of every batch the provider answered.
    batch_sizes: std::sync::Mutex<Vec<usize>>,
}

#[async_trait::async_trait]
impl proxiima_core::embedding::EmbeddingClient for ConcurrentBatchesEmbedding {
    async fn embed(&self, _text: &str) -> Result<Vec<f32>, proxiima_core::embedding::LlmError> {
        Ok(vec![
            1.0;
            proxiima_core::embedding::EmbeddingDim::D1024.width()
        ])
    }

    async fn embed_many(
        &self,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, proxiima_core::embedding::LlmError> {
        self.together.wait().await;
        self.batch_sizes
            .lock()
            .expect("batch sizes lock")
            .push(texts.len());
        Ok(texts
            .iter()
            .map(|_| vec![1.0; proxiima_core::embedding::EmbeddingDim::D1024.width()])
            .collect())
    }

    fn batches_requests(&self) -> bool {
        true
    }

    fn model_id(&self) -> &'static str {
        "concurrent-batches"
    }
    fn dim(&self) -> usize {
        proxiima_core::embedding::EmbeddingDim::D1024.width()
    }
}

/// With a drain concurrency of 2, one pass sends two batches at once: the
/// provider answers neither until both arrived, so a pass that sent them one
/// after another would never finish.
#[tokio::test]
async fn a_drain_pass_sends_its_concurrent_batches_at_once() {
    use proxiima_core::embedding::EmbeddingRuntimePolicy;
    let split_db = clone_split_core_db("proxiima_core_drain_concurrency")
        .await
        .expect("PG required for tests");
    let default = EmbeddingRuntimePolicy::default();
    let policy = EmbeddingRuntimePolicy::new(
        default.request_timeout(),
        1,
        default.worker_interval(),
        default.stale_claim_timeout(),
    )
    .and_then(|policy| policy.with_drain_concurrency(2))
    .expect("valid concurrent policy");
    let fixture = TwoOwnerFixture::boot_with_policy(split_db.name(), policy)
        .await
        .expect("routing fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let client = Arc::new(ConcurrentBatchesEmbedding {
            together: tokio::sync::Barrier::new(2),
            batch_sizes: std::sync::Mutex::default(),
        });
        fixture.router.set_owner(
            fixture.personal,
            Some(proxiima_core::embedding::BoundEmbeddingClient::bind(client).expect("lane width")),
        );
        let handles = [
            fixture
                .remember("current", "needle concurrent first")
                .await?,
            fixture
                .remember("current", "needle concurrent second")
                .await?,
        ];
        let engine = fixture.built.host().engine();
        let drained = tokio::time::timeout(
            RETRY_RECOVERY_PATIENCE,
            engine.drain_embedding_jobs(policy.drain_pass_size()),
        )
        .await
        .expect("both batches were at the provider together")?;
        assert_eq!((drained.processed, drained.failed), (2, 0));
        for handle in handles {
            assert!(fixture.jobs(&handle).await?.is_empty());
            assert_eq!(
                fixture.stored_space(&handle).await?,
                Some(("concurrent-batches".to_owned(), 1024))
            );
        }
        Ok(())
    }
    .await;
    fixture.shutdown().await;
    result.expect("concurrent drain pass");
}

/// One batch claimed from interleaved Owners sends its Owners' calls at once:
/// the provider answers neither until both arrived, so a drain that sent them
/// one after another, a call per Owner, would never finish.
#[tokio::test]
async fn a_batch_from_interleaved_owners_sends_its_owners_at_once() {
    use proxiima_core::embedding::EmbeddingRuntimePolicy;
    let split_db = clone_split_core_db("proxiima_core_drain_owner_groups")
        .await
        .expect("PG required for tests");
    let fixture =
        TwoOwnerFixture::boot_with_policy(split_db.name(), EmbeddingRuntimePolicy::default())
            .await
            .expect("routing fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let provider = Arc::new(ConcurrentBatchesEmbedding {
            together: tokio::sync::Barrier::new(2),
            batch_sizes: std::sync::Mutex::default(),
        });
        let client = proxiima_core::embedding::BoundEmbeddingClient::bind(provider.clone())
            .expect("lane width");
        for owner in [fixture.personal, fixture.shared] {
            fixture.router.set_owner(owner, Some(client.clone()));
        }
        // Queue order alternates the two Owners, so the one batch holds a
        // group of two per Owner.
        let mut handles = Vec::new();
        for round in 0..2 {
            for space in ["current", fixture.shared_space.as_str()] {
                handles.push(
                    fixture
                        .remember(space, &format!("needle interleaved {round}"))
                        .await?,
                );
            }
        }
        let engine = fixture.built.host().engine();
        let drained = tokio::time::timeout(
            RETRY_RECOVERY_PATIENCE,
            engine.drain_embedding_jobs(EmbeddingRuntimePolicy::default().drain_pass_size()),
        )
        .await
        .expect("both owners were at the provider together")?;
        assert_eq!((drained.processed, drained.failed), (4, 0));
        assert_eq!(
            *provider.batch_sizes.lock().expect("batch sizes lock"),
            [2, 2],
            "one call per Owner, each carrying that Owner's two texts"
        );
        for handle in handles {
            assert!(fixture.jobs(&handle).await?.is_empty());
        }
        Ok(())
    }
    .await;
    fixture.shutdown().await;
    result.expect("owner groups drain");
}

/// A store whose vectors live in a host index reached over the network form:
/// the drain puts each memory's vectors there and keeps none locally, a
/// semantic search narrows through the index, a transfer moves the entry's
/// owner and a forget deletes it, each paid on the next drain pass.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_store_keeps_its_vectors_in_a_host_index_over_the_wire() {
    use proxiima::vector_index_http::{VectorIndexClient, VectorIndexToken, vector_index_router};
    use proxiima_core::embedding::EmbeddingDim;
    let split_db = clone_split_core_db_host_index("proxiima_core_remote_index")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let index = Arc::new(InMemoryVectorIndex::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let token = VectorIndexToken::new("0123456789abcdef0123456789abcdef".into())?;
        let router = vector_index_router(
            std::collections::BTreeMap::from([(0, index.clone() as Arc<dyn VectorIndex>)]),
            &token,
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let client =
            VectorIndexClient::new(&base, 0, &proxiima_core::PlaintextHosts::none(), token)?;
        let fixture = TwoOwnerFixture::boot_with(
            &db_name,
            proxiima_core::EmbeddingRuntimePolicy::default(),
            Some(Arc::new(client)),
        )
        .await?;
        let engine = &fixture.built.host().engine();
        let embedding = RecordingRouteEmbedding::new("route-remote", EmbeddingDim::D768);
        for owner in [fixture.personal, fixture.shared] {
            fixture.router.set_owner(owner, Some(embedding.bound()));
        }
        let kept = fixture.remember("current", "needle that stays").await?;
        let moved = fixture
            .remember("current", "needle that changes hands")
            .await?;
        let drained = engine.drain_embedding_jobs(10).await?;
        assert_eq!((drained.processed, drained.failed), (2, 0));
        for handle in [&kept, &moved] {
            assert_eq!(
                fixture.embedding_rows(handle).await?,
                (vec![], vec![]),
                "{handle}: no local vector and no job left"
            );
        }
        let owners = |entries: Vec<VectorEntry>| -> Vec<(String, OwnerId)> {
            let mut owners: Vec<_> = entries
                .into_iter()
                .map(|entry| (entry.key.entity_id.to_string(), entry.owner))
                .collect();
            owners.sort();
            owners
        };
        let mut expected = vec![
            (kept.clone(), fixture.personal),
            (moved.clone(), fixture.personal),
        ];
        expected.sort();
        assert_eq!(owners(index.entries(None, 10).await?.entries), expected);
        let extension: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'vector')",
        )
        .fetch_one(&fixture.admin_pool)
        .await?;
        assert!(!extension, "the store's database has no vector extension");
        for mode in ["semantic", "lexical", "hybrid"] {
            let found = returned_handles(&fixture.search(mode, 10, None).await?);
            assert_eq!(found.len(), 2, "{mode}: {found:?}");
        }

        let entity = proxiima_core::EntityId::Memory(MemoryId::new(moved.parse::<Uuid>()?));
        engine
            .transfer_to_owner(&fixture.authz, entity, fixture.shared)
            .await?;
        engine
            .forget_memory(
                &fixture.authz,
                fixture.personal,
                MemoryId::new(kept.parse::<Uuid>()?),
            )
            .await?;
        engine.drain_embedding_jobs(10).await?;
        assert_eq!(
            owners(index.entries(None, 10).await?.entries),
            vec![(moved.clone(), fixture.shared)],
            "the forgotten entry goes and the transferred one follows its owner"
        );
        assert_eq!(
            returned_handles(&fixture.search("semantic", 10, None).await?),
            vec![moved],
        );
        let owed: i64 = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.vector_index_debt")
            .fetch_one(&fixture.admin_pool)
            .await?;
        assert_eq!(owed, 0);
        fixture.shutdown().await;
        server.abort();
        Ok(())
    }
    .await;
    result.expect("remote index test failed");
}

/// A host index that counts its searches and, once armed, answers a search
/// only after another search has also reached it: the statements of a search
/// over two models must be reading at the same time. Sequential statements
/// leave the first waiting until it gives up, and the semantic search fails.
#[derive(Debug)]
struct RendezvousIndex {
    inner: Arc<InMemoryVectorIndex>,
    armed: Arc<std::sync::atomic::AtomicBool>,
    meeting: Arc<tokio::sync::Barrier>,
    searches: std::sync::atomic::AtomicUsize,
}

impl RendezvousIndex {
    fn new(armed: Arc<std::sync::atomic::AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(InMemoryVectorIndex::default()),
            armed,
            meeting: Arc::new(tokio::sync::Barrier::new(2)),
            searches: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn searches(&self) -> usize {
        self.searches.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl VectorIndex for RendezvousIndex {
    async fn put_batch(
        &self,
        entries: &[proxiima_core::storage_ports::VectorPut<'_>],
    ) -> Result<(), proxiima_core::storage_ports::VectorPutBatchError> {
        self.inner.put_batch(entries).await
    }

    async fn delete(
        &self,
        keys: &[proxiima_core::storage_ports::VectorKey],
        fence: i64,
    ) -> Result<(), proxiima_core::StorageError> {
        self.inner.delete(keys, fence).await
    }

    async fn set_owner(
        &self,
        targets: &[proxiima_core::storage_ports::VectorMetadataTarget],
        owner: OwnerId,
        revision: i64,
    ) -> Result<(), proxiima_core::StorageError> {
        self.inner.set_owner(targets, owner, revision).await
    }

    async fn set_head(
        &self,
        targets: &[proxiima_core::storage_ports::VectorMetadataTarget],
        is_head: bool,
        revision: i64,
    ) -> Result<(), proxiima_core::StorageError> {
        self.inner.set_head(targets, is_head, revision).await
    }

    async fn nearest(
        &self,
        filter: &proxiima_core::storage_ports::VectorCandidateFilter,
        query: &proxiima_core::SpaceVector,
        window: u32,
    ) -> Result<proxiima_core::storage_ports::VectorCandidatePage, proxiima_core::StorageError>
    {
        self.searches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::timeout(std::time::Duration::from_secs(5), self.meeting.wait())
                .await
                .map_err(|_| {
                    proxiima_core::StorageError::Internal("the other lane never arrived".to_owned())
                })?;
        }
        self.inner.nearest(filter, query, window).await
    }

    async fn entries(
        &self,
        after: Option<&proxiima_core::storage_ports::VectorKey>,
        limit: u32,
    ) -> Result<proxiima_core::storage_ports::VectorEntryPage, proxiima_core::StorageError> {
        self.inner.entries(after, limit).await
    }
}

/// A search over Owners on two models runs one statement per model, both at
/// once, so it takes the slower statement and not the sum of the two.
#[tokio::test]
async fn a_search_over_two_models_reads_them_at_once() {
    use proxiima_core::embedding::EmbeddingDim;
    let split_db = clone_split_core_db_host_index("proxiima_core_lane_concurrent")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let index = RendezvousIndex::new(armed.clone());
        let fixture = TwoOwnerFixture::boot_with(
            &db_name,
            proxiima_core::EmbeddingRuntimePolicy::default(),
            Some(index.clone()),
        )
        .await?;
        for (owner, model) in [
            (fixture.personal, "route-lanes-a"),
            (fixture.shared, "route-lanes-b"),
        ] {
            let embedding = RecordingRouteEmbedding::new(model, EmbeddingDim::D768);
            fixture.router.set_owner(owner, Some(embedding.bound()));
        }
        fixture.remember("current", "personal needle near").await?;
        fixture
            .remember(&fixture.shared_space, "shared needle near")
            .await?;
        let drained = fixture
            .built
            .host()
            .engine()
            .drain_embedding_jobs(10)
            .await?;
        assert_eq!((drained.processed, drained.failed), (2, 0));

        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let found = fixture.search("semantic", 10, None).await?;
        assert_eq!(found["memories"].as_array().expect("memories").len(), 2);
        assert_eq!(found["ranking"], "rank", "{found}");
        // The memories, and the turns apart: each lane met its peer.
        assert_eq!(index.searches(), 2 * 2, "one statement per model");

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("concurrent lane search test failed");
}

/// Owners on one space search in one statement: each page reads the index
/// once for both Owners, ranks by score across them, and pages through every
/// row exactly once. `Proxiima.Search.statementKeys`.
#[tokio::test]
async fn owners_on_one_space_search_in_one_statement() {
    use proxiima_core::embedding::EmbeddingDim;
    let split_db = clone_split_core_db_host_index("proxiima_core_one_statement")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let index = RendezvousIndex::new(Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let fixture = TwoOwnerFixture::boot_with(
            &db_name,
            proxiima_core::EmbeddingRuntimePolicy::default(),
            Some(index.clone()),
        )
        .await?;
        // One client per Owner, one space and one wording: one statement.
        for owner in [fixture.personal, fixture.shared] {
            let embedding = RecordingRouteEmbedding::new("route-one", EmbeddingDim::D768);
            fixture.router.set_owner(owner, Some(embedding.bound()));
        }
        let personal_far = fixture.remember("current", "personal needle far").await?;
        let shared_near = fixture
            .remember(&fixture.shared_space, "shared needle near")
            .await?;
        let personal_near = fixture.remember("current", "personal needle near").await?;
        let drained = fixture
            .built
            .host()
            .engine()
            .drain_embedding_jobs(10)
            .await?;
        assert_eq!((drained.processed, drained.failed), (3, 0));

        let whole = fixture.search("semantic", 10, None).await?;
        assert_eq!(whole["ranking"], "score", "{whole}");
        // The memories, and the turns apart.
        assert_eq!(index.searches(), 2, "one statement for both Owners");
        // Both near rows outrank the far one, whichever Owner holds them;
        // equal scores go to the later memory.
        let expected = vec![personal_near, shared_near, personal_far];
        assert_eq!(returned_handles(&whole), expected);
        let (visited, pages) = fixture.search_all_pages("semantic", 1).await?;
        assert_eq!(visited, expected, "one row per page, every row once");
        assert!(pages.iter().all(|page| page["ranking"] == "score"));
        // The first page alone asks for the turns too.
        assert_eq!(
            index.searches(),
            2 + 1 + pages.len(),
            "one statement per page"
        );

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("one-statement search test failed");
}

/// Reconciling one Owner queues its memories for both spaces of its moving
/// route and touches no other Owner: not its memories, and not a claim a
/// dead drainer left on its job in a space the reconcile fills.
#[tokio::test]
async fn reconcile_for_one_owner_queues_only_that_owner() {
    use proxiima_core::embedding::{EmbeddingDim, EmbeddingRoute};
    let split_db = clone_split_core_db("proxiima_core_reconcile_owner")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        // Written without a route, so neither memory has a job.
        let personal = fixture.remember("current", "personal needle").await?;
        let shared = fixture
            .remember(&fixture.shared_space, "shared needle")
            .await?;
        assert_eq!(fixture.embedding_rows(&personal).await?, (vec![], vec![]));
        let old = RecordingRouteEmbedding::new("route-old", EmbeddingDim::D768);
        let new = RecordingRouteEmbedding::new("route-new", EmbeddingDim::D1024);
        fixture.router.set_route(
            fixture.personal,
            EmbeddingRoute::moving(Some(old.bound()), new.bound())?,
        );
        fixture.router.set_owner(fixture.shared, Some(old.bound()));
        let shared_id = shared.parse::<Uuid>()?;
        let token = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO proxiima_core.embedding_jobs
                 (entity_id, model_id, dim, owner_id, status, claim_token, claimed_at)
             VALUES ($1, 'route-old', 768, $2, 'processing', $3, now() - interval '1 day')",
        )
        .bind(shared_id)
        .bind(fixture.shared.into_inner())
        .bind(token)
        .execute(&fixture.admin_pool)
        .await?;

        let outcome = fixture
            .built
            .host()
            .engine()
            .reconcile_embeddings_for_owner(
                &fixture.personal,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                None,
            )
            .await?;
        assert_eq!(outcome.enqueued, 2, "{outcome:?}");
        assert_eq!(
            fixture.embedding_rows(&personal).await?,
            (
                vec![],
                vec![
                    ("route-new".to_owned(), 1024),
                    ("route-old".to_owned(), 768)
                ]
            ),
            "current and next space"
        );
        assert_eq!(
            fixture.embedding_rows(&shared).await?,
            (vec![], vec![("route-old".to_owned(), 768)]),
            "another Owner is not reconciled"
        );
        let claim: (String, Option<Uuid>) = sqlx::query_as(
            "SELECT status::text, claim_token FROM proxiima_core.embedding_jobs
              WHERE entity_id = $1",
        )
        .bind(shared_id)
        .fetch_one(&fixture.admin_pool)
        .await?;
        assert_eq!(
            claim,
            ("processing".to_owned(), Some(token)),
            "another Owner's stale claim is not reclaimed"
        );

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("single-owner reconcile test failed");
}

/// Grouped multi-owner lexical search runs the substring fallback per
/// `(owner, schema)`: one Owner's ranked match for `eedle` must not suppress
/// another Owner's substring-only match for `needle` in the same schema, both
/// on a full page and across relevance and recency pagination.
#[tokio::test]
async fn grouped_lexical_search_preserves_substring_fallback_per_owner_across_pagination() {
    let split_db = clone_split_core_db("proxiima_core_grouped_substring")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let ranked = fixture.remember("current", "eedle exact token").await?;
        let substring = fixture
            .remember(&fixture.shared_space, "needle substring only")
            .await?;

        let query_page = |order: &str, limit: usize, cursor: Option<String>| {
            let mut body = serde_json::json!({
                "query": "eedle",
                "mode": "lexical",
                "order": order,
                "limit": limit,
                "spaces": ["current", &fixture.shared_space],
            });
            if let Some(cursor) = cursor {
                body["cursor"] = serde_json::Value::String(cursor);
            }
            call_test_model_tool(
                &fixture.tools,
                fixture.authz.clone(),
                fixture.personal,
                "core_search_memories",
                body,
            )
        };

        let whole = query_page("relevance", 10, None).await?;
        assert_eq!(whole["ranking"], "score", "{whole}");
        assert_eq!(
            returned_handles(&whole),
            vec![ranked.clone(), substring.clone()],
            "both the ranked Owner and the substring-only Owner are returned: {whole}"
        );

        for (order, expected) in [
            ("relevance", vec![ranked.clone(), substring.clone()]),
            ("recency", vec![substring.clone(), ranked.clone()]),
        ] {
            let mut cursor = None;
            let mut visited = Vec::new();
            loop {
                let page = query_page(order, 1, cursor).await?;
                visited.extend(returned_handles(&page));
                let has_more = page["has_more"].as_bool().unwrap_or(false);
                if !has_more {
                    break;
                }
                cursor = page["next_cursor"].as_str().map(str::to_owned);
                assert!(cursor.is_some(), "{order} page claimed has_more: {page}");
            }
            assert_eq!(visited, expected, "{order} pagination across both Owners");
        }

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("grouped lexical substring pagination test failed");
}

/// Saturating the shared ranked window with one Owner's newer ranked hits must
/// not hide another Owner's older ranked match and falsely trigger substring
/// fallback for that second Owner's newer substring-only note: small and large
/// pages must agree on the first result and keep the substring hit suppressed.
#[tokio::test]
async fn saturated_grouped_ranked_window_does_not_enable_substring_fallback() {
    let split_db = clone_split_core_db("proxiima_core_grouped_saturated")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        // Older ranked hit in shared owner.
        let shared_ranked = fixture
            .remember(&fixture.shared_space, "eedle shared older ranked")
            .await?;
        // 25 newer ranked hits in personal owner saturate the shared limit=1
        // overfetch window (20) without including `shared_ranked`.
        let mut newest_personal = String::new();
        for idx in 0..25 {
            newest_personal = fixture
                .remember("current", &format!("eedle personal ranked {idx}"))
                .await?;
        }
        // Newest note overall: substring-only match in shared owner. Must stay
        // suppressed because `shared` has a ranked hit in the same schema.
        let shared_substring = fixture
            .remember(&fixture.shared_space, "needle shared newest substring")
            .await?;

        let query_page = |order: &str, limit: usize| {
            call_test_model_tool(
                &fixture.tools,
                fixture.authz.clone(),
                fixture.personal,
                "core_search_memories",
                serde_json::json!({
                    "query": "eedle",
                    "mode": "lexical",
                    "order": order,
                    "limit": limit,
                    "spaces": ["current", &fixture.shared_space],
                }),
            )
        };

        let small_recency = query_page("recency", 1).await?;
        let large_recency = query_page("recency", 50).await?;
        let small_first = returned_handles(&small_recency);
        let large_all = returned_handles(&large_recency);
        assert_eq!(
            small_first,
            vec![newest_personal.clone()],
            "{small_recency}"
        );
        assert_eq!(large_all.first(), Some(&newest_personal), "{large_recency}");
        assert!(large_all.contains(&shared_ranked), "{large_recency}");
        assert!(
            !large_all.contains(&shared_substring),
            "substring hit must stay suppressed when shared owner has a ranked hit: {large_recency}"
        );

        let small_rel = query_page("relevance", 1).await?;
        let large_rel = query_page("relevance", 50).await?;
        assert_eq!(
            returned_handles(&small_rel).first(),
            returned_handles(&large_rel).first(),
            "small and large relevance pages must agree on the first result"
        );
        assert!(
            !returned_handles(&small_rel).contains(&shared_substring)
                && !returned_handles(&large_rel).contains(&shared_substring),
            "substring hit must stay suppressed under relevance too"
        );

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("saturated grouped ranked window test failed");
}

/// Recency pagination evaluates substring fallback eligibility against the
/// unpaged ranked result set: advancing the cursor past an Owner's ranked hit
/// must not turn on substring fallback for that Owner mid-search, so full
/// `limit=1` pagination matches a single large page verbatim.
#[tokio::test]
async fn recency_pagination_matches_full_page_without_enabling_substring_fallback_mid_search() {
    let split_db = clone_split_core_db("proxiima_core_recency_substring_stable")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        // Oldest to newest (recency order reverses this):
        // B ranked 2 (newest), A ranked, B ranked 1, A substring (oldest).
        let a_substring = fixture
            .remember("current", "needle personal oldest substring")
            .await?;
        let b_ranked_1 = fixture
            .remember(&fixture.shared_space, "eedle shared older ranked")
            .await?;
        let a_ranked = fixture
            .remember("current", "eedle personal middle ranked")
            .await?;
        let b_ranked_2 = fixture
            .remember(&fixture.shared_space, "eedle shared newest ranked")
            .await?;

        let query_page = |limit: usize, cursor: Option<String>| {
            let mut body = serde_json::json!({
                "query": "eedle",
                "mode": "lexical",
                "order": "recency",
                "limit": limit,
                "spaces": ["current", &fixture.shared_space],
            });
            if let Some(cursor) = cursor {
                body["cursor"] = serde_json::Value::String(cursor);
            }
            call_test_model_tool(
                &fixture.tools,
                fixture.authz.clone(),
                fixture.personal,
                "core_search_memories",
                body,
            )
        };

        let large = returned_handles(&query_page(10, None).await?);
        assert_eq!(
            large,
            vec![b_ranked_2, a_ranked, b_ranked_1],
            "single large page suppresses A's substring hit"
        );
        assert!(!large.contains(&a_substring));

        let mut cursor = None;
        let mut paged = Vec::new();
        loop {
            let page = query_page(1, cursor).await?;
            paged.extend(returned_handles(&page));
            if !page["has_more"].as_bool().unwrap_or(false) {
                break;
            }
            cursor = page["next_cursor"].as_str().map(str::to_owned);
            assert!(cursor.is_some(), "has_more page needs cursor: {page}");
        }
        assert_eq!(
            paged, large,
            "limit=1 recency pagination must match single large page without admitting A's substring hit"
        );

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("recency pagination substring stability test failed");
}

/// Grouped recency search with `min_score` must scan past a saturated window of
/// newer lower-scoring (rescue-only) rows from Owner A to find an older
/// floor-passing exact match from Owner B instead of returning empty with
/// `has_more: false`.
#[tokio::test]
async fn grouped_recency_min_score_scans_past_saturated_rescue_window() {
    let split_db = clone_split_core_db("proxiima_core_recency_min_score_scan")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        // Older exact match in Owner B (both query terms -> exact band >= 0.5).
        let exact_b = fixture
            .remember(&fixture.shared_space, "quartzite dolomite exact shared")
            .await?;
        // 22 newer rescue-only matches in Owner A (only one term -> rescue band < 0.5)
        // saturating the `limit=1` candidate window (20).
        for idx in 0..22 {
            let _ = fixture
                .remember("current", &format!("quartzite rescue filler {idx}"))
                .await?;
        }

        let page = call_test_model_tool(
            &fixture.tools,
            fixture.authz.clone(),
            fixture.personal,
            "core_search_memories",
            serde_json::json!({
                "query": "quartzite dolomite",
                "mode": "lexical",
                "order": "recency",
                "min_score": 0.5,
                "limit": 1,
                "spaces": ["current", &fixture.shared_space],
            }),
        )
        .await?;
        assert_eq!(
            returned_handles(&page),
            vec![exact_b],
            "older qualifying exact match from Owner B must not be hidden behind saturated rescue window: {page}"
        );

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("grouped recency min_score scan test failed");
}

/// With `order: "recency"` and `min_score: 0.0`, newer ranked hits in one
/// schema (`core/agent-note-v1`) filling an owner's scan window and hitting the
/// early recency cutoff must still probe ranked presence for other schemas so
/// an older ranked `Abstraction` suppresses a newer substring-only `Abstraction`.
#[tokio::test]
async fn recency_min_score_early_cutoff_still_suppresses_substring_in_other_schema() {
    let split_db = clone_split_core_db("proxiima_core_recency_cutoff_presence")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;
        let source = fixture.remember("current", "unrelated anchor fact").await?;
        // Older ranked hit in `core/agent-derivation-v1` (Abstraction).
        let older_abstraction_ranked = call_test_model_tool(
            &fixture.tools,
            fixture.authz.clone(),
            fixture.personal,
            "core_derive",
            serde_json::json!({
                "kind": "Abstraction",
                "title": "Older abstraction",
                "body": "eedle older ranked abstraction",
                "tags": [],
                "source_handles": [source],
                "model_id": "test-model",
                "idempotency_key": "recency-cutoff-older-ranked-abstraction"
            }),
        )
        .await?["handle"]
            .as_str()
            .expect("abstraction handle")
            .to_owned();

        // 25 newer ranked hits in `core/agent-note-v1` saturate the `limit=1`
        // per-owner scan window (20) and trigger the early recency cutoff
        // before scanning back to `older_abstraction_ranked`.
        let mut newest_note = String::new();
        for idx in 0..25 {
            newest_note = fixture
                .remember("current", &format!("eedle newer ranked note {idx}"))
                .await?;
        }

        // Newest record overall: substring-only Abstraction (`needle` contains
        // `eedle`, but is not a ranked lexical hit for `eedle`). Must stay
        // suppressed because `older_abstraction_ranked` exists in that schema.
        let newest_abstraction_substring = call_test_model_tool(
            &fixture.tools,
            fixture.authz.clone(),
            fixture.personal,
            "core_derive",
            serde_json::json!({
                "kind": "Abstraction",
                "title": "Newest substring abstraction",
                "body": "needle newest substring abstraction",
                "tags": [],
                "source_handles": [source],
                "model_id": "test-model",
                "idempotency_key": "recency-cutoff-newest-substring-abstraction"
            }),
        )
        .await?["handle"]
            .as_str()
            .expect("substring abstraction handle")
            .to_owned();

        let query_page = |limit: usize| {
            call_test_model_tool(
                &fixture.tools,
                fixture.authz.clone(),
                fixture.personal,
                "core_search_memories",
                serde_json::json!({
                    "query": "eedle",
                    "mode": "lexical",
                    "order": "recency",
                    "min_score": 0.0,
                    "limit": limit,
                    "spaces": ["current"],
                }),
            )
        };

        let small = query_page(1).await?;
        let large = query_page(50).await?;
        let small_handles = returned_handles(&small);
        let large_handles = returned_handles(&large);
        assert_eq!(
            small_handles,
            vec![newest_note.clone()],
            "small page must not return suppressed substring-only Abstraction: {small}"
        );
        assert_eq!(large_handles.first(), Some(&newest_note), "{large}");
        assert!(large_handles.contains(&older_abstraction_ranked), "{large}");
        assert!(
            !small_handles.contains(&newest_abstraction_substring)
                && !large_handles.contains(&newest_abstraction_substring),
            "substring-only Abstraction must stay suppressed on both small and large pages"
        );

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("recency min_score early cutoff presence test failed");
}

/// When an owner's newest exact matches fill the per-owner `overfetch_k` scan
/// cap (`1000`) with scores below `min_score` (still in the exact band, so
/// rescue pruning does not remove them), `core_search_memories` with
/// `order: "recency"` must report `has_more: true` with a resume cursor from
/// the last examined candidate instead of silently terminating, and page 2
/// must reach the older qualifying exact match.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn recency_min_score_below_floor_exact_matches_still_resumes_to_older_hit() {
    let split_db = clone_split_core_db("proxiima_core_recency_below_floor_exact")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fixture = TwoOwnerFixture::boot(&db_name).await?;

        // 1. Seed one older high-scoring exact match (term in both title weight A
        //    and body weight B) and one newer low-scoring exact match (term once
        //    in body only, still inside the exact band >= 0.50).
        let older_high = call_test_model_tool(
            &fixture.tools,
            fixture.authz.clone(),
            fixture.personal,
            "core_remember",
            serde_json::json!({
                "space": "current",
                "title": "quartz quartz quartz",
                "body": "quartz quartz quartz",
                "tags": [],
            }),
        )
        .await?["handle"]
            .as_str()
            .expect("high handle")
            .to_owned();

        let sample_low = call_test_model_tool(
            &fixture.tools,
            fixture.authz.clone(),
            fixture.personal,
            "core_remember",
            serde_json::json!({
                "space": "current",
                "title": "unrelated filler heading",
                "body": "quartz alpha beta gamma delta epsilon zeta eta theta iota kappa lambda",
                "tags": [],
            }),
        )
        .await?["handle"]
            .as_str()
            .expect("low handle")
            .to_owned();

        // Measure the exact SQL-rendered scores of both exact matches so the
        // floor sits strictly between them (above rescue band ceiling 0.45).
        let probe = call_test_model_tool(
            &fixture.tools,
            fixture.authz.clone(),
            fixture.personal,
            "core_search_memories",
            serde_json::json!({
                "query": "quartz",
                "mode": "lexical",
                "order": "recency",
                "limit": 10,
                "spaces": ["current"],
            }),
        )
        .await?;
        let probe_rows = probe["memories"].as_array().expect("probe memories");
        let score_of = |handle: &str| -> f64 {
            probe_rows
                .iter()
                .find(|row| row["memory"].as_str() == Some(handle))
                .expect("seeded row present")["score"]
                .as_f64()
                .expect("numeric score")
        };
        let high_score = score_of(&older_high);
        let low_score = score_of(&sample_low);
        assert!(
            low_score >= 0.50 && high_score > low_score,
            "expected two distinct exact-band scores, got low={low_score} high={high_score}"
        );
        let min_score = f64::midpoint(low_score, high_score);

        // 2. Seed 1,005 newer below-floor exact matches in one transaction so
        //    page 1 exhausts the 1,000-row per-owner overfetch cap without
        //    reaching `older_high`.
        let mut unit = fixture
            .built
            .host()
            .engine()
            .unit_of_work(&fixture.authz)
            .await?;
        for idx in 0..1_005_u32 {
            let note = proxiima_core::AgentNoteV1 {
                note_id: uuid::Uuid::now_v7(),
                title: format!("unrelated filler heading {idx}"),
                body: "quartz alpha beta gamma delta epsilon zeta eta theta iota kappa lambda"
                    .into(),
                tags: Vec::new(),
                idempotency_key: None,
            };
            unit.ingest_fact(proxiima_core::FactWrite::new(
                fixture.personal,
                "recency-cap-test",
                &note,
            ))
            .await?;
        }
        unit.commit().await?;

        // 3. Page 1 hits the 1,000-row cap with zero qualifying hits yet, so it
        //    must report `has_more: true` and mint a recency resume cursor.
        let page1 = call_test_model_tool(
            &fixture.tools,
            fixture.authz.clone(),
            fixture.personal,
            "core_search_memories",
            serde_json::json!({
                "query": "quartz",
                "mode": "lexical",
                "order": "recency",
                "time_basis": "created",
                "min_score": min_score,
                "limit": 5,
                "spaces": ["current"],
            }),
        )
        .await?;
        assert!(
            returned_handles(&page1).is_empty(),
            "first 1000 newest exact matches are below min_score: {page1}"
        );
        assert_eq!(
            page1["has_more"].as_bool(),
            Some(true),
            "capped recency scan must report has_more=true: {page1}"
        );
        let cursor1 = page1["next_cursor"]
            .as_str()
            .expect("capped recency scan must emit next_cursor")
            .to_owned();

        // 4. Page 2 resumes strictly before page 1's examined frontier and finds
        //    the older qualifying exact match.
        let page2 = call_test_model_tool(
            &fixture.tools,
            fixture.authz.clone(),
            fixture.personal,
            "core_search_memories",
            serde_json::json!({
                "query": "quartz",
                "mode": "lexical",
                "order": "recency",
                "time_basis": "created",
                "min_score": min_score,
                "limit": 5,
                "cursor": cursor1,
                "spaces": ["current"],
            }),
        )
        .await?;
        assert_eq!(
            returned_handles(&page2),
            vec![older_high],
            "page 2 must reach the older qualifying exact match: {page2}"
        );
        assert_eq!(
            page2["has_more"].as_bool(),
            Some(false),
            "corpus exhausted after page 2: {page2}"
        );
        assert!(
            page2["next_cursor"].is_null(),
            "no cursor after exhaustion: {page2}"
        );

        fixture.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("recency min_score below-floor exact match resume test failed");
}

/// A 3,072-dimensional semantic search continuation token stays bounded (a
/// server-side handle rather than serialized vector floats), so round-tripping
/// page 1 -> page 2 through the real HTTP MCP listener succeeds even under a
/// tight 16 KiB `max_request_body_bytes` cap (never returning HTTP 413).
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn continuation_cursor_at_3072_dims_round_trips_through_16kib_listener() {
    #[derive(Debug)]
    struct StaticBearerAuth {
        subject: proxiima_core::UserId,
    }

    #[async_trait::async_trait]
    impl proxiima_core::Authenticator for StaticBearerAuth {
        async fn authenticate(
            &self,
            credentials: &proxiima_core::Credentials,
        ) -> Result<proxiima_core::AuthzContext, proxiima_core::AuthError> {
            match credentials {
                proxiima_core::Credentials::Bearer(tok) if tok == "listener-token" => {
                    Ok(proxiima_core::AuthzContext::for_subject(
                        self.subject,
                        proxiima_core::AuthPath::HostBearer,
                    ))
                }
                proxiima_core::Credentials::Bearer(_) => {
                    Err(proxiima_core::AuthError::InvalidCredentials)
                }
            }
        }
    }

    let split_db = clone_split_core_db("proxiima_core_cursor_16kib_listener")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let subject = proxiima_core::UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(subject);
        let admin = sqlx::PgPool::connect(&db_url(&db_name)).await?;
        proxiima_storage_pg::test_fixtures::create_user(&admin, subject).await?;
        admin.close().await;

        let router = Arc::new(proxiima_core::embedding::SingleClientRouter::bind(
            Arc::new(LaneEmbedding(proxiima_core::embedding::EmbeddingDim::D3072)),
        )?);
        let running = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .mcp_bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
                    .max_request_body_bytes(16 * 1024)
                    .embedding_router(router)
                    .embedding_runtime_policy(
                        proxiima::EmbeddingRuntimePolicy::new(
                            std::time::Duration::from_mins(2),
                            32,
                            std::time::Duration::from_hours(1),
                            std::time::Duration::from_mins(15),
                        )
                        .expect("embedding policy"),
                    )
                    .authenticator(Arc::new(StaticBearerAuth { subject }))
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .run()
            .await?;
        if let Some(control) = running.feature_control(proxiima::Feature::EmbeddingWorker) {
            tokio::time::timeout(std::time::Duration::from_secs(30), control.quiesce())
                .await
                .map_err(|_| "quiesce embedding worker timed out")??;
        }
        let base = format!("http://{}", running.mcp_addr().ok_or("no MCP address")?);

        let tools = running.host().core_mcp_tools();
        let authz = host_authz(&owner, ToolScope::All);
        let mut expected = Vec::new();
        for topic in ["alpha one", "alpha two"] {
            let remembered = call_test_model_tool(
                &tools,
                authz.clone(),
                owner,
                "core_remember",
                serde_json::json!({
                    "title": topic,
                    "body": format!("{topic} body"),
                    "idempotency_key": format!("listener-3072-{topic}"),
                }),
            )
            .await?;
            expected.push(remembered["handle"].as_str().expect("handle").to_owned());
        }
        let drained = running.host().engine().drain_embedding_jobs(10).await?;
        assert_eq!((drained.processed, drained.failed), (2, 0));

        let client = reqwest::Client::new();
        let mcp_post = |session: Option<&str>| {
            let mut req = client
                .post(format!("{base}/mcp"))
                .header("Origin", "http://localhost")
                .header("Authorization", "Bearer listener-token")
                .header("X-Proxiima-Owner", proxiima_server::owner_key(owner))
                .header("MCP-Protocol-Version", "2025-03-26")
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream");
            if let Some(session) = session {
                req = req.header("Mcp-Session-Id", session);
            }
            req
        };
        let extract_json = |text: String| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                return Ok(val);
            }
            text.lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .find_map(|data| serde_json::from_str::<serde_json::Value>(data.trim()).ok())
                .ok_or_else(|| format!("missing JSON payload in {text:?}").into())
        };

        let init = mcp_post(None)
            .json(&serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "cursor-16kib-test", "version": "0"}
                }
            }))
            .send()
            .await?;
        assert!(init.status().is_success(), "init status {}", init.status());
        let session = init
            .headers()
            .get("Mcp-Session-Id")
            .ok_or("missing Mcp-Session-Id")?
            .to_str()?
            .to_owned();
        let _ = init.text().await?;
        let ack = mcp_post(Some(&session))
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .send()
            .await?;
        assert!(ack.status().is_success(), "ack status {}", ack.status());

        // Page 1 over the 16 KiB listener.
        let p1_resp = mcp_post(Some(&session))
            .json(&serde_json::json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {
                    "name": "core_search_memories",
                    "arguments": {
                        "query": "alpha",
                        "mode": "semantic",
                        "kind": "Fact",
                        "limit": 1
                    }
                }
            }))
            .send()
            .await?;
        assert_eq!(p1_resp.status(), reqwest::StatusCode::OK);
        let p1_msg = extract_json(p1_resp.text().await?)?;
        let p1 = &p1_msg["result"]["structuredContent"];
        let cursor = p1["next_cursor"]
            .as_str()
            .ok_or_else(|| format!("page 1 missing next_cursor: {p1_msg}"))?
            .to_owned();
        assert!(
            cursor.len() < 512,
            "3072-dim cursor must stay compact for 16 KiB listeners, got {} bytes",
            cursor.len()
        );
        let first_hit = p1["memories"][0]["memory"]
            .as_str()
            .expect("page 1 hit")
            .to_owned();

        // Page 2 round-trips the cursor through the 16 KiB body limit without HTTP 413.
        let p2_resp = mcp_post(Some(&session))
            .json(&serde_json::json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {
                    "name": "core_search_memories",
                    "arguments": {
                        "query": "alpha",
                        "mode": "semantic",
                        "kind": "Fact",
                        "limit": 1,
                        "cursor": cursor
                    }
                }
            }))
            .send()
            .await?;
        assert_eq!(
            p2_resp.status(),
            reqwest::StatusCode::OK,
            "page 2 cursor must pass the 16 KiB body limit without 413"
        );
        let p2_msg = extract_json(p2_resp.text().await?)?;
        let p2 = &p2_msg["result"]["structuredContent"];
        let second_hit = p2["memories"][0]["memory"]
            .as_str()
            .expect("page 2 hit")
            .to_owned();
        let mut visited = vec![first_hit, second_hit];
        visited.sort();
        expected.sort();
        assert_eq!(
            visited, expected,
            "both 3072-dim hits returned across pages"
        );

        running.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("3072-dim 16 KiB listener continuation round-trip failed");
}

/// Two independent HTTP `EmbeddingRouterClient` replicas sharing one PostgreSQL
/// job store:
/// 1. When replica B holds a stale cached route (`model-x` only) and claims a
///    `model-y` backfill job enqueued by replica A after adding `model-y` as
///    `next`, replica B must perform an authoritative route lookup (`route_fresh`)
///    and embed the `model-y` job instead of deleting it.
/// 2. When the authoritative check fails (gateway 503), replica B must release
///    the claim back to `pending` rather than retiring it.
/// 3. Once the gateway confirms a space is no longer routed, the drain keeps
///    the claim retryable (`pending`, deferred) under per-`(owner, space)`
///    backoff until `purge_embedding_spaces` removes it.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn stale_replica_route_cache_refreshes_authoritatively_before_retiring_backfill_job() {
    use proxiima_core::embedding::EmbeddingRouter as _;
    use std::sync::Mutex;

    #[derive(Clone)]
    struct GatewayState {
        route: Option<(u64, &'static str, Option<&'static str>)>,
    }

    let state = Arc::new(Mutex::new(GatewayState {
        route: Some((1, "model-x", None)),
    }));
    let route_state = Arc::clone(&state);
    let app = axum::Router::new()
        .route(
            "/embeddings/route",
            axum::routing::get(move || {
                let route_state = Arc::clone(&route_state);
                async move {
                    let current = route_state.lock().expect("gateway state").route;
                    match current {
                        Some((rev, curr, next)) => {
                            let body = serde_json::json!({
                                "current": { "model_id": curr, "dim": 768 },
                                "next": next.map(|model| serde_json::json!({
                                    "model_id": model,
                                    "dim": 768
                                })),
                                "revision": rev,
                            });
                            (
                                axum::http::StatusCode::OK,
                                [("content-type", "application/json")],
                                body.to_string(),
                            )
                        }
                        None => (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            [("content-type", "application/json")],
                            serde_json::json!({ "error": "unavailable" }).to_string(),
                        ),
                    }
                }
            }),
        )
        .route(
            "/embeddings",
            axum::routing::post(|raw: String| async move {
                let req: serde_json::Value = serde_json::from_str(&raw).expect("embed json");
                let count = match req.get("input") {
                    Some(serde_json::Value::Array(items)) => items.len(),
                    Some(_) => 1,
                    None => 0,
                };
                let mut vec = vec![0.0_f32; 768];
                vec[0] = 1.0;
                let data: Vec<serde_json::Value> = (0..count)
                    .map(|index| serde_json::json!({ "index": index, "embedding": vec }))
                    .collect();
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "application/json")],
                    serde_json::json!({ "data": data }).to_string(),
                )
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gateway");
    let addr = listener.local_addr().expect("gateway addr");
    let gateway = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base_url = format!("http://{addr}");

    let split_db = clone_split_core_db("proxiima_core_stale_cache_backfill")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = company_owner(Uuid::now_v7());
        let make_router =
            || -> Result<Arc<proxiima::EmbeddingRouterClient>, proxiima::ProxiimaError> {
                Ok(Arc::new(proxiima::EmbeddingRouterClient::new(
                    proxiima::EmbeddingRouterConfig::new(base_url.clone(), None)
                        .with_cache_ttl(std::time::Duration::from_secs(60)),
                )?))
            };
        let router_a = make_router()?;
        let router_b = make_router()?;

        let (built_a, held_a) = HeldWorker::boot(&db_name, owner, router_a.clone(), |router| {
            Proxiima::<AgentMemoryApp>::app()
                .configure(|b| {
                    b.database_url(runtime_url.clone())
                        .store_number(0)
                        .platform_database_url(platform_url.clone())
                        .owner(owner)
                        .embedding_router(router)
                        .served_surface(proxiima_core::ServedSurface::All)
                })
                .build()
        })
        .await?;

        let held_b = Arc::new(HeldWorker {
            inner: router_b.clone(),
            held: std::sync::atomic::AtomicBool::new(false),
            parked: tokio::sync::Notify::new(),
            released: tokio::sync::Notify::new(),
        });
        let built_b = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .embedding_router(held_b.clone())
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        tokio::time::timeout(std::time::Duration::from_mins(1), held_b.parked.notified())
            .await
            .map_err(|_| "replica B embedding worker never reconciled")?;

        let tools_a = built_a.host().core_mcp_tools();
        let authz = host_authz(&owner, ToolScope::All);
        call_test_model_tool(
            &tools_a,
            authz,
            owner,
            "core_remember",
            serde_json::json!({
                "title": "backfill fact",
                "body": "must survive stale replica cache",
                "idempotency_key": "stale-cache-backfill-1"
            }),
        )
        .await?;
        let drained_x = built_a.host().engine().drain_embedding_jobs(10).await?;
        assert_eq!((drained_x.processed, drained_x.failed), (1, 0));

        // Warm replica B's cache while owner routes only to model-x (rev 1).
        let cached_b = router_b.route(&owner).await?;
        assert!(
            cached_b
                .client_for(&proxiima_core::EmbeddingSpace::new(
                    "model-x",
                    proxiima_core::embedding::EmbeddingDim::D768
                ))
                .is_some()
        );
        assert!(
            cached_b
                .client_for(&proxiima_core::EmbeddingSpace::new(
                    "model-y",
                    proxiima_core::embedding::EmbeddingDim::D768
                ))
                .is_none()
        );

        // Add model-y as `next` (rev 2) and reconcile from A at revision 2.
        state.lock().expect("gateway state").route = Some((2, "model-x", Some("model-y")));
        let rec_y = built_a
            .host()
            .engine()
            .reconcile_embeddings_for_owner_at_revision(
                &owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
                2,
            )
            .await?
            .done()
            .expect("the route is at the revision the test names");
        assert_eq!(rec_y.enqueued, 1, "replica A queued model-y backfill job");

        // Replica B (still inside its 60s cache TTL for rev 1) claims and drains
        // the model-y job; authoritative refresh discovers rev 2 and embeds it.
        let drained_y = built_b.host().engine().drain_embedding_jobs(10).await?;
        assert_eq!((drained_y.processed, drained_y.failed), (1, 0));

        let admin = sqlx::PgPool::connect(&db_url(&db_name)).await?;
        let head_models: Vec<String> = sqlx::query_scalar(
            "SELECT model_id FROM proxiima_core.embedding_heads ORDER BY model_id",
        )
        .fetch_all(&admin)
        .await?;
        assert_eq!(
            head_models,
            vec!["model-x".to_owned(), "model-y".to_owned()],
            "stale replica B must embed model-y rather than deleting its backfill job"
        );

        // Next, enqueue a model-z job from A while gateway serves rev 3, then make
        // the gateway return 503. Replica B's cache (rev 2) lacks model-z and
        // authoritative refresh fails -> claim must be released back to pending,
        // NOT deleted.
        state.lock().expect("gateway state").route = Some((3, "model-x", Some("model-z")));
        let rec_z = built_a
            .host()
            .engine()
            .reconcile_embeddings_for_owner_at_revision(
                &owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
                3,
            )
            .await?
            .done()
            .expect("the route is at the revision the test names");
        assert_eq!(rec_z.enqueued, 1);

        state.lock().expect("gateway state").route = None;
        let _ = built_b.host().engine().drain_embedding_jobs(10).await?;
        let pending_z: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint
               FROM proxiima_core.embedding_jobs
              WHERE model_id = 'model-z'
                AND status = 'pending'",
        )
        .fetch_one(&admin)
        .await?;
        assert_eq!(
            pending_z, 1,
            "failed authoritative check must release model-z claim instead of deleting it"
        );

        // Finally, gateway confirms rev 4 has moved off model-z -> replica A
        // keeps the unrouted job retryable (`pending`, deferred) rather than
        // deleting it on a non-transactional route read, backs off only
        // (owner, model-z), and explicit `purge_embedding_spaces_at_revision`
        // removes it once the gateway confirms revision >= 4.
        state.lock().expect("gateway state").route = Some((4, "model-x", Some("model-y")));
        router_a.invalidate_owner(&owner);
        let deferred_z = built_a.host().engine().drain_embedding_jobs(10).await?;
        assert_eq!((deferred_z.processed, deferred_z.failed), (0, 0));
        let pending_z_after: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint
               FROM proxiima_core.embedding_jobs
              WHERE model_id = 'model-z'
                AND status = 'pending'",
        )
        .fetch_one(&admin)
        .await?;
        assert_eq!(
            pending_z_after, 1,
            "unrouted space claim must stay retryable until purged"
        );
        let purged = built_a
            .host()
            .engine()
            .purge_embedding_spaces_at_revision(&owner, 4)
            .await?
            .done()
            .expect("the route is at the revision the test names")
            .deleted;
        assert_eq!(purged.jobs, 1);
        let remaining_jobs: i64 =
            sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.embedding_jobs")
                .fetch_one(&admin)
                .await?;
        assert_eq!(remaining_jobs, 0);
        let head_models_after: Vec<String> = sqlx::query_scalar(
            "SELECT model_id FROM proxiima_core.embedding_heads ORDER BY model_id",
        )
        .fetch_all(&admin)
        .await?;
        assert_eq!(
            head_models_after,
            vec!["model-x".to_owned(), "model-y".to_owned()]
        );

        admin.close().await;
        held_a.release();
        held_b.release();
        built_a.shutdown().await;
        built_b.shutdown().await;
        Ok(())
    }
    .await;
    gateway.abort();
    result.expect("stale replica route cache backfill test failed");
}

/// Even when a drainer's fresh gateway lookup genuinely observes a route
/// omitting `model-y`, pausing between that lookup and claim settlement while
/// the gateway enables `model-y` and another replica runs
/// `reconcile_embeddings_for_owner` (which skips the existing `processing` job)
/// must NOT lose the backfill job: keeping the claim retryable (`pending`)
/// allows the next drain to embed `model-y` without a second reconciliation.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn concurrent_route_enable_and_reconcile_between_fresh_lookup_and_settlement_keeps_backfill_job()
 {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug)]
    struct PauseAfterFreshRouteRouter {
        inner: Arc<dyn proxiima_core::embedding::EmbeddingRouter>,
        pause_next_fresh: AtomicBool,
        fresh_returned: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl proxiima_core::embedding::EmbeddingRouter for PauseAfterFreshRouteRouter {
        async fn route(
            &self,
            owner: &OwnerId,
        ) -> Result<
            proxiima_core::embedding::EmbeddingRoute,
            proxiima_core::embedding::EmbeddingRouteError,
        > {
            self.inner.route(owner).await
        }

        async fn route_fresh(
            &self,
            owner: &OwnerId,
        ) -> Result<
            proxiima_core::embedding::EmbeddingRoute,
            proxiima_core::embedding::EmbeddingRouteError,
        > {
            let route = self.inner.route_fresh(owner).await?;
            if self.pause_next_fresh.swap(false, Ordering::SeqCst) {
                self.fresh_returned.notify_one();
                self.resume.notified().await;
            }
            Ok(route)
        }
    }

    #[derive(Clone)]
    struct GatewayState {
        route: (u64, &'static str, Option<&'static str>),
    }

    let state = Arc::new(Mutex::new(GatewayState {
        route: (1, "model-x", None),
    }));
    let route_state = Arc::clone(&state);
    let app = axum::Router::new()
        .route(
            "/embeddings/route",
            axum::routing::get(move || {
                let route_state = Arc::clone(&route_state);
                async move {
                    let (rev, curr, next) = route_state.lock().expect("gateway state").route;
                    let body = serde_json::json!({
                        "current": { "model_id": curr, "dim": 768 },
                        "next": next.map(|model| serde_json::json!({
                            "model_id": model,
                            "dim": 768
                        })),
                        "revision": rev,
                    });
                    (
                        axum::http::StatusCode::OK,
                        [("content-type", "application/json")],
                        body.to_string(),
                    )
                }
            }),
        )
        .route(
            "/embeddings",
            axum::routing::post(|raw: String| async move {
                let req: serde_json::Value = serde_json::from_str(&raw).expect("embed json");
                let count = match req.get("input") {
                    Some(serde_json::Value::Array(items)) => items.len(),
                    Some(_) => 1,
                    None => 0,
                };
                let mut vec = vec![0.0_f32; 768];
                vec[0] = 1.0;
                let data: Vec<serde_json::Value> = (0..count)
                    .map(|index| serde_json::json!({ "index": index, "embedding": vec }))
                    .collect();
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "application/json")],
                    serde_json::json!({ "data": data }).to_string(),
                )
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gateway");
    let addr = listener.local_addr().expect("gateway addr");
    let gateway = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base_url = format!("http://{addr}");

    let split_db = clone_split_core_db("proxiima_core_route_race_settlement")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = company_owner(Uuid::now_v7());
        let make_router =
            || -> Result<Arc<proxiima::EmbeddingRouterClient>, proxiima::ProxiimaError> {
                Ok(Arc::new(proxiima::EmbeddingRouterClient::new(
                    proxiima::EmbeddingRouterConfig::new(base_url.clone(), None)
                        .with_cache_ttl(std::time::Duration::from_secs(60)),
                )?))
            };
        let router_a = make_router()?;
        let router_b_http = make_router()?;
        let pausable_b = Arc::new(PauseAfterFreshRouteRouter {
            inner: router_b_http.clone(),
            pause_next_fresh: AtomicBool::new(false),
            fresh_returned: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
        });

        let (built_a, held_a) = HeldWorker::boot(&db_name, owner, router_a.clone(), |router| {
            Proxiima::<AgentMemoryApp>::app()
                .configure(|b| {
                    b.database_url(runtime_url.clone())
                        .store_number(0)
                        .platform_database_url(platform_url.clone())
                        .owner(owner)
                        .embedding_router(router)
                        .served_surface(proxiima_core::ServedSurface::All)
                })
                .build()
        })
        .await?;

        let held_b = Arc::new(HeldWorker {
            inner: pausable_b.clone(),
            held: AtomicBool::new(false),
            parked: tokio::sync::Notify::new(),
            released: tokio::sync::Notify::new(),
        });
        let built_b = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .embedding_router(held_b.clone())
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        tokio::time::timeout(std::time::Duration::from_mins(1), held_b.parked.notified())
            .await
            .map_err(|_| "replica B worker never reconciled")?;

        let tools_a = built_a.host().core_mcp_tools();
        let authz = host_authz(&owner, ToolScope::All);
        let remembered = call_test_model_tool(
            &tools_a,
            authz,
            owner,
            "core_remember",
            serde_json::json!({
                "title": "race fact",
                "body": "must survive route flip during settlement pause",
                "idempotency_key": "route-race-settlement-1"
            }),
        )
        .await?;
        let memory_id: Uuid = remembered["handle"].as_str().expect("handle").parse()?;
        let drained_x = built_a.host().engine().drain_embedding_jobs(10).await?;
        assert_eq!((drained_x.processed, drained_x.failed), (1, 0));

        // Seed a pending `model-y` job while gateway currently serves rev 1 (model-x only).
        let admin = sqlx::PgPool::connect(&db_url(&db_name)).await?;
        sqlx::query(
            "INSERT INTO proxiima_core.embedding_jobs (entity_id, model_id, dim, owner_id, status)
             VALUES ($1, 'model-y', 768, $2, 'pending')",
        )
        .bind(memory_id)
        .bind(owner.into_inner())
        .execute(&admin)
        .await?;

        // Arm replica B to pause right after `route_fresh` returns rev 1 (without model-y)
        // and BEFORE settling the claimed `model-y` job.
        pausable_b.pause_next_fresh.store(true, Ordering::SeqCst);
        let fresh_returned = pausable_b.fresh_returned.notified();
        tokio::pin!(fresh_returned);
        let engine_b = Arc::clone(built_b.host().engine());
        let drain_b_task = tokio::spawn(async move { engine_b.drain_embedding_jobs(10).await });

        tokio::time::timeout(std::time::Duration::from_secs(5), fresh_returned)
            .await
            .expect("replica B paused after fresh lookup");

        // While replica B holds the `processing` claim after receiving rev 1,
        // the gateway enables `model-y` (rev 2) and replica A reconciles.
        // Reconcile skips the existing `processing` job (`enqueued == 0`).
        state.lock().expect("gateway state").route = (2, "model-x", Some("model-y"));
        let rec = built_a
            .host()
            .engine()
            .reconcile_embeddings_for_owner_at_revision(
                &owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
                2,
            )
            .await?
            .done()
            .expect("the route is at the revision the test names");
        assert_eq!(
            rec.enqueued, 0,
            "reconcile skips the in-flight processing job"
        );

        // Unblock replica B's settlement. Because unrouted claims are deferred
        // back to `pending` instead of deleted, the job survives!
        pausable_b.resume.notify_one();
        let outcome_b = drain_b_task.await??;
        assert_eq!((outcome_b.processed, outcome_b.failed), (0, 0));

        let pending_y: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint
               FROM proxiima_core.embedding_jobs
              WHERE entity_id = $1
                AND model_id = 'model-y'
                AND status = 'pending'",
        )
        .bind(memory_id)
        .fetch_one(&admin)
        .await?;
        assert_eq!(
            pending_y, 1,
            "paused drainer must leave model-y job retryable as pending"
        );

        // Without running a second reconciliation, the next drain embeds model-y.
        let drained_y = built_a.host().engine().drain_embedding_jobs(10).await?;
        assert_eq!((drained_y.processed, drained_y.failed), (1, 0));
        let head_models: Vec<String> = sqlx::query_scalar(
            "SELECT model_id FROM proxiima_core.embedding_heads ORDER BY model_id",
        )
        .fetch_all(&admin)
        .await?;
        assert_eq!(
            head_models,
            vec!["model-x".to_owned(), "model-y".to_owned()],
            "model-y must be embedded without requiring a second reconciliation"
        );
        let jobs_left: i64 =
            sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.embedding_jobs")
                .fetch_one(&admin)
                .await?;
        assert_eq!(jobs_left, 0);

        admin.close().await;
        held_a.release();
        held_b.release();
        built_a.shutdown().await;
        built_b.shutdown().await;
        Ok(())
    }
    .await;
    gateway.abort();
    result.expect("concurrent route enable during settlement pause test failed");
}

/// Two independent HTTP `EmbeddingRouterClient` replicas talking to separate
/// gateway endpoints while sharing one PostgreSQL database:
/// 1. Complete cutover to `model-new` at revision 8 via replica B (which sees
///    gateway B at revision 8) so `model-new` has vectors, heads, and a pending
///    job while `model-old` holds retired heads and vectors.
/// 2. Replica A has only ever seen revision 7 (`model-old` only) and talks to
///    lagging gateway A still serving revision 7:
///    - unguarded `purge_embedding_spaces` refuses a revisioned route
///      (`ConstraintViolation`) and deletes nothing;
///    - `purge_embedding_spaces_at_revision(&owner, 8)` refuses the lagging
///      revision 7 response (`RouteRevisionStale`) and deletes nothing;
/// 3. Once gateway A catches up to revision 8, even before replica A's 60s
///    cache TTL expires (and without `invalidate_owner`),
///    `purge_embedding_spaces_at_revision(&owner, 8)` fetches revision 8
///    authoritatively, purges only retired `model-old`, and preserves
///    `model-new`'s vectors, heads, and pending jobs.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn purge_uses_authoritative_route_and_preserves_new_space_reconciled_by_other_replica() {
    use proxiima_core::embedding::EmbeddingRouter as _;
    use std::sync::Mutex;

    #[derive(Clone)]
    struct GatewayState {
        route: (u64, &'static str, Option<&'static str>),
    }

    async fn spawn_gateway(
        state: Arc<Mutex<GatewayState>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let route_state = Arc::clone(&state);
        let app = axum::Router::new()
            .route(
                "/embeddings/route",
                axum::routing::get(move || {
                    let route_state = Arc::clone(&route_state);
                    async move {
                        let (rev, curr, next) = route_state.lock().expect("gateway state").route;
                        let body = serde_json::json!({
                            "current": { "model_id": curr, "dim": 768 },
                            "next": next.map(|model| serde_json::json!({
                                "model_id": model,
                                "dim": 768
                            })),
                            "revision": rev,
                        });
                        (
                            axum::http::StatusCode::OK,
                            [("content-type", "application/json")],
                            body.to_string(),
                        )
                    }
                }),
            )
            .route(
                "/embeddings",
                axum::routing::post(|raw: String| async move {
                    let req: serde_json::Value = serde_json::from_str(&raw).expect("embed json");
                    let count = match req.get("input") {
                        Some(serde_json::Value::Array(items)) => items.len(),
                        Some(_) => 1,
                        None => 0,
                    };
                    let mut vec = vec![0.0_f32; 768];
                    vec[0] = 1.0;
                    let data: Vec<serde_json::Value> = (0..count)
                        .map(|index| serde_json::json!({ "index": index, "embedding": vec }))
                        .collect();
                    (
                        axum::http::StatusCode::OK,
                        [("content-type", "application/json")],
                        serde_json::json!({ "data": data }).to_string(),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind gateway");
        let addr = listener.local_addr().expect("gateway addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), handle)
    }

    let state_a = Arc::new(Mutex::new(GatewayState {
        route: (7, "model-old", None),
    }));
    let state_b = Arc::new(Mutex::new(GatewayState {
        route: (7, "model-old", None),
    }));
    let (base_url_a, gateway_a) = spawn_gateway(Arc::clone(&state_a)).await;
    let (base_url_b, gateway_b) = spawn_gateway(Arc::clone(&state_b)).await;

    let split_db = clone_split_core_db("proxiima_core_purge_authoritative")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = company_owner(Uuid::now_v7());
        let make_router =
            |url: String| -> Result<Arc<proxiima::EmbeddingRouterClient>, proxiima::ProxiimaError> {
                Ok(Arc::new(proxiima::EmbeddingRouterClient::new(
                    proxiima::EmbeddingRouterConfig::new(url, None)
                        .with_cache_ttl(std::time::Duration::from_secs(60)),
                )?))
            };
        let router_a = make_router(base_url_a)?;
        let router_b = make_router(base_url_b)?;

        let (built_a, held_a) = HeldWorker::boot(&db_name, owner, router_a.clone(), |router| {
            Proxiima::<AgentMemoryApp>::app()
                .configure(|b| {
                    b.database_url(runtime_url.clone())
                        .store_number(0)
                        .platform_database_url(platform_url.clone())
                        .owner(owner)
                        .embedding_router(router)
                        .served_surface(proxiima_core::ServedSurface::All)
                })
                .build()
        })
        .await?;

        let held_b = Arc::new(HeldWorker {
            inner: router_b.clone(),
            held: std::sync::atomic::AtomicBool::new(false),
            parked: tokio::sync::Notify::new(),
            released: tokio::sync::Notify::new(),
        });
        let built_b = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .embedding_router(held_b.clone())
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        tokio::time::timeout(std::time::Duration::from_mins(1), held_b.parked.notified())
            .await
            .map_err(|_| "replica B worker never reconciled")?;

        // Remember two memories and embed them in model-old at revision 7.
        let tools_a = built_a.host().core_mcp_tools();
        let authz = host_authz(&owner, ToolScope::All);
        call_test_model_tool(
            &tools_a,
            authz.clone(),
            owner,
            "core_remember",
            serde_json::json!({
                "title": "purge fact 1",
                "body": "embedded in model-new before purge",
                "idempotency_key": "purge-auth-1"
            }),
        )
        .await?;
        call_test_model_tool(
            &tools_a,
            authz,
            owner,
            "core_remember",
            serde_json::json!({
                "title": "purge fact 2",
                "body": "pending job in model-new during purge",
                "idempotency_key": "purge-auth-2"
            }),
        )
        .await?;
        let drained_old = built_a.host().engine().drain_embedding_jobs(10).await?;
        assert_eq!((drained_old.processed, drained_old.failed), (2, 0));

        // Prime replica A's 60s cache with revision 7 (current = model-old, next = None).
        let cached_a = router_a.route(&owner).await?;
        assert_eq!(cached_a.revision(), Some(7));
        assert!(
            cached_a
                .client_for(&proxiima_core::EmbeddingSpace::new(
                    "model-new",
                    proxiima_core::embedding::EmbeddingDim::D768
                ))
                .is_none()
        );

        // Complete cutover to `current = model-new` at revision 8 on gateway B
        // while gateway A continues lagging at revision 7.
        state_b.lock().expect("gateway B state").route = (8, "model-new", None);

        // 0. On replica A (talking to lagging gateway A at revision 7):
        //    - unguarded `reconcile_embeddings_for_owner` and
        //      `embedding_coverage` refuse revisioned routes (`ConstraintViolation`);
        //    - revision-guarded `reconcile_embeddings_for_owner_at_revision`
        //      and `embedding_coverage_at_revision` refuse lagging revision 7
        //      (`RouteRevisionStale`) — even after `invalidate_owner` clears the
        //      client's local revision floor — instead of falsely reporting
        //      zero enqueues as success.
        let unguarded_rec_err = built_a
            .host()
            .engine()
            .reconcile_embeddings_for_owner(
                &owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
            )
            .await
            .expect_err("unguarded reconcile must refuse revisioned routes");
        assert!(
            matches!(unguarded_rec_err, proxiima_core::StorageError::ConstraintViolation(_)),
            "expected ConstraintViolation for unguarded revisioned reconcile, got {unguarded_rec_err:?}"
        );
        let unguarded_cov_err = built_a
            .host()
            .engine()
            .embedding_coverage(&owner)
            .await
            .expect_err("unguarded embedding_coverage must refuse revisioned routes");
        assert!(
            matches!(unguarded_cov_err, proxiima_core::StorageError::ConstraintViolation(_)),
            "expected ConstraintViolation for unguarded revisioned coverage, got {unguarded_cov_err:?}"
        );
        router_a.invalidate_owner(&owner);
        let lagging_rec_err = built_a
            .host()
            .engine()
            .reconcile_embeddings_for_owner_at_revision(
                &owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
                8,
            )
            .await
            .expect_err("reconcile at rev 8 must refuse lagging rev 7 gateway");
        assert!(
            matches!(lagging_rec_err, proxiima_core::StorageError::RouteRevisionStale(_)),
            "expected RouteRevisionStale for lagging reconcile, got {lagging_rec_err:?}"
        );
        let lagging_cov_err = built_a
            .host()
            .engine()
            .embedding_coverage_at_revision(&owner, 8)
            .await
            .expect_err("coverage at rev 8 must refuse lagging rev 7 gateway");
        assert!(
            matches!(lagging_cov_err, proxiima_core::StorageError::RouteRevisionStale(_)),
            "expected RouteRevisionStale for lagging coverage, got {lagging_cov_err:?}"
        );

        // Reconcile via replica B (which sees gateway B at revision 8) and
        // drain 1 of the 2 `model-new` jobs so `model-new` has vectors, a head,
        // and a pending job in PostgreSQL.
        let rec_b = built_b
            .host()
            .engine()
            .reconcile_embeddings_for_owner_at_revision(
                &owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
                8,
            )
            .await?.done().expect("the route is at the revision the test names");
        assert_eq!(rec_b.enqueued, 2);
        let cov_b = built_b
            .host()
            .engine()
            .embedding_coverage_at_revision(&owner, 8)
            .await?.done().expect("the route is at the revision the test names");
        assert!(cov_b.iter().any(|entry| {
            entry.space.model_id() == "model-new"
                && entry.role == proxiima_core::EmbeddingSpaceRole::Current
        }));
        let drain_one = built_b.host().engine().drain_embedding_jobs(1).await?;
        assert_eq!((drain_one.processed, drain_one.failed), (1, 0));

        let admin = sqlx::PgPool::connect(&db_url(&db_name)).await?;

        // 1. Unguarded `purge_embedding_spaces` refuses a revisioned route fail-closed.
        let unguarded_err = built_a
            .host()
            .engine()
            .purge_embedding_spaces(&owner)
            .await
            .expect_err("unguarded purge must refuse revisioned routes");
        assert!(
            matches!(unguarded_err, proxiima_core::StorageError::ConstraintViolation(_)),
            "expected ConstraintViolation for unguarded revisioned purge, got {unguarded_err:?}"
        );

        // 2. Guarded `purge_embedding_spaces_at_revision(&owner, 8)` against
        //    lagging gateway A (still serving revision 7) refuses fail-closed
        //    with `RouteRevisionStale` and deletes ZERO rows from `model-new` or `model-old`.
        let lagging_err = built_a
            .host()
            .engine()
            .purge_embedding_spaces_at_revision(&owner, 8)
            .await
            .expect_err("purge must refuse a lagging gateway replica below min_revision");
        assert!(
            matches!(lagging_err, proxiima_core::StorageError::RouteRevisionStale(_)),
            "expected RouteRevisionStale for lagging gateway revision, got {lagging_err:?}"
        );

        let assert_new_space_intact = |heads: i64, vectors: i64, pending: i64, phase: &str| {
            assert_eq!(heads, 1, "model-new head must survive ({phase})");
            assert!(vectors >= 1, "model-new vectors must survive ({phase})");
            assert_eq!(pending, 1, "model-new pending job must survive ({phase})");
        };
        let query_counts = || async {
            let new_heads: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint FROM proxiima_core.embedding_heads WHERE model_id = 'model-new'",
            )
            .fetch_one(&admin)
            .await?;
            let new_vectors: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint FROM proxiima_core.embeddings WHERE model_id = 'model-new'",
            )
            .fetch_one(&admin)
            .await?;
            let new_pending: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint
                   FROM proxiima_core.embedding_jobs
                  WHERE model_id = 'model-new'
                    AND status = 'pending'",
            )
            .fetch_one(&admin)
            .await?;
            let old_heads: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint FROM proxiima_core.embedding_heads WHERE model_id = 'model-old'",
            )
            .fetch_one(&admin)
            .await?;
            let old_vectors: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint FROM proxiima_core.embeddings WHERE model_id = 'model-old'",
            )
            .fetch_one(&admin)
            .await?;
            Ok::<_, sqlx::Error>((new_heads, new_vectors, new_pending, old_heads, old_vectors))
        };

        let (nh, nv, np, oh, ov) = query_counts().await?;
        assert_new_space_intact(nh, nv, np, "after lagging refusal");
        assert_eq!(oh, 2, "model-old heads must remain untouched on lagging refusal");
        assert!(ov >= 2, "model-old vectors must remain untouched on lagging refusal");

        // 3. Advance gateway A to revision 8 (`current = model-new`). Without
        //    calling `invalidate_owner` (replica A's 60s cache still holds
        //    revision 7), `purge_embedding_spaces_at_revision(&owner, 8)`
        //    fetches revision 8 authoritatively, deletes ONLY retired
        //    `model-old`, and preserves all `model-new` state.
        state_a.lock().expect("gateway A state").route = (8, "model-new", None);
        let purged = built_a
            .host()
            .engine()
            .purge_embedding_spaces_at_revision(&owner, 8)
            .await?.done().expect("the route is at the revision the test names").deleted;
        assert_eq!(purged.heads, 2, "retired model-old heads should be purged");
        assert!(purged.vectors >= 2, "retired model-old vectors should be purged");
        assert_eq!(purged.jobs, 0, "no model-new jobs should be purged");

        let (nh, nv, np, oh, ov) = query_counts().await?;
        assert_new_space_intact(nh, nv, np, "after authoritative revision-8 purge");
        assert_eq!(oh, 0, "retired model-old heads must be deleted");
        assert_eq!(ov, 0, "retired model-old vectors must be deleted");

        admin.close().await;
        held_a.release();
        held_b.release();
        built_a.shutdown().await;
        built_b.shutdown().await;
        Ok(())
    }
    .await;
    gateway_a.abort();
    gateway_b.abort();
    result.expect("authoritative revision-guarded purge regression test failed");
}

/// Zero-gap model move across two writer replicas sharing one PostgreSQL
/// store, while replica B's 60 s route cache still holds revision 1
/// (`model-x` only) after the gateway publishes revision 2
/// (`model-x`, next `model-y`):
/// 1. A write B admitted under revision 1 and still committing holds
///    `fence_embedding_writes_at_revision(&owner, 2)` until it commits.
/// 2. After the fence, a write through B queues both spaces before B's
///    cache TTL expires.
/// 3. The final reconcile at revision 2 queues `model-y` for the settled
///    revision-1 write, and once `model-y` is promoted no Fact is missing
///    from its semantic search.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn write_fence_closes_the_model_move_gap_on_a_replica_with_a_stale_route_cache() {
    use proxiima_core::embedding::EmbeddingRouter as _;
    use std::sync::Mutex;

    struct Gateway {
        route: Mutex<(u64, &'static str, Option<&'static str>)>,
        armed: std::sync::atomic::AtomicBool,
        hit: tokio::sync::Notify,
    }

    let gateway_state = Arc::new(Gateway {
        route: Mutex::new((1, "model-x", None)),
        armed: std::sync::atomic::AtomicBool::new(false),
        hit: tokio::sync::Notify::new(),
    });
    let route_state = Arc::clone(&gateway_state);
    let app = axum::Router::new()
        .route(
            "/embeddings/route",
            axum::routing::get(move || {
                let route_state = Arc::clone(&route_state);
                async move {
                    let (rev, current, next) = *route_state.route.lock().expect("gateway state");
                    if route_state
                        .armed
                        .swap(false, std::sync::atomic::Ordering::SeqCst)
                    {
                        route_state.hit.notify_one();
                    }
                    let body = serde_json::json!({
                        "current": { "model_id": current, "dim": 768 },
                        "next": next.map(|model| serde_json::json!({ "model_id": model, "dim": 768 })),
                        "revision": rev,
                    });
                    (
                        axum::http::StatusCode::OK,
                        [("content-type", "application/json")],
                        body.to_string(),
                    )
                }
            }),
        )
        .route(
            "/embeddings",
            axum::routing::post(|raw: String| async move {
                let req: serde_json::Value = serde_json::from_str(&raw).expect("embed json");
                let count = match req.get("input") {
                    Some(serde_json::Value::Array(items)) => items.len(),
                    Some(_) => 1,
                    None => 0,
                };
                let mut vec = vec![0.0_f32; 768];
                vec[0] = 1.0;
                let data: Vec<serde_json::Value> = (0..count)
                    .map(|index| serde_json::json!({ "index": index, "embedding": vec }))
                    .collect();
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "application/json")],
                    serde_json::json!({ "data": data }).to_string(),
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gateway");
    let addr = listener.local_addr().expect("gateway addr");
    let gateway = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base_url = format!("http://{addr}");

    let split_db = clone_split_core_db("proxiima_core_write_fence_move")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = company_owner(Uuid::now_v7());
        let make_router =
            || -> Result<Arc<proxiima::EmbeddingRouterClient>, proxiima::ProxiimaError> {
                Ok(Arc::new(proxiima::EmbeddingRouterClient::new(
                    proxiima::EmbeddingRouterConfig::new(base_url.clone(), None)
                        .with_cache_ttl(std::time::Duration::from_secs(60)),
                )?))
            };
        let router_a = make_router()?;
        let router_b = make_router()?;
        let build = |router: Arc<dyn proxiima_core::embedding::EmbeddingRouter>| {
            Proxiima::<AgentMemoryApp>::app()
                .configure(|b| {
                    b.database_url(runtime_url.clone())
                        .store_number(0)
                        .platform_database_url(platform_url.clone())
                        .owner(owner)
                        .embedding_router(router)
                        .served_surface(proxiima_core::ServedSurface::All)
                })
                .build()
        };
        let (built_a, held_a) = HeldWorker::boot(&db_name, owner, router_a.clone(), build).await?;
        let held_b = Arc::new(HeldWorker {
            inner: router_b.clone(),
            held: std::sync::atomic::AtomicBool::new(false),
            parked: tokio::sync::Notify::new(),
            released: tokio::sync::Notify::new(),
        });
        let built_b = build(held_b.clone()).await?;
        tokio::time::timeout(std::time::Duration::from_mins(1), held_b.parked.notified())
            .await
            .map_err(|_| "replica B embedding worker never reconciled")?;
        let tools_a = built_a.host().core_mcp_tools();
        let tools_b = built_b.host().core_mcp_tools();
        let engine_b = built_b.host().engine();
        let authz = host_authz(&owner, ToolScope::All);
        let admin = sqlx::PgPool::connect(&db_url(&db_name)).await?;
        let remember = |tools, body: &'static str| {
            let authz = authz.clone();
            async move {
                let remembered = call_test_model_tool(
                    tools,
                    authz,
                    owner,
                    "core_remember",
                    serde_json::json!({ "title": "fenced move", "body": body }),
                )
                .await?;
                Ok::<_, CoreMcpError>(
                    remembered["handle"]
                        .as_str()
                        .expect("handle")
                        .parse::<Uuid>()
                        .expect("handle uuid"),
                )
            }
        };
        let job_models = |memory: Uuid| {
            let admin = admin.clone();
            async move {
                sqlx::query_scalar::<_, String>(
                    "SELECT model_id FROM proxiima_core.embedding_jobs
                      WHERE entity_id = $1 ORDER BY model_id",
                )
                .bind(memory)
                .fetch_all(&admin)
                .await
            }
        };

        // Replica B caches revision 1 for the rest of the test.
        let cached = router_b.route(&owner).await?;
        assert_eq!(cached.revision(), Some(1));

        let facts = || {
            let admin = admin.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*)::bigint FROM proxiima_core.memory
                      WHERE owner_id = $1 AND kind = 'fact'",
                )
                .bind(owner.into_inner())
                .fetch_one(&admin)
                .await
            }
        };
        let facts_before = facts().await?;

        // A write B admits under revision 1 parks in its commit behind the
        // job table, which the test holds.
        let mut hold = admin.begin().await?;
        sqlx::query("LOCK TABLE proxiima_core.embedding_jobs IN EXCLUSIVE MODE")
            .execute(&mut *hold)
            .await?;
        let in_flight = remember(&tools_b, "admitted under revision one");
        let fence_and_release = async {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let waiting: i64 = sqlx::query_scalar(
                        "SELECT count(*)::bigint FROM pg_stat_activity
                          WHERE datname = current_database() AND wait_event_type = 'Lock'",
                    )
                    .fetch_one(&admin)
                    .await?;
                    if waiting > 0 {
                        return Ok::<(), sqlx::Error>(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .map_err(|_| "the revision-1 write never reached its commit")??;

            *gateway_state.route.lock().expect("gateway state") = (2, "model-x", Some("model-y"));
            gateway_state
                .armed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let releasing = std::sync::atomic::AtomicBool::new(false);
            let fence = async {
                let fenced = engine_b.fence_embedding_writes_at_revision(&owner, 2).await;
                let after_release = releasing.load(std::sync::atomic::Ordering::SeqCst);
                let committed = facts().await? - facts_before;
                Ok::<_, Box<dyn std::error::Error>>((
                    fenced?
                        .done()
                        .expect("the route is at the revision the test names"),
                    after_release,
                    committed,
                ))
            };
            // The fence raises right after its authoritative lookup lands in
            // B's cache; release the earlier write only after that.
            let release = async {
                gateway_state.hit.notified().await;
                while router_b.route(&owner).await?.revision() != Some(2) {
                    tokio::task::yield_now().await;
                }
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                }
                releasing.store(true, std::sync::atomic::Ordering::SeqCst);
                hold.rollback().await?;
                Ok::<_, Box<dyn std::error::Error>>(())
            };
            let (fenced, released) = tokio::join!(fence, release);
            released?;
            fenced
        };
        let (in_flight, fenced) = tokio::join!(in_flight, fence_and_release);
        let in_flight = in_flight?;
        let (fenced_route, after_release, committed) = fenced?;
        assert_eq!(fenced_route.revision(), Some(2));
        assert!(
            after_release,
            "the fence waits while the write admitted before it is still committing"
        );
        assert_eq!(
            committed, 1,
            "the earlier write committed before the fence returned"
        );
        assert_eq!(
            job_models(in_flight).await?,
            vec!["model-x".to_owned()],
            "the earlier write queued only the revision-1 space"
        );

        // Inside B's 60 s cache TTL, a write through B queues revision 2's spaces.
        let fenced_write = remember(&tools_b, "admitted after the fence").await?;
        assert_eq!(
            job_models(fenced_write).await?,
            vec!["model-x".to_owned(), "model-y".to_owned()],
            "a write after the fence queues both spaces before B's cache expires"
        );

        let engine_a = built_a.host().engine();
        let reconciled = engine_a
            .reconcile_embeddings_for_owner_at_revision(
                &owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
                2,
            )
            .await?
            .done()
            .expect("the route is at the revision the test names");
        assert_eq!(
            reconciled.enqueued, 1,
            "the final reconcile queues model-y for the settled revision-1 write"
        );
        let drained = engine_a.drain_embedding_jobs(20).await?;
        assert_eq!(drained.failed, 0);
        let coverage = engine_a
            .embedding_coverage_at_revision(&owner, 2)
            .await?
            .done()
            .expect("the route is at the revision the test names");
        for row in &coverage {
            assert_eq!(row.counts.embedded, row.counts.embeddable, "{row:?}");
            assert_eq!(row.counts.pending + row.counts.processing, 0, "{row:?}");
        }

        // Promote model-y and purge model-x.
        *gateway_state.route.lock().expect("gateway state") = (3, "model-y", None);
        router_a.invalidate_owner(&owner);
        let purged = engine_a
            .purge_embedding_spaces_at_revision(&owner, 3)
            .await?
            .done()
            .expect("the route is at the revision the test names")
            .deleted;
        assert!(purged.vectors >= 2, "{purged:?}");
        let missing: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM proxiima_core.memory m
              WHERE m.t = ANY($1)
                AND NOT EXISTS (SELECT 1 FROM proxiima_core.embeddings e
                                 WHERE e.entity_id = m.t AND e.model_id = 'model-y')",
        )
        .bind(vec![in_flight, fenced_write])
        .fetch_one(&admin)
        .await?;
        assert_eq!(missing, 0, "no Fact is missing from model-y after the move");
        let page = call_test_model_tool(
            &tools_a,
            authz.clone(),
            owner,
            "core_search_memories",
            serde_json::json!({ "query": "fenced", "mode": "semantic", "limit": 10 }),
        )
        .await?;
        let mut found = returned_handles(&page);
        found.sort();
        let mut expected = vec![in_flight.to_string(), fenced_write.to_string()];
        expected.sort();
        assert_eq!(found, expected, "{page}");

        admin.close().await;
        held_a.release();
        held_b.release();
        built_a.shutdown().await;
        built_b.shutdown().await;
        Ok(())
    }
    .await;
    gateway.abort();
    result.expect("write fence model move test failed");
}

/// Wait until a backend waits for `owner`'s route revision lock.
async fn wait_for_route_revision_waiter(
    admin: &sqlx::PgPool,
    owner: proxiima_core::OwnerId,
) -> Result<(), sqlx::Error> {
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                   FROM pg_locks l,
                        LATERAL (SELECT hashtextextended(
                            'proxiima-embedding-route-rev:' || $1::text, 0) AS h) k
                  WHERE l.locktype = 'advisory'
                    AND NOT l.granted
                    AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
                    AND l.classid::bigint = ((k.h >> 32) & x'ffffffff'::bigint)
                    AND l.objid::bigint = (k.h & x'ffffffff'::bigint)
             )",
        )
        .bind(owner.into_inner())
        .fetch_one(admin)
        .await?;
        if waiting {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// A route gateway answering `(revision, current, next)` from its state and
/// one unit vector for every embedding input. Dropping it stops the server.
struct RouteGateway {
    route: Arc<std::sync::Mutex<(u64, &'static str, Option<&'static str>)>>,
    embed_hold: Arc<EmbedHold>,
    /// Embedding calls the gateway answered.
    embeds: Arc<std::sync::atomic::AtomicUsize>,
    /// A second axis every vector also carries once set, so the gateway's
    /// vectors differ from another gateway's.
    tilt: Arc<std::sync::atomic::AtomicUsize>,
    base_url: String,
    server: tokio::task::JoinHandle<()>,
}

/// Holds the next embedding call once armed, until released.
#[derive(Default)]
struct EmbedHold {
    armed: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl RouteGateway {
    async fn serve(revision: u64, current: &'static str) -> Self {
        let route = Arc::new(std::sync::Mutex::new((revision, current, None)));
        let route_state = Arc::clone(&route);
        let embed_hold = Arc::new(EmbedHold::default());
        let hold_state = Arc::clone(&embed_hold);
        let embeds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let embeds_state = Arc::clone(&embeds);
        let tilt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tilt_state = Arc::clone(&tilt);
        let app = axum::Router::new()
            .route(
                "/embeddings/route",
                axum::routing::get(move || {
                    let route_state = Arc::clone(&route_state);
                    async move {
                        let (rev, current, next): (u64, &str, Option<&str>) =
                            *route_state.lock().expect("gateway state");
                        let body = serde_json::json!({
                            "current": { "model_id": current, "dim": 768 },
                            "next": next.map(|model| serde_json::json!({ "model_id": model, "dim": 768 })),
                            "revision": rev,
                        });
                        (
                            axum::http::StatusCode::OK,
                            [("content-type", "application/json")],
                            body.to_string(),
                        )
                    }
                }),
            )
            .route(
                "/embeddings",
                axum::routing::post(move |raw: String| {
                    let hold_state = Arc::clone(&hold_state);
                    embeds_state.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let tilt = tilt_state.load(std::sync::atomic::Ordering::SeqCst);
                    async move {
                        if hold_state
                            .armed
                            .swap(false, std::sync::atomic::Ordering::SeqCst)
                        {
                            hold_state.entered.notify_one();
                            hold_state.release.notified().await;
                        }
                        let req: serde_json::Value =
                            serde_json::from_str(&raw).expect("embed json");
                        let count = match req.get("input") {
                            Some(serde_json::Value::Array(items)) => items.len(),
                            Some(_) => 1,
                            None => 0,
                        };
                        let mut vec = vec![0.0_f32; 768];
                        vec[0] = 1.0;
                        if tilt > 0 {
                            vec[tilt] = 1.0;
                        }
                        let data: Vec<serde_json::Value> = (0..count)
                            .map(|index| serde_json::json!({ "index": index, "embedding": vec }))
                            .collect();
                        (
                            axum::http::StatusCode::OK,
                            [("content-type", "application/json")],
                            serde_json::json!({ "data": data }).to_string(),
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind gateway");
        let addr = listener.local_addr().expect("gateway addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            route,
            embed_hold,
            embeds,
            tilt,
            base_url: format!("http://{addr}"),
            server,
        }
    }

    /// Hold the next embedding call until [`Self::release_embed`].
    fn hold_next_embed(&self) {
        self.embed_hold
            .armed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Wait until the held embedding call arrived.
    async fn embed_entered(&self) {
        self.embed_hold.entered.notified().await;
    }

    fn release_embed(&self) {
        self.embed_hold.release.notify_one();
    }

    fn embeds(&self) -> usize {
        self.embeds.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// From now on every vector also carries `axis` (1 or above).
    fn tilt(&self, axis: usize) {
        self.tilt.store(axis, std::sync::atomic::Ordering::SeqCst);
    }

    fn publish(&self, revision: u64, current: &'static str, next: Option<&'static str>) {
        *self.route.lock().expect("gateway state") = (revision, current, next);
    }

    /// A router client of this gateway whose positive cache outlives the test.
    fn router(&self) -> Result<Arc<proxiima::EmbeddingRouterClient>, proxiima::ProxiimaError> {
        Ok(Arc::new(proxiima::EmbeddingRouterClient::new(
            proxiima::EmbeddingRouterConfig::new(self.base_url.clone(), None)
                .with_cache_ttl(std::time::Duration::from_secs(60)),
        )?))
    }
}

impl Drop for RouteGateway {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// A `UnitOfWork` whose `derive_memory` future is dropped while storage runs
/// the write, the unit kept:
/// 1. `fence_embedding_writes_at_revision(&owner, 2)` waits without raising
///    the minimum: the write's transaction holds the owner's route revision
///    lock in PostgreSQL, and the unit holds the write's route guard;
/// 2. `commit` refuses, so the jobs the interrupted write queued for the
///    revision-1 space never land, and the fence records the minimum and
///    returns once the write's transaction has ended.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn an_interrupted_derived_write_holds_the_fence_and_never_commits() {
    let gateway = RouteGateway::serve(1, "model-x").await;
    let split_db = clone_split_core_db("proxiima_core_interrupted_derive")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = company_owner(Uuid::now_v7());
        let (built, worker) = HeldWorker::boot(&db_name, owner, gateway.router()?, |router| {
            Proxiima::<AgentMemoryApp>::app()
                .configure(|b| {
                    b.database_url(runtime_url.clone())
                        .store_number(0)
                        .platform_database_url(platform_url.clone())
                        .owner(owner)
                        .embedding_router(router)
                        .served_surface(proxiima_core::ServedSurface::All)
                })
                .build()
        })
        .await?;
        let engine = built.host().engine();
        let authz = host_authz(&owner, ToolScope::All);
        let admin = sqlx::PgPool::connect(&db_url(&db_name)).await?;
        let abstractions = || {
            let admin = admin.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*)::bigint FROM proxiima_core.memory
                      WHERE owner_id = $1 AND kind = 'abstraction'",
                )
                .bind(owner.into_inner())
                .fetch_one(&admin)
                .await
            }
        };
        let floor = || {
            let admin = admin.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT min_revision FROM proxiima_core.embedding_route_revisions
                      WHERE owner_id = $1",
                )
                .bind(owner.into_inner())
                .fetch_optional(&admin)
                .await
            }
        };

        let mut seed = engine.unit_of_work(&authz).await?;
        let fact = seed
            .ingest_fact(proxiima_core::FactWrite::new(
                owner,
                "interrupted-derive",
                &proxiima_core::AgentNoteV1 {
                    note_id: Uuid::now_v7(),
                    title: "interrupted derive source".into(),
                    body: "the fact an interrupted abstraction derives from".into(),
                    tags: Vec::new(),
                    idempotency_key: None,
                },
            ))
            .await?
            .memory_id;
        seed.commit().await?;

        // The derived write parks behind the job table, which the test holds.
        let mut hold = admin.begin().await?;
        sqlx::query("LOCK TABLE proxiima_core.embedding_jobs IN EXCLUSIVE MODE")
            .execute(&mut *hold)
            .await?;
        let mut unit = engine.unit_of_work(&authz).await?;
        {
            let derive = unit.derive_memory(proxiima_core::DerivedMemory::abstraction(
                proxiima_core::MemoryTarget::Series(proxiima_core::SeriesHandle::new(
                    Uuid::now_v7(),
                )),
                owner,
                "interrupted abstraction",
                proxiima_core::memory::payloads::AgentDerivationV1 {
                    title: "interrupted abstraction".into(),
                    body: "queued under revision one, then dropped".into(),
                    tags: Vec::new(),
                    idempotency_key: None,
                    model_id: "interrupted-test".into(),
                    client_name: "interrupted-test".into(),
                    client_version: "1".into(),
                },
                [fact],
                proxiima_core::DerivationIdentity::new(
                    proxiima_core::OperatorId::new(Uuid::now_v7()),
                    proxiima_core::InputContractId::new(Uuid::now_v7()),
                ),
            )?);
            tokio::pin!(derive);
            let parked = async {
                loop {
                    let waiting: i64 = sqlx::query_scalar(
                        "SELECT count(*)::bigint FROM pg_stat_activity
                          WHERE datname = current_database() AND wait_event_type = 'Lock'",
                    )
                    .fetch_one(&admin)
                    .await?;
                    if waiting > 0 {
                        return Ok::<(), sqlx::Error>(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                biased;
                written = &mut derive => {
                    return Err(format!("the derive finished behind a held job table: {written:?}").into());
                }
                parked = tokio::time::timeout(std::time::Duration::from_secs(10), parked) => {
                    parked.map_err(|_| "the derived write never reached the job table")??;
                }
            }
            // The derive future drops here, mid-write; the unit stays.
        }

        gateway.publish(2, "model-x", Some("model-y"));
        let mut fence = Box::pin(engine.fence_embedding_writes_at_revision(&owner, 2));
        // The raise waits in PostgreSQL behind the interrupted write's shared
        // route revision lock.
        tokio::select! {
            biased;
            fenced = &mut fence => {
                return Err(format!("the fence passed an interrupted write: {fenced:?}").into());
            }
            waited = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                wait_for_route_revision_waiter(&admin, owner),
            ) => {
                waited.map_err(|_| "the fence never waited on the owner's route revision lock")??;
            }
        }
        for _ in 0..16 {
            assert!(
                futures::poll!(fence.as_mut()).is_pending(),
                "the fence waits while the interrupted unit holds its write"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(
            floor().await?,
            Some(1),
            "the committed revision-1 writes raised the minimum to 1, and the fence has not \
             raised it to 2 while the write is open"
        );

        let refused = unit
            .commit()
            .await
            .expect_err("a unit interrupted mid-write never commits");
        assert!(refused.to_string().contains("interrupted"), "{refused}");
        hold.rollback().await?;
        let fenced = tokio::time::timeout(std::time::Duration::from_secs(10), fence)
            .await
            .map_err(|_| "the fence never returned after the write's transaction ended")??;
        assert_eq!(fenced.done().expect("the route is at the revision the test names").revision(), Some(2));
        assert_eq!(floor().await?, Some(2));
        assert_eq!(
            abstractions().await?,
            0,
            "nothing of the interrupted write committed"
        );

        admin.close().await;
        worker.release();
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("interrupted derived write test failed");
}

/// A vector-search cursor minted on replica A, whose 60 s route cache and
/// gateway still serve revision 7 (`model-old`), after replica B moved the
/// Owner to `model-new` at revision 8 and purged `model-old`:
/// 1. While gateway A lags at revision 7, resuming on A is retryable
///    `Unavailable`, never a terminal page from the purged space.
/// 2. Once gateway A serves revision 8, resuming on A inside its cache TTL
///    and without `invalidate_owner` rejects the cursor.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_vector_cursor_never_resumes_into_a_space_another_replica_purged() {
    let gateway_a = RouteGateway::serve(7, "model-old").await;
    let gateway_b = RouteGateway::serve(7, "model-old").await;
    let split_db = clone_split_core_db("proxiima_core_cursor_after_purge")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = company_owner(Uuid::now_v7());
        let build = |router: Arc<dyn proxiima_core::embedding::EmbeddingRouter>| {
            Proxiima::<AgentMemoryApp>::app()
                .configure(|b| {
                    b.database_url(runtime_url.clone())
                        .store_number(0)
                        .platform_database_url(platform_url.clone())
                        .owner(owner)
                        .embedding_router(router)
                        .served_surface(proxiima_core::ServedSurface::All)
                })
                .build()
        };
        let router_a = gateway_a.router()?;
        let (built_a, held_a) = HeldWorker::boot(&db_name, owner, router_a.clone(), build).await?;
        let held_b = Arc::new(HeldWorker {
            inner: gateway_b.router()?,
            held: std::sync::atomic::AtomicBool::new(false),
            parked: tokio::sync::Notify::new(),
            released: tokio::sync::Notify::new(),
        });
        let built_b = build(held_b.clone()).await?;
        tokio::time::timeout(std::time::Duration::from_mins(1), held_b.parked.notified())
            .await
            .map_err(|_| "replica B embedding worker never reconciled")?;
        let tools_a = built_a.host().core_mcp_tools();
        let engine_a = built_a.host().engine();
        let engine_b = built_b.host().engine();
        let authz = host_authz(&owner, ToolScope::All);

        for body in [
            "purged cursor one",
            "purged cursor two",
            "purged cursor three",
        ] {
            call_test_model_tool(
                &tools_a,
                authz.clone(),
                owner,
                "core_remember",
                serde_json::json!({ "title": "purged cursor", "body": body }),
            )
            .await?;
        }
        let drained = engine_a.drain_embedding_jobs(10).await?;
        assert_eq!((drained.processed, drained.failed), (3, 0));
        let search = |cursor: Option<&str>| {
            let mut args =
                serde_json::json!({ "query": "purged cursor", "mode": "semantic", "limit": 1 });
            if let Some(cursor) = cursor {
                args["cursor"] = serde_json::Value::from(cursor);
            }
            call_test_model_tool(&tools_a, authz.clone(), owner, "core_search_memories", args)
        };
        let page = search(None).await?;
        let cursor = page["next_cursor"]
            .as_str()
            .ok_or("page one leaves hits for a cursor")?
            .to_owned();

        // Replica B moves the Owner to model-new and purges model-old.
        gateway_b.publish(8, "model-new", None);
        let reconciled = engine_b
            .reconcile_embeddings_for_owner_at_revision(
                &owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
                8,
            )
            .await?
            .done()
            .expect("the route is at the revision the test names");
        assert_eq!(reconciled.enqueued, 3);
        let drained = engine_b.drain_embedding_jobs(10).await?;
        assert_eq!((drained.processed, drained.failed), (3, 0));
        let purged = engine_b
            .purge_embedding_spaces_at_revision(&owner, 8)
            .await?
            .done()
            .expect("the route is at the revision the test names")
            .deleted;
        assert_eq!(purged.vectors, 3, "{purged:?}");

        let lagging = search(Some(&cursor))
            .await
            .expect_err("a lagging gateway cannot resume into the purged space");
        assert_eq!(
            lagging.kind(),
            CoreMcpErrorKind::InvalidRequest,
            "{lagging}"
        );
        assert!(
            lagging
                .to_string()
                .contains("behind the store's cutover revision"),
            "{lagging}"
        );

        gateway_a.publish(8, "model-new", None);
        let moved = search(Some(&cursor))
            .await
            .expect_err("a cursor minted for the purged space no longer matches");
        assert_eq!(moved.kind(), CoreMcpErrorKind::InvalidInput, "{moved}");
        assert!(
            moved.to_string().contains("cursor does not match"),
            "{moved}"
        );

        held_a.release();
        held_b.release();
        built_a.shutdown().await;
        built_b.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("vector cursor after another replica's purge test failed");
}

/// Two replicas of one store and one Owner, each replica with its own route
/// gateway and a 60 s route cache, both gateways starting at the same route;
/// both background workers stay parked, so only the test drains.
struct Replicas {
    gateway_a: RouteGateway,
    gateway_b: RouteGateway,
    owner: OwnerId,
    authz: ResolvedAuthz,
    admin: sqlx::PgPool,
    built_a: proxiima::BuiltProxiima,
    built_b: proxiima::BuiltProxiima,
    held: [Arc<HeldWorker>; 2],
    _db: proxiima_pg_testkit::SplitRoleDb,
}

impl Replicas {
    async fn boot(
        prefix: &str,
        revision: u64,
        current: &'static str,
        next: Option<&'static str>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let gateway_a = RouteGateway::serve(revision, current).await;
        let gateway_b = RouteGateway::serve(revision, current).await;
        gateway_a.publish(revision, current, next);
        gateway_b.publish(revision, current, next);
        let db = clone_split_core_db(prefix).await?;
        let owner = company_owner(Uuid::now_v7());
        let (runtime_url, platform_url) =
            (db.runtime_url().to_owned(), db.platform_url().to_owned());
        let build = |router: Arc<dyn proxiima_core::embedding::EmbeddingRouter>| {
            Proxiima::<AgentMemoryApp>::app()
                .configure(|b| {
                    b.database_url(runtime_url.clone())
                        .store_number(0)
                        .platform_database_url(platform_url.clone())
                        .owner(owner)
                        .embedding_router(router)
                        .served_surface(proxiima_core::ServedSurface::All)
                })
                .build()
        };
        let (built_a, held_a) =
            HeldWorker::boot(db.name(), owner, gateway_a.router()?, build).await?;
        let held_b = Arc::new(HeldWorker {
            inner: gateway_b.router()?,
            held: std::sync::atomic::AtomicBool::new(false),
            parked: tokio::sync::Notify::new(),
            released: tokio::sync::Notify::new(),
        });
        let built_b = build(held_b.clone()).await?;
        tokio::time::timeout(std::time::Duration::from_mins(1), held_b.parked.notified())
            .await
            .map_err(|_| "replica B embedding worker never reconciled")?;
        let admin = sqlx::PgPool::connect(&db_url(db.name())).await?;
        Ok(Self {
            gateway_a,
            gateway_b,
            owner,
            authz: host_authz(&owner, ToolScope::All),
            admin,
            built_a,
            built_b,
            held: [held_a, held_b],
            _db: db,
        })
    }

    fn a(&self) -> &Arc<proxiima_core::Engine> {
        self.built_a.host().engine()
    }

    fn b(&self) -> &Arc<proxiima_core::Engine> {
        self.built_b.host().engine()
    }

    /// Remember a Fact through replica A's tools.
    async fn remember_on_a(&self, body: &str) -> Result<Uuid, CoreMcpError> {
        let remembered = call_test_model_tool(
            &self.built_a.host().core_mcp_tools(),
            self.authz.clone(),
            self.owner,
            "core_remember",
            serde_json::json!({ "title": "route floor", "body": body }),
        )
        .await?;
        Ok(remembered["handle"]
            .as_str()
            .expect("handle")
            .parse::<Uuid>()
            .expect("handle uuid"))
    }

    async fn search_on_a(&self, mode: &str) -> Result<serde_json::Value, CoreMcpError> {
        call_test_model_tool(
            &self.built_a.host().core_mcp_tools(),
            self.authz.clone(),
            self.owner,
            "core_search_memories",
            serde_json::json!({ "query": "route floor", "mode": mode, "limit": 10 }),
        )
        .await
    }

    /// `(vectors, heads, jobs)` stored for `model`.
    async fn rows(&self, model: &str) -> Result<(i64, i64, i64), sqlx::Error> {
        sqlx::query_as(
            "SELECT (SELECT count(*) FROM proxiima_core.embeddings WHERE model_id = $1),
                    (SELECT count(*) FROM proxiima_core.embedding_heads WHERE model_id = $1),
                    (SELECT count(*) FROM proxiima_core.embedding_jobs WHERE model_id = $1)",
        )
        .bind(model)
        .fetch_one(&self.admin)
        .await
    }

    async fn floor(&self) -> Result<Option<i64>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT min_revision FROM proxiima_core.embedding_route_revisions WHERE owner_id = $1",
        )
        .bind(self.owner.into_inner())
        .fetch_optional(&self.admin)
        .await
    }

    /// Replica B moves the Owner to `model` alone at `revision`: reconcile,
    /// drain, purge.
    async fn move_on_b(
        &self,
        revision: u64,
        model: &'static str,
    ) -> Result<proxiima_core::EmbeddingPurgeOutcome, Box<dyn std::error::Error>> {
        self.gateway_b.publish(revision, model, None);
        self.b()
            .reconcile_embeddings_for_owner_at_revision(
                &self.owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
                revision,
            )
            .await?
            .done()
            .expect("the route is at the revision the test names");
        let drained = self.b().drain_embedding_jobs(20).await?;
        assert_eq!(drained.failed, 0, "{drained:?}");
        Ok(self
            .b()
            .purge_embedding_spaces_at_revision(&self.owner, revision)
            .await?
            .done()
            .expect("the route is at the revision the test names")
            .deleted)
    }

    async fn finish(self) {
        self.admin.close().await;
        for held in &self.held {
            held.release();
        }
        self.built_a.shutdown().await;
        self.built_b.shutdown().await;
    }
}

/// A purge retried by a cold replica whose gateway still serves revision 2
/// (`model-b`), after replica B moved the Owner on to `model-c` at revision
/// 3 and purged: the batch refuses with `RouteRevisionStale` and deletes nothing of
/// `model-c`, its vectors, heads, or a job still queued.
#[tokio::test]
async fn a_purge_below_the_stored_minimum_revision_deletes_nothing() {
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let replicas = Replicas::boot("proxiima_core_stale_purge", 1, "model-a", None).await?;
        replicas.remember_on_a("purge floor one").await?;
        replicas.a().drain_embedding_jobs(10).await?;
        replicas.move_on_b(2, "model-b").await?;
        replicas.move_on_b(3, "model-c").await?;
        let queued = call_test_model_tool(
            &replicas.built_b.host().core_mcp_tools(),
            replicas.authz.clone(),
            replicas.owner,
            "core_remember",
            serde_json::json!({ "title": "route floor", "body": "queued on model-c" }),
        )
        .await?;
        assert!(queued["handle"].is_string());
        let before = replicas.rows("model-c").await?;
        assert_eq!(
            before,
            (1, 1, 1),
            "model-c holds a vector, a head and a job"
        );
        assert_eq!(replicas.floor().await?, Some(3));

        replicas.gateway_a.publish(2, "model-b", None);
        let moved = replicas
            .a()
            .purge_embedding_spaces_at_revision(&replicas.owner, 2)
            .await
            .expect("a purge at revision 2 below the stored minimum 3");
        assert!(
            matches!(moved, proxiima_core::AtRevision::RouteMoved),
            "{moved:?}"
        );
        assert_eq!(replicas.rows("model-c").await?, before, "model-c is intact");
        assert_eq!(replicas.floor().await?, Some(3));
        replicas.finish().await;
        Ok(())
    })
    .await;
    result.expect("stale purge test failed");
}

/// An Owner with one head embedded in `current` (`model-a`) and missing
/// from `next` (`model-b`): a reconcile at revision 2 with `IncludeStale`
/// and a budget of one fills `next` instead of refreshing the covered
/// `current` head, so the move completes, and a `MissingOnly` pass then
/// enqueues nothing. That reconcile raised the stored minimum to 2: replica
/// A, whose gateway still serves revision 1, is refused coverage and
/// reconcile at revision 1 with `RouteRevisionStale`, as storage refuses.
#[tokio::test]
async fn a_bounded_stale_reconcile_fills_next_first_and_a_lagging_gateway_is_stale() {
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let replicas = Replicas::boot("proxiima_core_reconcile_next", 1, "model-a", None).await?;
        let owner = replicas.owner;
        replicas.remember_on_a("covered in current").await?;
        let drained = replicas.a().drain_embedding_jobs(10).await?;
        assert_eq!((drained.processed, drained.failed), (1, 0));

        replicas.gateway_b.publish(2, "model-a", Some("model-b"));
        let reconciled = replicas
            .b()
            .reconcile_embeddings_for_owner_at_revision(
                &owner,
                proxiima_core::EmbeddingReconcileScope::IncludeStale,
                Some(1),
                2,
            )
            .await?
            .done()
            .expect("the route is at the revision the test names");
        assert_eq!((reconciled.scanned, reconciled.enqueued), (1, 1));
        assert_eq!(
            replicas.rows("model-a").await?,
            (1, 1, 0),
            "current untouched"
        );
        assert_eq!(replicas.rows("model-b").await?, (0, 0, 1), "next queued");
        let drained = replicas.b().drain_embedding_jobs(10).await?;
        assert_eq!((drained.processed, drained.failed), (1, 0));
        let coverage = replicas
            .b()
            .embedding_coverage_at_revision(&owner, 2)
            .await?
            .done()
            .expect("the route is at the revision the test names");
        let next = coverage
            .iter()
            .find(|entry| entry.role == proxiima_core::EmbeddingSpaceRole::Next)
            .ok_or("next space listed")?;
        assert!(next.counts.every_head_embedded(), "{next:?}");
        let settled = replicas
            .b()
            .reconcile_embeddings_for_owner_at_revision(
                &owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(1),
                2,
            )
            .await?
            .done()
            .expect("the route is at the revision the test names");
        assert_eq!(settled.enqueued, 0);
        assert_eq!(replicas.floor().await?, Some(2));

        let coverage = replicas
            .a()
            .embedding_coverage_at_revision(&owner, 1)
            .await
            .expect("gateway A serves revision 1 below the stored minimum 2");
        assert!(
            matches!(coverage, proxiima_core::AtRevision::RouteMoved),
            "{coverage:?}"
        );
        let reconcile = replicas
            .a()
            .reconcile_embeddings_for_owner_at_revision(
                &owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
                1,
            )
            .await
            .expect("gateway A serves revision 1 below the stored minimum 2");
        assert!(
            matches!(reconcile, proxiima_core::AtRevision::RouteMoved),
            "{reconcile:?}"
        );
        replicas.finish().await;
        Ok(())
    })
    .await;
    result.expect("bounded stale reconcile test failed");
}

/// Wait until a backend waits for the advisory lock `key`.
async fn wait_for_advisory_waiter(admin: &sqlx::PgPool, key: i64) -> Result<(), sqlx::Error> {
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_locks
                  WHERE locktype = 'advisory' AND NOT granted
                    AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                    AND classid::bigint = (($1 >> 32) & x'ffffffff'::bigint)
                    AND objid::bigint = ($1 & x'ffffffff'::bigint)
             )",
        )
        .bind(key)
        .fetch_one(admin)
        .await?;
        if waiting {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// A write whose COMMIT a deferred trigger holds in PostgreSQL, the Rust
/// commit future dropped: `fence_embedding_writes_at_revision(&owner, 2)`
/// waits until PostgreSQL settles the transaction, and the final reconcile
/// at revision 2 sees the committed row.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_fence_waits_for_a_commit_its_caller_abandoned() {
    const COMMIT_GATE: i64 = 727_242;
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let replicas = Replicas::boot("proxiima_core_abandoned_commit", 1, "model-x", None).await?;
        let owner = replicas.owner;
        sqlx::query(
            "CREATE FUNCTION proxiima_core.test_commit_gate() RETURNS trigger
             LANGUAGE plpgsql AS $$
             BEGIN PERFORM pg_advisory_xact_lock_shared(727242); RETURN NULL; END $$",
        )
        .execute(&replicas.admin)
        .await?;
        sqlx::query(
            "CREATE CONSTRAINT TRIGGER test_commit_gate
               AFTER INSERT ON proxiima_core.embedding_jobs
               DEFERRABLE INITIALLY DEFERRED
               FOR EACH ROW EXECUTE FUNCTION proxiima_core.test_commit_gate()",
        )
        .execute(&replicas.admin)
        .await?;
        let mut gate = replicas.admin.acquire().await?;
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(COMMIT_GATE)
            .execute(&mut *gate)
            .await?;

        let mut unit = replicas.a().unit_of_work(&replicas.authz).await?;
        let fact = unit
            .ingest_fact(proxiima_core::FactWrite::new(
                owner,
                "abandoned-commit",
                &proxiima_core::AgentNoteV1 {
                    note_id: Uuid::now_v7(),
                    title: "abandoned commit".into(),
                    body: "committed after its caller left".into(),
                    tags: Vec::new(),
                    idempotency_key: None,
                },
            ))
            .await?
            .memory_id;
        {
            let commit = unit.commit();
            tokio::pin!(commit);
            tokio::select! {
                biased;
                committed = &mut commit => {
                    return Err(format!("the commit passed a held trigger: {committed:?}").into());
                }
                parked = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    wait_for_advisory_waiter(&replicas.admin, COMMIT_GATE),
                ) => {
                    parked.map_err(|_| "the commit never reached its deferred trigger")??;
                }
            }
            // The commit future drops here; PostgreSQL still runs the COMMIT.
        }

        replicas.gateway_a.publish(2, "model-x", Some("model-y"));
        let mut fence = Box::pin(replicas.a().fence_embedding_writes_at_revision(&owner, 2));
        tokio::select! {
            biased;
            fenced = &mut fence => {
                return Err(format!("the fence passed an unsettled commit: {fenced:?}").into());
            }
            waited = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                wait_for_route_revision_waiter(&replicas.admin, owner),
            ) => {
                waited.map_err(|_| "the fence never waited on the route revision lock")??;
            }
        }
        assert_eq!(
            replicas.floor().await?,
            None,
            "no minimum while the COMMIT runs"
        );

        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(COMMIT_GATE)
            .execute(&mut *gate)
            .await?;
        let fenced = tokio::time::timeout(std::time::Duration::from_secs(10), fence)
            .await
            .map_err(|_| "the fence never returned after the COMMIT settled")??;
        assert_eq!(
            fenced
                .done()
                .expect("the route is at the revision the test names")
                .revision(),
            Some(2)
        );
        assert_eq!(replicas.floor().await?, Some(2));
        let reconciled = replicas
            .a()
            .reconcile_embeddings_for_owner_at_revision(
                &owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
                2,
            )
            .await?
            .done()
            .expect("the route is at the revision the test names");
        assert_eq!(
            reconciled.enqueued, 1,
            "the final reconcile queues model-y for the abandoned commit's Fact {fact:?}"
        );
        drop(gate);
        replicas.finish().await;
        Ok(())
    })
    .await;
    result.expect("abandoned commit fence test failed");
}

/// A `UnitOfWork` on replica A writes under revision 2 (`model-x`,
/// `model-y`) and stays open while replica B moves to revision 3
/// (`model-y`): B's fence and purge wait in PostgreSQL until the unit
/// commits, and the purge then leaves no `model-x` job behind.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn an_open_unit_holds_the_cutover_until_it_commits() {
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let replicas =
            Replicas::boot("proxiima_core_open_unit_cutover", 2, "model-x", Some("model-y"))
                .await?;
        let owner = replicas.owner;
        let mut unit = replicas.a().unit_of_work(&replicas.authz).await?;
        unit.ingest_fact(proxiima_core::FactWrite::new(
            owner,
            "open-unit",
            &proxiima_core::AgentNoteV1 {
                note_id: Uuid::now_v7(),
                title: "open unit".into(),
                body: "written under revision two".into(),
                tags: Vec::new(),
                idempotency_key: None,
            },
        ))
        .await?;

        replicas.gateway_b.publish(3, "model-y", None);
        let mut fence = Box::pin(replicas.b().fence_embedding_writes_at_revision(&owner, 3));
        let mut purge = Box::pin(replicas.b().purge_embedding_spaces_at_revision(&owner, 3));
        let both_wait = async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*)::bigint FROM pg_locks
                      WHERE locktype = 'advisory' AND NOT granted
                        AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
                )
                .fetch_one(&replicas.admin)
                .await?;
                if waiting >= 2 {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            biased;
            fenced = &mut fence => {
                return Err(format!("the fence passed an open unit: {fenced:?}").into());
            }
            purged = &mut purge => {
                return Err(format!("the purge passed an open unit: {purged:?}").into());
            }
            waited = tokio::time::timeout(std::time::Duration::from_secs(10), both_wait) => {
                waited.map_err(|_| "the fence and the purge never waited on the open unit")??;
            }
        }
        assert_eq!(replicas.floor().await?, None, "no minimum while the unit is open");

        unit.commit().await?;
        let (fenced, purged) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            futures::future::join(fence, purge),
        )
        .await
        .map_err(|_| "the cutover never ran after the unit committed")?;
        assert_eq!(fenced?.done().expect("the route is at the revision the test names").revision(), Some(3));
        let purged = purged?.done().expect("the route is at the revision the test names").deleted;
        assert_eq!(purged.jobs, 1, "{purged:?}");
        assert_eq!(replicas.floor().await?, Some(3));
        assert_eq!(
            replicas.rows("model-x").await?,
            (0, 0, 0),
            "no model-x job outlives the purge"
        );
        assert_eq!(replicas.rows("model-y").await?.2, 1, "model-y keeps its job");
        replicas.finish().await;
        Ok(())
    })
    .await;
    result.expect("open unit cutover test failed");
}

/// Replica A's gateway lags at revision 7 (`model-old`) after replica B
/// moved the Owner to `model-new` at revision 8 and purged `model-old`:
/// `ensure_fact_embedding`, a routed `reconcile_embeddings` and a write on
/// A refuse or skip the Owner and leave nothing in `model-old`; once A's
/// gateway serves revision 8, inside A's cache TTL, all three work.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_lagging_replica_writes_nothing_into_a_purged_space() {
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let replicas = Replicas::boot("proxiima_core_lagging_writer", 7, "model-old", None).await?;
        let owner = replicas.owner;
        let fact = replicas.remember_on_a("lagging writer").await?;
        replicas.a().drain_embedding_jobs(10).await?;
        replicas.move_on_b(8, "model-new").await?;
        assert_eq!(replicas.rows("model-old").await?, (0, 0, 0));

        let ensured = replicas
            .a()
            .ensure_fact_embedding(&owner, MemoryId::new(fact))
            .await
            .expect_err("a lagging route cannot embed below the minimum revision");
        assert!(
            matches!(ensured, proxiima_core::StorageError::RouteRevisionStale(_)),
            "{ensured:?}"
        );
        let reconciled = replicas
            .a()
            .reconcile_embeddings(
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
            )
            .await?;
        assert_eq!(
            reconciled.enqueued, 0,
            "a lagging Owner is skipped: {reconciled:?}"
        );
        let written = replicas
            .remember_on_a("lagging write")
            .await
            .expect_err("a lagging route cannot queue below the minimum revision");
        assert!(
            written
                .to_string()
                .contains("lags this owner's minimum revision"),
            "{written}"
        );
        assert_eq!(
            replicas.rows("model-old").await?,
            (0, 0, 0),
            "nothing reaches the purged space"
        );

        replicas.gateway_a.publish(8, "model-new", None);
        replicas
            .a()
            .ensure_fact_embedding(&owner, MemoryId::new(fact))
            .await?;
        replicas
            .a()
            .reconcile_embeddings(
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
            )
            .await?;
        replicas.remember_on_a("caught up write").await?;
        assert_eq!(replicas.rows("model-old").await?, (0, 0, 0));
        assert_eq!(
            replicas.rows("model-new").await?.2,
            1,
            "the new write queues model-new"
        );
        replicas.finish().await;
        Ok(())
    })
    .await;
    result.expect("lagging writer test failed");
}

/// Embeddings computed on replica A under revision 7 (`model-old`) that
/// finish only after replica B moved to revision 8 and purged `model-old`:
/// neither `ensure_fact_embedding` nor a drain stores them, and a later
/// drain with A's stale cache leaves B's job queued.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_slow_embedding_never_lands_in_a_purged_space() {
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let replicas = Replicas::boot("proxiima_core_slow_embed", 7, "model-old", None).await?;
        let owner = replicas.owner;
        let fact = replicas.remember_on_a("slow embed").await?;
        assert_eq!(replicas.rows("model-old").await?, (0, 0, 1));

        // A drain claims the job and embeds slowly; B cuts over meanwhile.
        replicas.gateway_a.hold_next_embed();
        let cut_over = async {
            replicas.gateway_a.embed_entered().await;
            let moved = replicas.move_on_b(8, "model-new").await;
            replicas.gateway_a.release_embed();
            moved
        };
        let (drained, moved) = tokio::join!(replicas.a().drain_embedding_jobs(10), cut_over);
        moved?;
        let drained = drained?;
        assert_eq!(drained.failed, 0, "{drained:?}");
        assert_eq!(
            (
                replicas.rows("model-old").await?.0,
                replicas.rows("model-old").await?.1
            ),
            (0, 0),
            "the slow drain stores nothing in model-old"
        );

        // The same for an embedding of one Fact on demand.
        replicas.gateway_a.hold_next_embed();
        let raise = async {
            replicas.gateway_a.embed_entered().await;
            replicas.gateway_b.publish(9, "model-new", None);
            let raised = replicas
                .b()
                .purge_embedding_spaces_at_revision(&owner, 9)
                .await;
            replicas.gateway_a.release_embed();
            raised
        };
        replicas.gateway_a.publish(8, "model-new", None);
        replicas
            .a()
            .fence_embedding_writes_at_revision(&owner, 8)
            .await?
            .done()
            .expect("the route is at the revision the test names");
        let (ensured, raised) = tokio::join!(
            replicas
                .a()
                .ensure_fact_embedding(&owner, MemoryId::new(fact)),
            raise
        );
        raised?
            .done()
            .expect("the route is at the revision the test names");
        let ensured = ensured.expect_err("an embedding computed at revision 8 lands below 9");
        assert!(
            matches!(ensured, proxiima_core::StorageError::RouteRevisionStale(_)),
            "{ensured:?}"
        );

        // A stale cache at revision 8 drains nothing of B's revision-9 job.
        let queued = call_test_model_tool(
            &replicas.built_b.host().core_mcp_tools(),
            replicas.authz.clone(),
            owner,
            "core_remember",
            serde_json::json!({ "title": "route floor", "body": "queued at revision nine" }),
        )
        .await?;
        assert!(queued["handle"].is_string());
        let before = replicas.rows("model-new").await?;
        let stale = replicas.a().drain_embedding_jobs(10).await?;
        assert_eq!((stale.processed, stale.failed), (0, 0), "{stale:?}");
        assert_eq!(
            replicas.rows("model-new").await?,
            before,
            "the job stays queued for a replica at the minimum revision"
        );
        assert_eq!(replicas.rows("model-old").await?, (0, 0, 0));
        replicas.finish().await;
        Ok(())
    })
    .await;
    result.expect("slow embedding test failed");
}

/// Page-1 search on replica A, whose gateway lags at revision 7
/// (`model-old`), after replica B moved to `model-new` at revision 8 and
/// purged `model-old`: semantic search is `Unavailable` instead of an empty
/// page from the purged space, hybrid search answers lexically, and once A's
/// gateway serves revision 8, inside A's cache TTL, semantic search finds
/// the Owner's Facts in `model-new`.
#[tokio::test]
async fn page_one_search_never_reads_a_purged_space() {
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let replicas = Replicas::boot("proxiima_core_lagging_search", 7, "model-old", None).await?;
        let mut expected = vec![
            replicas.remember_on_a("route floor one").await?.to_string(),
            replicas.remember_on_a("route floor two").await?.to_string(),
        ];
        expected.sort();
        replicas.a().drain_embedding_jobs(10).await?;
        let mut found = returned_handles(&replicas.search_on_a("semantic").await?);
        found.sort();
        assert_eq!(found, expected, "A searches model-old before the move");
        replicas.move_on_b(8, "model-new").await?;

        let semantic = replicas
            .search_on_a("semantic")
            .await
            .expect_err("a lagging route has no semantic arm");
        assert_eq!(
            semantic.kind(),
            CoreMcpErrorKind::InvalidRequest,
            "{semantic}"
        );
        assert!(
            semantic.to_string().contains("semantic search unavailable"),
            "{semantic}"
        );
        let mut lexical = returned_handles(&replicas.search_on_a("hybrid").await?);
        lexical.sort();
        assert_eq!(
            lexical, expected,
            "hybrid search falls back to lexical hits"
        );

        replicas.gateway_a.publish(8, "model-new", None);
        let mut moved = returned_handles(&replicas.search_on_a("semantic").await?);
        moved.sort();
        assert_eq!(
            moved, expected,
            "A searches model-new once its gateway catches up"
        );
        replicas.finish().await;
        Ok(())
    })
    .await;
    result.expect("lagging search test failed");
}

/// Searches on replica A, routed at revision 7 (`model-old`) before another
/// replica's move to revision 8 committed, whose reads reach PostgreSQL only
/// after that move raised the minimum and purged `model-old`: a vector-cursor
/// continuation and a page-one semantic search are `Unavailable` instead of an
/// empty page from the purged space, and page-one hybrid search answers
/// lexically.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_search_routed_before_a_purge_never_reads_the_purged_space() {
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let replicas =
            Replicas::boot("proxiima_core_search_held_purge", 7, "model-old", None).await?;
        let owner = replicas.owner;
        let mut expected = Vec::new();
        for body in ["route floor one", "route floor two", "route floor three"] {
            expected.push(replicas.remember_on_a(body).await?.to_string());
        }
        expected.sort();
        replicas.a().drain_embedding_jobs(10).await?;
        let tools = replicas.built_a.host().core_mcp_tools();
        let search = |args: serde_json::Value| {
            call_test_model_tool(
                &tools,
                replicas.authz.clone(),
                owner,
                "core_search_memories",
                args,
            )
        };
        let page = search(serde_json::json!({
            "query": "route floor", "mode": "semantic", "limit": 1
        }))
        .await?;
        let cursor = page["next_cursor"]
            .as_str()
            .ok_or("page one leaves hits for a cursor")?
            .to_owned();

        // The move to revision 8 holds the route revision lock while three
        // searches, routed at revision 7, wait on it in PostgreSQL; it then
        // raises the minimum and purges model-old before it commits.
        let mut cut_over = replicas.admin.begin().await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(
                 hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0))",
        )
        .bind(owner.into_inner())
        .execute(&mut *cut_over)
        .await?;
        let move_while_searches_wait = async {
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                loop {
                    let waiting: i64 = sqlx::query_scalar(
                        "SELECT count(*)::bigint
                           FROM pg_locks l,
                                LATERAL (SELECT hashtextextended(
                                    'proxiima-embedding-route-rev:' || $1::text, 0) AS h) k
                          WHERE l.locktype = 'advisory' AND NOT l.granted
                            AND l.database = (SELECT oid FROM pg_database
                                               WHERE datname = current_database())
                            AND l.classid::bigint = ((k.h >> 32) & x'ffffffff'::bigint)
                            AND l.objid::bigint = (k.h & x'ffffffff'::bigint)",
                    )
                    .bind(owner.into_inner())
                    .fetch_one(&replicas.admin)
                    .await?;
                    if waiting >= 3 {
                        return Ok::<(), sqlx::Error>(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .map_err(|_| "the searches never waited on the route revision lock")??;
            sqlx::query(
                "INSERT INTO proxiima_core.embedding_route_revisions (owner_id, min_revision)
                 VALUES ($1, 8)
                 ON CONFLICT (owner_id) DO UPDATE SET min_revision = 8",
            )
            .bind(owner.into_inner())
            .execute(&mut *cut_over)
            .await?;
            sqlx::query(
                "DELETE FROM proxiima_core.embeddings WHERE owner_id = $1 AND model_id = 'model-old'",
            )
            .bind(owner.into_inner())
            .execute(&mut *cut_over)
            .await?;
            sqlx::query(
                "DELETE FROM proxiima_core.embedding_heads
                  WHERE owner_id = $1 AND model_id = 'model-old'",
            )
            .bind(owner.into_inner())
            .execute(&mut *cut_over)
            .await?;
            cut_over.commit().await?;
            Ok::<(), Box<dyn std::error::Error>>(())
        };
        let (resumed, semantic, hybrid, moved) = tokio::join!(
            search(serde_json::json!({
                "query": "route floor", "mode": "semantic", "limit": 1, "cursor": cursor
            })),
            search(serde_json::json!({ "query": "route floor", "mode": "semantic", "limit": 10 })),
            search(serde_json::json!({ "query": "route floor", "mode": "hybrid", "limit": 10 })),
            move_while_searches_wait,
        );
        moved?;
        assert_eq!(
            replicas.rows("model-old").await?.0,
            0,
            "model-old is purged"
        );
        for (refused, what) in [(resumed, "the continuation"), (semantic, "page one")] {
            let refused = refused.expect_err("a search routed below the minimum reads nothing");
            assert_eq!(
                refused.kind(),
                CoreMcpErrorKind::InvalidRequest,
                "{what}: {refused}"
            );
            assert!(
                refused
                    .to_string()
                    .contains("embedding route moved while searching"),
                "{what}: {refused}"
            );
        }
        let hybrid = hybrid?;
        assert_eq!(hybrid["degraded_to_lexical"], true, "{hybrid}");
        let mut lexical = returned_handles(&hybrid);
        lexical.sort();
        assert_eq!(lexical, expected, "hybrid search answers lexically");
        replicas.finish().await;
        Ok(())
    })
    .await;
    result.expect("search routed before a purge test failed");
}

/// Alias space keys a host's owner resolver maps to another Owner.
static RECALL_ALIASES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<OwnerId, OwnerId>>,
> = std::sync::LazyLock::new(Default::default);

/// Resolves each registered alias to its Owner and every other Owner to
/// itself.
#[derive(Debug)]
struct RecallAliasResolver;

impl proxiima::spiice::OwnerResolver for RecallAliasResolver {
    fn resolve(
        &self,
        _authz: &proxiima::spiice::ShownContext<'_>,
        requested: &OwnerId,
    ) -> Result<OwnerId, proxiima::ProtocolError> {
        let aliases = RECALL_ALIASES.lock().expect("aliases");
        Ok(aliases.get(requested).copied().unwrap_or(*requested))
    }
}

struct RecallAliasApp;

impl SpiiceBundle for RecallAliasApp {
    fn register(registry: &mut SpiiceRegistry) -> Result<(), proxiima_core::SpiiceRegistryError> {
        registry.try_set_owner_resolver(Arc::new(RecallAliasResolver))
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for RecallAliasApp {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "recall-alias",
            title: "Recall alias",
            version: "1",
        }
    }
}

/// `core_recall` routes the Owner its space resolves to and reads its vectors
/// at the route's revision:
/// 1. fenced at revision 7 with the gateway at 7, the question leg is hybrid
///    (`degraded_to_lexical == false`), through the Owner's own space and
///    through an alias the host resolves to it;
/// 2. routed at 7 while another replica's move raises the minimum to 8 before
///    the vector read reaches PostgreSQL, storage refuses the vector read and
///    recall answers lexically;
/// 3. with the gateway lagging the minimum, recall answers lexically.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn recall_routes_the_resolved_owner_at_its_route_revision() {
    let gateway = RouteGateway::serve(6, "model-old").await;
    let split_db = clone_split_core_db("proxiima_core_recall_route_revision")
        .await
        .expect("PG required for tests");
    let db_name = split_db.name().to_owned();
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );

    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let owner = company_owner(Uuid::now_v7());
        let alias = OwnerId::from(GroupId::new(Uuid::now_v7()));
        RECALL_ALIASES.lock().expect("aliases").insert(alias, owner);
        let (built, held) = HeldWorker::boot(&db_name, owner, gateway.router()?, |router| {
            Proxiima::<(AgentMemoryApp, RecallAliasApp)>::app()
                .configure(|b| {
                    b.database_url(runtime_url.clone())
                        .store_number(0)
                        .platform_database_url(platform_url.clone())
                        .owner(owner)
                        .embedding_router(router)
                        .served_surface(proxiima_core::ServedSurface::All)
                })
                .build()
        })
        .await?;
        let admin = sqlx::PgPool::connect(&db_url(&db_name)).await?;
        let tools = built.host().core_mcp_tools();
        let engine = built.host().engine();
        let authz = verified(
            AuthzContext::for_subject_with_role(
                owner.as_user(),
                [(alias, Role::admin())],
                AuthPath::HostBearer,
            )
            .with_tool_scope(ToolScope::All),
        );
        let mut expected = Vec::new();
        for body in ["recall floor one", "recall floor two"] {
            let remembered = call_test_model_tool(
                &tools,
                authz.clone(),
                owner,
                "core_remember",
                serde_json::json!({ "title": "recall floor", "body": body }),
            )
            .await?;
            expected.push(remembered["handle"].as_str().ok_or("handle")?.to_owned());
        }
        expected.sort();
        call_test_model_tool(
            &tools,
            authz.clone(),
            owner,
            "core_record_utterance",
            serde_json::json!({ "conversation_id": "codex/floor", "speaker": "user",
                "text": "the recall floor is oak" }),
        )
        .await?;
        let drained = engine.drain_embedding_jobs(10).await?;
        assert_eq!((drained.processed, drained.failed), (3, 0));
        gateway.publish(7, "model-old", None);
        engine
            .fence_embedding_writes_at_revision(&owner, 7)
            .await?
            .done()
            .expect("the route is at the revision the test names");

        let recall = |space: Option<OwnerId>| {
            let mut args = serde_json::json!({ "query": "recall floor" });
            if let Some(space) = space {
                args["space"] = serde_json::Value::from(space.into_inner().to_string());
            }
            call_test_model_tool(&tools, authz.clone(), owner, "core_recall", args)
        };
        let recalled = |packet: &serde_json::Value| {
            let mut handles: Vec<String> = packet["sketches"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|sketch| sketch["handle"].as_str().map(str::to_owned))
                .collect();
            handles.sort();
            handles
        };
        for space in [None, Some(alias)] {
            let packet = recall(space).await?;
            assert_eq!(packet["degraded_to_lexical"], false, "{space:?}: {packet}");
            assert_eq!(recalled(&packet), expected, "{space:?}: {packet}");
            // A turn names the space it is in, as a sketch does, and not the
            // alias it was asked for by.
            assert_eq!(
                packet["conversations"]["turns"][0]["space"], packet["sketches"][0]["space"],
                "{space:?}: {packet}"
            );
        }

        // Another replica's move to revision 8 holds the route revision lock
        // while recall, routed at 7, waits on it in PostgreSQL.
        let mut cut_over = admin.begin().await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(
                 hashtextextended('proxiima-embedding-route-rev:' || $1::text, 0))",
        )
        .bind(owner.into_inner())
        .execute(&mut *cut_over)
        .await?;
        let move_while_recall_waits = async {
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                wait_for_route_revision_waiter(&admin, owner),
            )
            .await
            .map_err(|_| "recall never waited on the route revision lock")??;
            sqlx::query(
                "UPDATE proxiima_core.embedding_route_revisions SET min_revision = 8
                  WHERE owner_id = $1",
            )
            .bind(owner.into_inner())
            .execute(&mut *cut_over)
            .await?;
            cut_over.commit().await?;
            Ok::<(), Box<dyn std::error::Error>>(())
        };
        let (raced, moved) = tokio::join!(recall(Some(alias)), move_while_recall_waits);
        moved?;
        let raced = raced?;
        assert_eq!(raced["degraded_to_lexical"], true, "{raced}");
        assert_eq!(recalled(&raced), expected, "recall answers lexically");

        // The gateway still serves revision 7, below the minimum 8.
        let lagging = recall(None).await?;
        assert_eq!(lagging["degraded_to_lexical"], true, "{lagging}");
        assert_eq!(recalled(&lagging), expected, "recall answers lexically");

        RECALL_ALIASES.lock().expect("aliases").remove(&alias);
        admin.close().await;
        held.release();
        built.shutdown().await;
        Ok(())
    })
    .await;
    result.expect("recall route revision test failed");
}

/// A question about a space the host resolves to another finds that one's
/// Goals, as it finds its memories.
#[tokio::test]
async fn a_recall_finds_the_goals_of_the_resolved_owner() {
    let split_db = clone_split_core_db("proxiima_core_recall_alias_goals")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = company_owner(Uuid::now_v7());
        let alias = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let other = OwnerId::from(GroupId::new(Uuid::now_v7()));
        RECALL_ALIASES.lock().expect("aliases").insert(alias, owner);
        let built = Proxiima::<(AgentMemoryApp, RecallAliasApp)>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url().to_owned())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = verified(
            AuthzContext::for_subject_with_role(
                owner.as_user(),
                [(alias, Role::admin()), (other, Role::admin())],
                AuthPath::HostBearer,
            )
            .with_tool_scope(ToolScope::All),
        );
        let authz = super::stored(split_db.name(), authz).await?;
        let call = |tool: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), owner, tool, args)
        };
        let note = serde_json::json!({ "title": "gate", "body": "the gate squeaks" });
        let note = call("core_remember", note).await?;
        let set = |space: String| {
            serde_json::json!({ "action": "set", "schema_id": "core/simple-text-v1",
                "title": "mend the gate", "text": "before winter", "space": space })
        };
        let goal = call("core_goal", set("current".into())).await?;
        call("core_goal", set(other.into_inner().to_string())).await?;
        let asked = serde_json::json!({ "query": "gate", "space": alias.into_inner().to_string() });
        let recalled = call("core_recall", asked).await?;
        let shown: Vec<_> = recalled["sketches"]
            .as_array()
            .ok_or("sketches")?
            .iter()
            .map(|sketch| &sketch["handle"])
            .collect();
        assert_eq!(shown, [&note["handle"], &goal["handle"]], "{recalled}");
        RECALL_ALIASES.lock().expect("aliases").remove(&alias);
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("recall of an alias's goals failed");
}

impl Replicas {
    /// One `semantic` page of replica A's search for "route floor", one hit
    /// per page.
    async fn page_on_a(&self, cursor: Option<&str>) -> Result<serde_json::Value, CoreMcpError> {
        self.page_on(&self.built_a, cursor).await
    }

    /// [`Self::page_on_a`] on `replica`.
    async fn page_on(
        &self,
        replica: &proxiima::BuiltProxiima,
        cursor: Option<&str>,
    ) -> Result<serde_json::Value, CoreMcpError> {
        let mut args =
            serde_json::json!({ "query": "route floor", "mode": "semantic", "limit": 1 });
        if let Some(cursor) = cursor {
            args["cursor"] = serde_json::Value::from(cursor);
        }
        call_test_model_tool(
            &replica.host().core_mcp_tools(),
            self.authz.clone(),
            self.owner,
            "core_search_memories",
            args,
        )
        .await
    }

    /// Replica A moves the Owner to `model` alone at `revision`: reconcile,
    /// drain, purge.
    async fn move_on_a(
        &self,
        revision: u64,
        model: &'static str,
    ) -> Result<proxiima_core::EmbeddingPurgeOutcome, Box<dyn std::error::Error>> {
        self.gateway_a.publish(revision, model, None);
        self.a()
            .reconcile_embeddings_for_owner_at_revision(
                &self.owner,
                proxiima_core::EmbeddingReconcileScope::MissingOnly,
                Some(10),
                revision,
            )
            .await?
            .done()
            .expect("the route is at the revision the test names");
        let drained = self.a().drain_embedding_jobs(20).await?;
        assert_eq!(drained.failed, 0, "{drained:?}");
        Ok(self
            .a()
            .purge_embedding_spaces_at_revision(&self.owner, revision)
            .await?
            .done()
            .expect("the route is at the revision the test names")
            .deleted)
    }
}

/// A vector search pages across replicas: page one runs on replica A, and
/// replica B, over the same store, continues it from the plan A stored,
/// with page one's exact query vectors and no query embedding of its own,
/// and A continues B's cursor in turn. A plan the store no longer keeps,
/// expired or evicted, answers that the cursor expired on either replica.
#[tokio::test]
async fn a_vector_search_continues_on_another_replica() {
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let replicas = Replicas::boot("proxiima_core_cursor_replicas", 1, "model-a", None).await?;
        for body in ["replica page one", "replica page two", "replica page three"] {
            replicas.remember_on_a(body).await?;
        }
        let drained = replicas.a().drain_embedding_jobs(10).await?;
        assert_eq!((drained.processed, drained.failed), (3, 0));
        // Each hit with its score's bits: a page scored with another query
        // vector differs from the unpaged search.
        let hit = |page: &serde_json::Value| -> Vec<(String, u64)> {
            page["memories"]
                .as_array()
                .expect("memories")
                .iter()
                .map(|memory| {
                    let score = memory["score"].as_f64().expect("score");
                    (
                        memory["memory"].as_str().expect("handle").to_owned(),
                        score.to_bits(),
                    )
                })
                .collect()
        };
        let cursor = |page: &serde_json::Value| -> Result<String, Box<dyn std::error::Error>> {
            Ok(page["next_cursor"]
                .as_str()
                .ok_or("the page leaves hits for a cursor")?
                .to_owned())
        };

        let whole = hit(&replicas.search_on_a("semantic").await?);
        assert_eq!(whole.len(), 3, "{whole:?}");
        let page_one = replicas.page_on_a(None).await?;
        // A query embedded on replica B would point elsewhere and score the
        // same memories lower than page one's vector does.
        replicas.gateway_b.tilt(1);
        let embeds_on_b = replicas.gateway_b.embeds();
        let page_two = replicas
            .page_on(&replicas.built_b, Some(&cursor(&page_one)?))
            .await?;
        assert_eq!(
            replicas.gateway_b.embeds(),
            embeds_on_b,
            "replica B reads page one's query vector from the plan, embedding nothing"
        );
        let page_three = replicas.page_on_a(Some(&cursor(&page_two)?)).await?;
        let visited: Vec<(String, u64)> = [&page_one, &page_two, &page_three]
            .into_iter()
            .flat_map(hit)
            .collect();
        assert_eq!(
            visited, whole,
            "the unpaged order and scores, across replicas"
        );
        assert!(page_three["next_cursor"].is_null(), "{page_three}");

        let refused_on_b = async |gone: String| {
            let refused = replicas
                .page_on(&replicas.built_b, Some(&gone))
                .await
                .expect_err("a plan the store no longer keeps does not resume");
            assert_eq!(refused.kind(), CoreMcpErrorKind::InvalidInput, "{refused}");
            assert!(
                refused.to_string().contains("cursor expired or unknown"),
                "{refused}"
            );
        };
        // A plan past its deadline, still in the table when B looks it up.
        let expired = cursor(&replicas.page_on_a(None).await?)?;
        sqlx::query(
            "UPDATE proxiima_core.search_continuation_plans
                SET expires_at = now() - interval '1 second'",
        )
        .execute(&replicas.admin)
        .await?;
        refused_on_b(expired).await;
        // A plan the store no longer holds, as after an eviction.
        let evicted = cursor(&replicas.page_on_a(None).await?)?;
        sqlx::query("DELETE FROM proxiima_core.search_continuation_plans")
            .execute(&replicas.admin)
            .await?;
        refused_on_b(evicted).await;
        replicas.finish().await;
        Ok(())
    })
    .await;
    result.expect("vector search across replicas test failed");
}

/// A cursor minted on `model-a` never resumes after the Owner moved to
/// `model-b`, `model-a` was purged, and the Owner moved back to `model-a`
/// with the same width and query wording, well within the plan's time to
/// live: the route matches the cursor again, but the purge between them
/// changed the Owner's purge epoch, so the continuation is refused as an
/// expired cursor and a search without it starts afresh. A move that purges
/// nothing (`model-a` current, `model-b` next) leaves a cursor resuming.
#[tokio::test]
async fn a_vector_cursor_never_resumes_across_a_purge_and_back() {
    let result: Result<(), Box<dyn std::error::Error>> = Box::pin(async {
        let replicas =
            Replicas::boot("proxiima_core_cursor_purge_back", 1, "model-a", None).await?;
        let mut handles = Vec::new();
        for body in [
            "purge and back one",
            "purge and back two",
            "purge and back three",
        ] {
            handles.push(replicas.remember_on_a(body).await?);
        }
        let drained = replicas.a().drain_embedding_jobs(10).await?;
        assert_eq!((drained.processed, drained.failed), (3, 0));
        let page = replicas.page_on_a(None).await?;
        let cursor = page["next_cursor"]
            .as_str()
            .ok_or("page one leaves hits for a cursor")?
            .to_owned();

        let purged = replicas.move_on_a(2, "model-b").await?;
        assert_eq!(purged.vectors, 3, "model-a is purged: {purged:?}");
        let purged = replicas.move_on_a(3, "model-a").await?;
        assert_eq!(purged.vectors, 3, "model-b is purged: {purged:?}");
        assert_eq!(replicas.rows("model-a").await?, (3, 3, 0));

        let refused = replicas
            .page_on_a(Some(&cursor))
            .await
            .expect_err("a cursor minted before the purge does not resume");
        assert_eq!(refused.kind(), CoreMcpErrorKind::InvalidInput, "{refused}");
        assert!(refused.to_string().contains("cursor expired"), "{refused}");
        let restarted = replicas.page_on_a(None).await?;
        let cursor = restarted["next_cursor"]
            .as_str()
            .ok_or("a fresh search pages again")?
            .to_owned();

        // A move that purges nothing keeps the cursor resuming.
        replicas.gateway_a.publish(4, "model-a", Some("model-b"));
        let resumed = replicas.page_on_a(Some(&cursor)).await?;
        assert_eq!(
            resumed["memories"].as_array().map(Vec::len),
            Some(1),
            "{resumed}"
        );

        // No fence at 4 came first: the first write routed at 4, a derived
        // memory through the runtime role's owner policy, raises the
        // minimum itself, so a purge still routed at 3 would refuse.
        assert_eq!(replicas.floor().await?, Some(3));
        call_test_model_tool(
            &replicas.built_a.host().core_mcp_tools(),
            replicas.authz.clone(),
            replicas.owner,
            "core_derive",
            serde_json::json!({
                "kind": "Abstraction",
                "title": "route floor",
                "body": "a conclusion written at revision 4",
                "tags": [],
                "source_handles": [handles[0].to_string()],
                "model_id": "test-model"
            }),
        )
        .await?;
        assert_eq!(replicas.floor().await?, Some(4));
        replicas.finish().await;
        Ok(())
    })
    .await;
    result.expect("cursor across a purge and back test failed");
}

#[tokio::test]
async fn utterance_batch_queues_only_new_turns_and_reports_the_backlog()
-> Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;
    let db = clone_split_core_db("proxiima_batch_queue")
        .await
        .expect("PG required for tests");
    let fixture = TwoOwnerFixture::boot(db.name()).await?;
    let client =
        RecordingRouteEmbedding::new("batch", proxiima_core::embedding::EmbeddingDim::D768);
    fixture
        .router
        .set_owner(fixture.personal, Some(client.bound()));
    let record = |turns| {
        call_test_model_tool(
            &fixture.tools,
            fixture.authz.clone(),
            fixture.personal,
            "core_record_utterance_batch",
            json!({"turns":turns}),
        )
    };
    let graph = || {
        read_test_model_resource(
            &fixture.tools,
            fixture.authz.clone(),
            fixture.personal,
            "proxiima://graph",
        )
    };
    let turn = |i| {
        json!({"conversation_id":"history", "speaker":"user",
        "text":format!("Message {i}"), "idempotency_key":format!("turn-{i}")})
    };
    let turns = (0..100).map(turn).collect::<Vec<_>>();
    let first = record(turns.clone()).await?;
    assert_eq!(first["results"].as_array().unwrap().len(), turns.len());
    assert_eq!(graph().await?["pending_embedding_jobs"], turns.len());
    let mut conflict = turn(0);
    conflict["text"] = json!("different");
    record(vec![turn(100), conflict])
        .await
        .expect_err("late conflict");
    assert_eq!(graph().await?["pending_embedding_jobs"], turns.len());
    assert!(client.texts().is_empty());
    let engine = fixture.built.host().engine();
    let mut processed = 0;
    while processed < turns.len() {
        let drain = engine.drain_embedding_jobs(25).await?;
        assert_eq!(drain.failed, 0);
        assert!(drain.processed > 0);
        processed += drain.processed;
    }
    assert_eq!(processed, turns.len());
    assert_eq!(client.texts().len(), turns.len());
    let replay = record(turns).await?;
    for (index, initial) in first["results"].as_array().unwrap().iter().enumerate() {
        assert_eq!(replay["results"][index]["handle"], initial["handle"]);
        assert_eq!(replay["results"][index]["idempotent_replay"], true);
    }
    let after = graph().await?;
    assert_eq!(after["pending_embedding_jobs"], 0);
    assert_eq!(after["failed_embedding_jobs"], 0);
    fixture.shutdown().await;
    Ok(())
}
