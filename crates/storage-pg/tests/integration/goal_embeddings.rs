//! A Goal is embedded as a memory is: each version is queued in the
//! transaction that writes it, embedded from its title and text by the same
//! drain, found by the same reconcile and removed by the same erase.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use proxiima_core::embedding::{
    BoundEmbeddingClient, EmbeddingClient, EmbeddingDim, EmbeddingRoute, LlmError,
    SingleClientRouter,
};
use proxiima_core::owner_inverse::{
    EraseAuthorization, OwnerEraseOutcome, OwnerEraseTarget, OwnerSurfaces,
};
use proxiima_core::storage_ports::{
    EmbeddingTextPort, InMemoryVectorIndex, MemoryReadPort, OwnerInversePort,
    VectorCandidateFilter, VectorCandidateKind, VectorEntry, VectorIndex, VectorMetadataTarget,
};
use proxiima_core::test_fixtures::{
    TestEmbeddingRouter, authenticated_context, owner_scope_for_tests,
};
use proxiima_core::verbs::goal_write::{
    ChildGoalDraft, ChildGoalDrafts, GoalAuthorship, GoalCreateRequest, GoalPayloadWrite,
    GoalTopologyWrite, GoalTransitionKind, IdempotencyKey,
};
use proxiima_core::verbs::query::{MemorySearchRequest, MemorySearchScope, SearchMode};
use proxiima_core::{
    AccessCeiling, AuthPath, AuthzContext, EmbeddingReconcileScope, EmbeddingSpace, Engine,
    GoalAccess, GoalCreatePayloadWriteRequest, GoalDecomposeRequest, GoalId,
    GoalMarkAchievedRequest, GoalModifyRequest, GoalPayload, GoalTransitionRequest, OwnerId,
    PauseReason, PendingWork, Role, SchemaId, SimpleTextGoalV1, SpaceVector, SpiiceRegistry,
    UserId,
};
use proxiima_pg_testkit::DbGuard;
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::{
    TestGoal, TestNote, create_user, fresh_pg, fresh_pg_host_index, insert_goal_grant,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const MODEL: &str = "test-embed";

/// Embeds every text as the same vector and keeps the texts it was sent.
#[derive(Debug, Clone, Default)]
struct Recording(Arc<Mutex<Vec<String>>>);

impl Recording {
    fn take(&self) -> Vec<String> {
        let mut texts = std::mem::take(&mut *self.0.lock().expect("recorded texts"));
        texts.sort();
        texts
    }
}

fn same_vector() -> Vec<f32> {
    let mut vector = vec![0.0; EmbeddingDim::D1024.width()];
    vector[0] = 1.0;
    vector
}

#[async_trait::async_trait]
impl EmbeddingClient for Recording {
    async fn embed(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        self.0.lock().expect("recorded texts").push(text.to_owned());
        Ok(same_vector())
    }

    fn model_id(&self) -> &str {
        MODEL
    }

    fn dim(&self) -> usize {
        EmbeddingDim::D1024.width()
    }
}

struct World {
    pg: PgStorage,
    engine: Engine,
    user: UserId,
    owner: OwnerId,
    authz: AuthzContext,
    sent: Recording,
    _db: DbGuard,
}

impl World {
    async fn new(prefix: &str) -> Self {
        Self::on(fresh_pg(prefix).await)
    }

    fn on((pg, db): (PgStorage, DbGuard)) -> Self {
        let sent = Recording::default();
        let router = SingleClientRouter::bind(Arc::new(sent.clone())).expect("a lane's width");
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let pg = pg.with_spiices(&registry);
        let engine = Engine::new_or_panic_for_tests(registry, Arc::new(pg.clone()).storage_ports())
            .with_embedding_router(Arc::new(router));
        let user = UserId::new(Uuid::now_v7());
        let owner = OwnerId::from(user);
        Self {
            pg,
            engine,
            user,
            owner,
            authz: authenticated_context(AuthzContext::single_owner(&owner, AuthPath::HostBearer)),
            sent,
            _db: db,
        }
    }

    fn create(&self, key: &str, title: &str) -> GoalCreatePayloadWriteRequest {
        GoalCreatePayloadWriteRequest {
            owner: self.owner,
            topology: no_topology(),
            payload: payload(title),
            request_id: request_id(key),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: None,
        }
    }

    async fn set(&self, key: &str, title: &str) -> TestResult<GoalId> {
        let request = self.create(key, title);
        let outcome = self
            .engine
            .create_goal_from_payload_write(&self.authz, &request)
            .await?;
        Ok(outcome.goal_id)
    }

    fn modify(&self, prior: GoalId, title: &str) -> GoalModifyRequest {
        GoalModifyRequest {
            prerequisites: None,
            owner: self.owner,
            prior_goal_id: prior,
            replacement: payload(title),
            authorship: GoalAuthorship::User,
            request_id: request_id("change"),
            evidence: None,
            motivated_by: None,
            author_self_perspective_id: None,
        }
    }

    async fn step(&self, prior: GoalId, transition: GoalTransitionKind) -> TestResult<GoalId> {
        let request_id = request_id(&format!("{transition:?}"));
        let request = GoalTransitionRequest {
            owner: self.owner,
            prior_goal_id: prior,
            transition,
            authorship: GoalAuthorship::User,
            request_id,
            author_self_perspective_id: None,
        };
        let outcome = self.engine.transition_goal(&self.authz, &request).await?;
        Ok(outcome.goal_id)
    }

    /// The ids `table` holds a row of, in id order.
    async fn entities(&self, table: Rows) -> TestResult<Vec<Uuid>> {
        let sql = match table {
            Rows::Words => "SELECT memory_id FROM proxiima_core.goal_projection ORDER BY memory_id",
            Rows::Goals => "SELECT t FROM proxiima_core.goal ORDER BY t",
            Rows::Jobs => "SELECT entity_id FROM proxiima_core.embedding_jobs ORDER BY entity_id",
            Rows::Heads => "SELECT entity_id FROM proxiima_core.embedding_heads ORDER BY entity_id",
            Rows::Vectors => "SELECT entity_id FROM proxiima_core.embeddings ORDER BY entity_id",
        };
        Ok(sqlx::query_scalar(sql)
            .fetch_all(self.pg.pool_for_tests())
            .await?)
    }
}

#[derive(Clone, Copy)]
enum Rows {
    Words,
    Goals,
    Jobs,
    Heads,
    Vectors,
}

fn no_topology() -> GoalTopologyWrite {
    GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).expect("test topology")
}

fn payload(title: &str) -> GoalPayloadWrite {
    GoalPayloadWrite::from_payload(title, "Until it is done", SimpleTextGoalV1 {})
        .expect("test payload")
}

fn request_id(key: &str) -> IdempotencyKey {
    IdempotencyKey::new(key).expect("valid idempotency key")
}

fn ids(goals: &[GoalId]) -> Vec<Uuid> {
    let mut ids: Vec<Uuid> = goals.iter().map(|goal| goal.into_inner()).collect();
    ids.sort_unstable();
    ids
}

#[tokio::test]
async fn each_version_of_a_goal_gets_a_vector_of_its_title_and_text() -> TestResult {
    let w = World::new("goal_embed_versions").await;
    let set = w.set("set", "Paint the fence").await?;
    let changed = w
        .engine
        .modify_goal(&w.authz, &w.modify(set, "Paint the gate"))
        .await?
        .goal_id;
    let pause = GoalTransitionKind::Pause {
        pending: PendingWork::Keep,
        reason: PauseReason::new("rain")?,
    };
    let paused = w.step(changed, pause).await?;
    let resumed = w.step(paused, GoalTransitionKind::Resume).await?;
    let achieved = w
        .engine
        .mark_goal_achieved(
            &w.authz,
            &GoalMarkAchievedRequest {
                note: None,
                owner: w.owner,
                prior_goal_id: resumed,
                authorship: GoalAuthorship::User,
                request_id: request_id("achieve"),
                evidence: Vec::new(),
                author_self_perspective_id: None,
            },
        )
        .await?
        .goal_id;
    let versions = ids(&[set, changed, paused, resumed, achieved]);
    assert_eq!(w.entities(Rows::Jobs).await?, versions, "one job each");
    assert!(w.sent.take().is_empty(), "a write calls no provider");

    w.engine.drain_embedding_jobs(20).await?;

    assert_eq!(w.entities(Rows::Vectors).await?, versions);
    assert_eq!(w.entities(Rows::Heads).await?, versions);
    assert!(w.entities(Rows::Jobs).await?.is_empty());
    let gate = "Paint the gate\nUntil it is done";
    assert_eq!(
        w.sent.take(),
        ["Paint the fence\nUntil it is done", gate, gate, gate, gate]
    );
    Ok(())
}

/// A host index learns from a Goal's write which version is current, holds each
/// with its schema, and is told again by the sweep where an entry says the
/// replaced version still is, as one put before Goals were searched does.
#[tokio::test]
async fn a_host_index_knows_the_schema_and_the_current_version_of_a_goal() -> TestResult {
    let index = Arc::new(InMemoryVectorIndex::default());
    let w = World::on(fresh_pg_host_index("goal_embed_host_index", index.clone()).await);
    let current = async || -> TestResult<Vec<Uuid>> {
        let entries = index.entries(None, 8).await?.entries.into_iter();
        let heads = entries.filter(|entry| entry.is_head);
        Ok(heads.map(|entry| entry.key.entity_id).collect())
    };
    let first = w.set("set", "Paint the fence").await?;
    w.engine.drain_embedding_jobs(20).await?;
    assert_eq!(current().await?, ids(&[first]));
    let modify = w.modify(first, "Paint the gate");
    let second = w.engine.modify_goal(&w.authz, &modify).await?.goal_id;
    w.engine.drain_embedding_jobs(20).await?;
    w.pg.drain_vector_index_debt(20).await?;
    assert_eq!(current().await?, ids(&[second]));

    let entries = index.entries(None, 8).await?.entries;
    let replaced = |entry: &&VectorEntry| entry.key.entity_id == first.into_inner();
    let replaced = entries.iter().find(replaced).ok_or("the first version")?;
    let revision: i64 =
        sqlx::query_scalar("SELECT nextval('proxiima_core.vector_index_generation_seq')")
            .fetch_one(w.pg.pool_for_tests())
            .await?;
    let target = VectorMetadataTarget {
        key: replaced.key.clone(),
        generation: replaced.generation,
    };
    index.set_head(&[target], true, revision).await?;
    assert_eq!(current().await?, ids(&[first, second]));
    let swept = w.pg.sweep_orphan_embedding_rows().await?;
    assert_eq!((swept.embeddings_deleted, swept.heads_deleted), (0, 0));
    assert_eq!(current().await?, ids(&[second]));

    let space = EmbeddingSpace::new(MODEL, EmbeddingDim::D1024);
    let query = SpaceVector::new(space, same_vector())?;
    let of_schema = async |schema: &str| -> TestResult<usize> {
        let filter = VectorCandidateFilter {
            owners: vec![w.owner],
            schema_ids: vec![SchemaId::new(schema.into())],
            kind: VectorCandidateKind::Goal,
            ..VectorCandidateFilter::default()
        };
        Ok(index.nearest(&filter, &query, 8).await?.candidates.len())
    };
    assert_eq!(of_schema(SimpleTextGoalV1::SCHEMA_ID).await?, 1);
    assert_eq!(of_schema("another").await?, 0);

    // A version that was replaced before its vector came is published as such.
    let early = w.set("early", "Sand the door").await?;
    let pause = GoalTransitionKind::Pause {
        pending: PendingWork::Keep,
        reason: PauseReason::new("rain")?,
    };
    let late = w.step(early, pause).await?;
    w.engine.drain_embedding_jobs(20).await?;
    assert_eq!(index.entries(None, 8).await?.entries.len(), 4);
    assert_eq!(current().await?, ids(&[second, late]));
    Ok(())
}

/// A forgotten Goal leaves nothing in a host's index and no job that would put
/// it back, in no sweep either. A restore queues every version.
#[tokio::test]
async fn a_host_index_loses_a_forgotten_goal_and_gets_it_back() -> TestResult {
    let index = Arc::new(InMemoryVectorIndex::default());
    let w = World::on(fresh_pg_host_index("goal_embed_forget", index.clone()).await);
    let indexed = async || -> TestResult<Vec<Uuid>> {
        let entries = index.entries(None, 8).await?.entries.into_iter();
        let mut ids: Vec<Uuid> = entries.map(|entry| entry.key.entity_id).collect();
        ids.sort();
        Ok(ids)
    };
    let first = w.set("set", "Paint the fence").await?;
    w.engine.drain_embedding_jobs(20).await?;
    let last = w
        .step(first, GoalTransitionKind::Abandon { note: None })
        .await?;
    assert_eq!(indexed().await?, ids(&[first]));
    assert_eq!(w.entities(Rows::Jobs).await?, ids(&[last]));

    let worked = w.engine.forgettable_goal(&w.authz, first).await?;
    let worked = worked.ok_or("the person works it")?;
    w.engine.forget_goal(&w.authz, &worked).await?;
    w.pg.drain_vector_index_debt(20).await?;
    let everything = EmbeddingReconcileScope::IncludeStale;
    w.engine.reconcile_embeddings(everything, None).await?;
    w.pg.sweep_orphan_embedding_rows().await?;
    w.engine.drain_embedding_jobs(20).await?;
    assert!(indexed().await?.is_empty());
    for rows in [Rows::Words, Rows::Jobs, Rows::Heads] {
        assert!(w.entities(rows).await?.is_empty());
    }

    assert!(w.engine.restore_goal(&w.authz, &worked).await?);
    assert_eq!(w.entities(Rows::Words).await?, ids(&[first, last]));
    w.engine.drain_embedding_jobs(20).await?;
    assert_eq!(indexed().await?, ids(&[first, last]));
    Ok(())
}

/// The rows stand as an earlier release left them: Goals and no job for one.
/// The Goal without a text is embedded from its title alone, and the one of a
/// schema this host does not link from its title and text like any other.
#[tokio::test]
async fn a_reconcile_finds_the_current_version_of_a_goal_without_a_vector() -> TestResult {
    let w = World::new("goal_embed_reconcile").await;
    let bare = TestGoal::new("bare")
        .title("Sort the shed")
        .schema("unlinked/plan-v1");
    let bare = bare.create(&w.pg, w.owner).await?.t;
    let note = TestNote::new("note", "body").create(&w.pg, w.owner).await?;
    let superseded = w.set("set", "Mow the lawn").await?;
    let current = w
        .engine
        .modify_goal(&w.authz, &w.modify(superseded, "Mow it all"))
        .await?
        .goal_id;
    sqlx::query("DELETE FROM proxiima_core.embedding_jobs")
        .execute(w.pg.pool_for_tests())
        .await?;
    // In id order, a memory between two Goals.
    let heads = [bare, note.memory_id.into_inner(), current.into_inner()];
    assert!(heads.is_sorted());
    let coverage = w.engine.embedding_coverage(&w.owner).await?;
    let counts = coverage.first().expect("the routed space").counts;
    assert_eq!((counts.embeddable, counts.embedded), (3, 0));

    // One pass names the Owners of the route, the other one Owner.
    let missing = EmbeddingReconcileScope::MissingOnly;
    let every = w.engine.reconcile_embeddings(missing, None).await?;
    assert_eq!((every.scanned, every.enqueued), (3, 3));
    assert_eq!(w.entities(Rows::Jobs).await?, heads);
    let again = w.engine.reconcile_embeddings(missing, None).await?;
    assert_eq!(again.enqueued, 0, "a queued Goal is not queued twice");
    sqlx::query("DELETE FROM proxiima_core.embedding_jobs")
        .execute(w.pg.pool_for_tests())
        .await?;
    for queued in 1..=heads.len() {
        let one = w.engine.reconcile_embeddings(missing, Some(1)).await?;
        assert_eq!(one.enqueued, 1);
        assert_eq!(w.entities(Rows::Jobs).await?, heads[..queued]);
    }
    sqlx::query("DELETE FROM proxiima_core.embedding_jobs")
        .execute(w.pg.pool_for_tests())
        .await?;
    let named = w
        .engine
        .backfill_missing_embeddings(&w.authz, &w.owner, 10)
        .await?;
    assert_eq!(named, 3);
    assert_eq!(w.entities(Rows::Jobs).await?, heads);

    w.engine.drain_embedding_jobs(20).await?;
    assert_eq!(w.entities(Rows::Vectors).await?, heads);
    assert!(w.sent.take().contains(&"Sort the shed".to_owned()));
    let coverage = w.engine.embedding_coverage(&w.owner).await?;
    let counts = coverage.first().expect("the routed space").counts;
    assert_eq!((counts.embeddable, counts.embedded), (3, 3));
    let settled = w.engine.reconcile_embeddings(missing, None).await?;
    assert_eq!(settled.scanned, 0);
    Ok(())
}

#[tokio::test]
async fn a_goal_and_its_job_land_together_or_not_at_all() -> TestResult {
    let w = World::new("goal_embed_atomic").await;
    let request = |key: &str| GoalCreateRequest {
        owner: w.owner,
        title: "Water the beans".to_owned(),
        text: "Every evening".to_owned(),
        topology: no_topology(),
        payload: SimpleTextGoalV1 {},
        request_id: request_id(key),
        authorship: GoalAuthorship::User,
        author_self_perspective_id: None,
    };
    let mut dropped = w.engine.unit_of_work(&w.authz).await?;
    dropped.create_goal(request("dropped")).await?;
    drop(dropped);
    assert!(w.entities(Rows::Goals).await?.is_empty());
    assert!(w.entities(Rows::Jobs).await?.is_empty());

    let mut kept = w.engine.unit_of_work(&w.authz).await?;
    let first = kept.create_goal(request("first")).await?.goal_id;
    let second = kept.create_goal(request("second")).await?.goal_id;
    assert!(w.entities(Rows::Jobs).await?.is_empty(), "not committed");
    kept.commit().await?;
    assert_eq!(w.entities(Rows::Goals).await?, ids(&[first, second]));
    assert_eq!(w.entities(Rows::Jobs).await?, ids(&[first, second]));
    Ok(())
}

#[tokio::test]
async fn a_replayed_goal_write_queues_nothing() -> TestResult {
    let w = World::new("goal_embed_replay").await;
    let decompose = |parent: GoalId| {
        let child = |title: &str| ChildGoalDraft {
            prerequisites: proxiima_core::GoalPrerequisites::default(),
            payload: payload(title),
            evidence: Vec::new(),
            request_id: request_id(title),
        };
        GoalDecomposeRequest {
            owner: w.owner,
            parent_goal_id: parent,
            authorship: GoalAuthorship::User,
            topology: no_topology(),
            children: ChildGoalDrafts::new(vec![child("one"), child("two")]).expect("two"),
            author_self_perspective_id: None,
        }
    };
    let parent = w.set("set", "Build the shed").await?;
    let modify = w.modify(parent, "Build the big shed");
    let changed = w.engine.modify_goal(&w.authz, &modify).await?.goal_id;
    let split = decompose(changed);
    let children = w.engine.decompose_goal(&w.authz, &split).await?.children;
    let mut versions = vec![parent, changed];
    versions.extend(children.iter().map(|child| child.outcome.goal_id));
    assert_eq!(w.entities(Rows::Jobs).await?, ids(&versions));
    w.engine.drain_embedding_jobs(20).await?;
    w.sent.take();

    assert_eq!(w.set("set", "Build the shed").await?, parent);
    let changed_again = w.engine.modify_goal(&w.authz, &modify).await?;
    assert!(changed_again.idempotent_replay);
    let split_again = w.engine.decompose_goal(&w.authz, &split).await?;
    assert!(split_again.idempotent_replay);

    assert!(w.entities(Rows::Jobs).await?.is_empty());
    assert_eq!(w.entities(Rows::Vectors).await?, ids(&versions));
    Ok(())
}

/// A route that names no space stores the Goal and owes its Owner a catch-up,
/// which the next drain settles once the route names one.
#[tokio::test]
async fn a_goal_written_without_a_space_is_queued_once_the_route_names_one() -> TestResult {
    let w = World::new("goal_embed_catch_up").await;
    let router = Arc::new(TestEmbeddingRouter::default());
    router.set_route(w.owner, EmbeddingRoute::none());
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(w.pg.clone()).storage_ports(),
    )
    .with_embedding_router(router.clone());
    let request = w.create("unrouted", "Oil the hinge");
    let goal = engine
        .create_goal_from_payload_write(&w.authz, &request)
        .await?
        .goal_id;
    assert!(w.entities(Rows::Jobs).await?.is_empty());

    let client = BoundEmbeddingClient::bind(Arc::new(w.sent.clone()))?;
    router.set_route(w.owner, EmbeddingRoute::current(client));
    engine.drain_embedding_jobs(20).await?;
    engine.drain_embedding_jobs(20).await?;
    assert_eq!(w.entities(Rows::Vectors).await?, ids(&[goal]));
    Ok(())
}

#[tokio::test]
async fn an_owner_erase_leaves_no_words_vector_or_job_of_a_goal() -> TestResult {
    let w = World::new("goal_embed_erase").await;
    let embedded = w.set("embedded", "Embedded before").await?;
    w.engine.drain_embedding_jobs(20).await?;
    let queued = w.set("queued", "Queued still").await?;
    assert_eq!(w.entities(Rows::Vectors).await?, ids(&[embedded]));
    assert_eq!(w.entities(Rows::Jobs).await?, ids(&[queued]));
    assert_eq!(w.entities(Rows::Words).await?, ids(&[embedded, queued]));

    let auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
        user_id: w.user,
        drop_event_id: "goal-embed-erase".into(),
    });
    let surfaces = OwnerSurfaces::for_registry(&SpiiceRegistry::new().freeze_or_panic_for_tests());
    let erased = w.pg.erase_personal_owner(&auth, w.user, &surfaces).await?;
    assert!(matches!(erased, OwnerEraseOutcome::Completed { .. }));

    let left = [
        Rows::Words,
        Rows::Goals,
        Rows::Jobs,
        Rows::Heads,
        Rows::Vectors,
    ];
    for rows in left {
        assert!(w.entities(rows).await?.is_empty());
    }
    Ok(())
}

/// Whoever a Goal is shared with reads the Goal and not whether it has a
/// vector, so they are not told that it lacks one.
#[tokio::test]
async fn a_guest_is_not_told_that_a_goal_lacks_a_vector() -> TestResult {
    let w = World::new("goal_embed_guest").await;
    let goal = TestGoal::new("shared").create(&w.pg, w.owner).await?;
    let guest = UserId::new(Uuid::now_v7());
    create_user(w.pg.pool_for_tests(), guest).await?;
    let mut platform = w.pg.platform_scope_for_host().begin().await?;
    let reads = Role::new(AccessCeiling::None, AccessCeiling::None)?.with_goals(GoalAccess::Reads);
    let (reader, by) = (guest.into_inner(), w.owner.into_inner());
    insert_goal_grant(&mut *platform, goal.handle, reader, by, reads).await?;
    platform.commit().await?;

    let space = EmbeddingSpace::new(MODEL, EmbeddingDim::D768);
    let guest = authenticated_context(AuthzContext::for_subject(guest, AuthPath::HostBearer));
    let missing = async |scope| {
        let port: &dyn EmbeddingTextPort = &w.pg;
        let missing = port.list_missing_embeddings(scope, &w.owner, &space, 8, &[]);
        TestResult::Ok(missing.await?.len())
    };
    assert_eq!(missing(guest.owner_scope()).await?, 0);
    assert_eq!(missing(Some(&owner_scope_for_tests(&[w.owner]))).await?, 1);
    Ok(())
}

/// A reconcile queues a head while it holds the row. An erase that finds the
/// row held waits for it and removes what was queued meanwhile.
#[tokio::test]
async fn an_owner_erase_removes_a_job_queued_while_it_ran() -> TestResult {
    let w = World::new("goal_embed_erase_race").await;
    let note = TestNote::new("note", "body").create(&w.pg, w.owner).await?;
    let goal = TestGoal::new("goal").create(&w.pg, w.owner).await?.t;
    let pool = w.pg.pool_for_tests();
    let mut reconcile = pool.begin().await?;
    let backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *reconcile)
        .await?;
    sqlx::query(
        "WITH note AS (SELECT t FROM proxiima_core.memory WHERE t = $1 FOR UPDATE),
              goal AS (SELECT t FROM proxiima_core.goal WHERE t = $2 FOR NO KEY UPDATE)
         INSERT INTO proxiima_core.embedding_jobs (entity_id, model_id, dim, owner_id)
         SELECT held.t, 'queued-meanwhile', $3, $4
           FROM (SELECT t FROM note UNION ALL SELECT t FROM goal) held",
    )
    .bind(note.memory_id.into_inner())
    .bind(goal)
    .bind(768_i16)
    .bind(w.owner.into_inner())
    .execute(&mut *reconcile)
    .await?;

    let auth = EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
        user_id: w.user,
        drop_event_id: "goal-embed-erase-race".into(),
    });
    let surfaces = OwnerSurfaces::for_registry(&SpiiceRegistry::new().freeze_or_panic_for_tests());
    let erase = w.pg.erase_personal_owner(&auth, w.user, &surfaces);
    let commit = async {
        for _ in 0..200 {
            let waits: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                 WHERE $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(backend)
            .fetch_one(pool)
            .await?;
            if waits {
                reconcile.commit().await?;
                return TestResult::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err("the erase never met the held rows".into())
    };
    let (erased, committed) = tokio::join!(erase, commit);
    committed?;
    assert!(matches!(erased?, OwnerEraseOutcome::Completed { .. }));
    assert!(w.entities(Rows::Jobs).await?.is_empty());
    Ok(())
}

/// The Goals and the note have one vector, so by distance alone they tie.
#[tokio::test]
async fn a_memory_search_beside_goal_vectors_returns_memories_only() -> TestResult {
    let w = World::new("goal_embed_search").await;
    for n in 0..12 {
        w.set(&format!("goal-{n}"), "Plant the hedge").await?;
    }
    let note = TestNote::new("hedge", "Plant the hedge")
        .create(&w.pg, w.owner)
        .await?;
    let missing = EmbeddingReconcileScope::MissingOnly;
    w.engine.reconcile_embeddings(missing, None).await?;
    w.engine.drain_embedding_jobs(40).await?;
    assert_eq!(w.entities(Rows::Vectors).await?.len(), 13);

    let space = EmbeddingSpace::new(MODEL, EmbeddingDim::D1024);
    let mut request = MemorySearchRequest {
        read_owners: vec![w.owner],
        semantic: Some(SpaceVector::new(space, same_vector())?),
        ..MemorySearchRequest::matching(
            MemorySearchScope::Owner(w.owner),
            "hedge".into(),
            SearchMode::Semantic,
            5,
        )
    };
    let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
    for mode in [SearchMode::Semantic, SearchMode::Hybrid] {
        request.mode = mode;
        let found =
            w.pg.search_memories(
                Some(&owner_scope_for_tests(&[w.owner])),
                &request,
                registry.search_projections(),
            )
            .await?;
        let found: Vec<_> = found.results.iter().map(|hit| hit.memory_id).collect();
        assert_eq!(found, [note.memory_id], "{mode:?}");
    }
    Ok(())
}
