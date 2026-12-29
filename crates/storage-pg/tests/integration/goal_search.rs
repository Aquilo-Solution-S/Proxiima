//! Goals in the memory search: who finds one, by its words and by its vector,
//! and that its current version stands for it.

use std::sync::Arc;

use proxiima_core::storage_ports::{
    InMemoryVectorIndex, MemoryReadPort, VectorCandidateFilter, VectorCandidateKind, VectorIndex,
    VectorKey, VectorMetadataTarget,
};
use proxiima_core::test_fixtures::{authenticated_context, owner_scope_for_tests};
use proxiima_core::verbs::query::{
    EntityKind, MemorySearchRequest, MemorySearchScope, SearchMode, SupersessionStatus,
};
use proxiima_core::verbs::schema::PayloadKind;
use proxiima_core::{
    AccessCeiling, AuthPath, AuthzContext, EmbeddableEntityRef, EmbeddingDim, EmbeddingSpace,
    GoalAccess, GoalId, GroupId, OwnerId, OwnerScope, Relation, Role, SpaceVector, StorageError,
    UserId,
};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::projection::ensure_projection_schema;
use proxiima_storage_pg::test_fixtures::{
    EmbeddingTarget, TestGoal, TestNote, add_member, create_core_db, create_embedding_of,
    create_group, create_user, fresh_pg, fresh_pg_host_index, insert_goal_grant,
};
use proxiima_storage_pg::{PgStorage, begin_owner_transaction, publish_embedding_route_revisions};
use uuid::Uuid;

use super::semantic_vector_index::RecordingIndex;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// `words` asked of the memories (`None`) or the Goals of `owner`.
fn asked(owner: OwnerId, kind: Option<EntityKind>, words: &str) -> MemorySearchRequest {
    MemorySearchRequest {
        read_owners: vec![owner],
        kind,
        ..MemorySearchRequest::matching(
            MemorySearchScope::Readable,
            words.into(),
            SearchMode::Lexical,
            8,
        )
    }
}

/// What `scope` finds, best first.
async fn answers(
    pg: &PgStorage,
    scope: &OwnerScope,
    request: &MemorySearchRequest,
) -> TestResult<Vec<Uuid>> {
    let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
    let page = pg
        .search_memories(Some(scope), request, registry.search_projections())
        .await?;
    let found = page.results.iter().map(|hit| hit.memory_id.into_inner());
    Ok(found.collect())
}

/// A person who comes with no space's role.
fn direct(reader: UserId) -> AuthzContext {
    authenticated_context(AuthzContext::for_subject(reader, AuthPath::HostBearer))
}

/// `guest`, a person or a group, may read the Goal `handle` and nothing else of `owner`.
async fn share(pg: &PgStorage, owner: OwnerId, handle: Uuid, guest: Uuid) -> TestResult {
    let mut platform = pg.platform_scope_for_host().begin().await?;
    let reads = Role::new(AccessCeiling::None, AccessCeiling::None)?.with_goals(GoalAccess::Reads);
    insert_goal_grant(&mut *platform, handle, guest, owner.into_inner(), reads).await?;
    platform.commit().await?;
    Ok(())
}

/// `member` with `role` in the space of `owner`.
fn in_space(member: UserId, owner: OwnerId, role: Role) -> AuthzContext {
    let roles = [(owner, role)];
    let member = AuthzContext::for_subject_with_role(member, roles, AuthPath::HostBearer);
    authenticated_context(member)
}

/// How many spaces' route rows `reader` reads.
async fn route_rows(pg: &PgStorage, reader: &OwnerScope) -> TestResult<i64> {
    let mut tx = begin_owner_transaction(&pg.clone_pool_for_backend(), reader).await?;
    let rows = "SELECT count(*) FROM proxiima_core.embedding_route_revisions";
    Ok(sqlx::query_scalar(rows).fetch_one(&mut *tx).await?)
}

/// The entities whose record of vectors `reader` reads, oldest first.
async fn vector_heads(pg: &PgStorage, reader: &OwnerScope) -> TestResult<Vec<Uuid>> {
    let mut tx = begin_owner_transaction(&pg.clone_pool_for_backend(), reader).await?;
    let heads = "SELECT entity_id FROM proxiima_core.embedding_heads ORDER BY entity_id";
    Ok(sqlx::query_scalar(heads).fetch_all(&mut *tx).await?)
}

/// The owner and the person a Goal is shared with find it, a stranger who
/// names its owner does not. A search for memories never answers a Goal, one
/// for Goals never a memory.
#[tokio::test]
async fn a_goal_is_found_by_whoever_reads_it_and_only_as_a_goal() -> TestResult {
    let (pg, _db) = fresh_pg("proxiima_goal_search").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let guest = UserId::new(Uuid::now_v7());
    let stranger = UserId::new(Uuid::now_v7());
    for user in [guest, stranger] {
        create_user(pg.pool_for_tests(), user).await?;
    }
    let note = TestNote::new("kiln", "the kiln cracked")
        .create(&pg, owner)
        .await?
        .memory_id
        .into_inner();
    let shared = TestGoal::new("shared")
        .title("rebuild the kiln")
        .create(&pg, owner)
        .await?;
    let private = TestGoal::new("private")
        .title("insure the kiln")
        .create(&pg, owner)
        .await?;
    share(&pg, owner, shared.handle, guest.into_inner()).await?;

    let own = owner_scope_for_tests(&[owner]);
    let goals_asked = asked(owner, Some(EntityKind::Goal), "kiln");
    let memories_asked = asked(owner, None, "kiln");
    let mut goals = answers(&pg, &own, &goals_asked).await?;
    goals.sort_unstable();
    let mut both = vec![shared.t, private.t];
    both.sort_unstable();
    assert_eq!(goals, both);
    assert_eq!(answers(&pg, &own, &memories_asked).await?, [note]);

    for (reader, sees) in [(guest, vec![shared.t]), (stranger, vec![])] {
        let context = direct(reader);
        let scope = context.owner_scope().ok_or("a direct scope")?;
        let goals = answers(&pg, scope, &goals_asked).await?;
        assert_eq!(goals, sees, "{reader:?}");
        assert!(answers(&pg, scope, &memories_asked).await?.is_empty());
    }
    Ok(())
}

/// A new version is found by its own words, and no longer by those of the
/// version before it.
#[tokio::test]
async fn a_renamed_goal_is_found_by_its_new_words() -> TestResult {
    let (pg, _db) = fresh_pg("proxiima_goal_search_row").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    let first = TestGoal::new("first")
        .title("rebuild the kiln")
        .create(&pg, owner)
        .await?;
    let own = owner_scope_for_tests(&[owner]);
    let [kiln, oven] = ["kiln", "oven"].map(|word| asked(owner, Some(EntityKind::Goal), word));
    assert_eq!(answers(&pg, &own, &kiln).await?, [first.t]);

    let renamed = TestGoal::new("second")
        .version_of(first.handle)
        .title("buy an oven")
        .create(&pg, owner)
        .await?;
    assert!(answers(&pg, &own, &kiln).await?.is_empty());
    assert_eq!(answers(&pg, &own, &oven).await?, [renamed.t]);
    Ok(())
}

/// A spiice can give a memory's schema and a Goal's one ID. A Goal found by its
/// words then still shows its own.
#[tokio::test]
async fn a_goal_shows_its_words_beside_a_memory_schema_of_its_id() -> TestResult {
    let (pg, _db) = fresh_pg("proxiima_goal_search_shared").await;
    let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
    TestGoal::new("kiln")
        .title("rebuild the kiln")
        .create(&pg, owner)
        .await?;
    let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
    let mut projections = registry.search_projections().to_vec();
    let own = owner_scope_for_tests(&[owner]);
    let kiln = asked(owner, Some(EntityKind::Goal), "kiln");
    let apart = pg.search_memories(Some(&own), &kiln, &projections).await?;

    assert_eq!(projections[0].kind, PayloadKind::Fact);
    projections[0].schema_id = apart.results[0].schema_id.clone();
    let shared = pg.search_memories(Some(&own), &kiln, &projections).await?;
    for page in [apart, shared] {
        assert!(page.results[0].snippet.contains("rebuild the kiln"));
    }
    Ok(())
}

#[tokio::test]
async fn a_store_without_the_index_of_the_goals_words_does_not_start() -> TestResult {
    let (pg, _db) = fresh_pg("proxiima_goal_search_boot").await;
    let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
    let pool = pg.pool_for_tests();
    ensure_projection_schema(pool, registry.contracts()).await?;
    sqlx::query("DROP INDEX proxiima_core.goal_projection_owner_tsv_gin")
        .execute(pool)
        .await?;
    let refused = ensure_projection_schema(pool, registry.contracts()).await;
    let refused = refused.expect_err("the index is gone").to_string();
    assert!(
        refused.contains("goal_projection_owner_tsv_gin"),
        "{refused}"
    );
    Ok(())
}

/// A Goal is found by its vector alone, by whoever reads its space's Goals, and
/// never among the memories. An older version nearer to the question neither
/// stands for its series nor takes the place of another Goal in the answer. A
/// person a Goal is shared with finds it by its words and by its vector, in a
/// store that keeps the vectors itself and in one with a host's index, for as
/// long as it is shared. Of the store's records of vectors they read this Goal's
/// alone.
#[tokio::test]
async fn a_goal_is_found_by_its_vector() -> TestResult {
    let (local, _db) = fresh_pg("proxiima_goal_search_vector").await;
    let index = Arc::new(InMemoryVectorIndex::default());
    let (hosted, _hosted_db) = fresh_pg_host_index("proxiima_goal_search_index", index).await;
    for pg in [&local, &hosted] {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let [guest, stranger] = [(); 2].map(|()| UserId::new(Uuid::now_v7()));
        for user in [guest, stranger] {
            create_user(pg.pool_for_tests(), user).await?;
        }
        let note = TestNote::new("glaze", "blue").create(pg, owner).await?;
        embed(pg, owner, note.memory_id, 0.7).await?;
        let first = TestGoal::new("first")
            .title("rebuild the kiln")
            .create(pg, owner)
            .await?;
        embed(pg, owner, GoalId::new(first.t), 1.0).await?;
        let second = TestGoal::new("second")
            .version_of(first.handle)
            .title("rebuild the kiln")
            .create(pg, owner)
            .await?;
        embed(pg, owner, GoalId::new(second.t), 0.8).await?;
        let private = TestGoal::new("private").create(pg, owner).await?;
        embed(pg, owner, GoalId::new(private.t), 0.9).await?;
        share(pg, owner, first.handle, guest.into_inner()).await?;
        pg.drain_vector_index_debt(100).await?;

        let own = owner_scope_for_tests(&[owner]);
        let near = |kind, limit| MemorySearchRequest {
            limit,
            mode: SearchMode::Semantic,
            semantic: Some(vector(1.0)),
            ..asked(owner, kind, "no word of it")
        };
        let goals = near(Some(EntityKind::Goal), 8);
        assert_eq!(answers(pg, &own, &goals).await?, [private.t, second.t]);
        let nearest = near(Some(EntityKind::Goal), 1);
        assert_eq!(answers(pg, &own, &nearest).await?, [private.t]);
        let memories = near(None, 8);
        let note = note.memory_id.into_inner();
        assert_eq!(answers(pg, &own, &memories).await?, [note]);
        let words = asked(owner, Some(EntityKind::Goal), "kiln");
        let (guest, stranger) = (direct(guest), direct(stranger));
        let guest = guest.owner_scope().ok_or("a direct scope")?;
        let stranger = stranger.owner_scope().ok_or("a direct scope")?;
        for (reader, finds, heads) in [
            (guest, vec![second.t], vec![first.t, second.t]),
            (stranger, vec![], vec![]),
        ] {
            assert_eq!(answers(pg, reader, &words).await?, finds, "{reader:?}");
            assert_eq!(answers(pg, reader, &goals).await?, finds, "{reader:?}");
            assert!(answers(pg, reader, &memories).await?.is_empty());
            assert_eq!(vector_heads(pg, reader).await?, heads, "{reader:?}");
        }
        let mut platform = pg.platform_scope_for_host().begin().await?;
        sqlx::query("DELETE FROM proxiima_core.goal_access_grant WHERE goal_handle = $1")
            .bind(first.handle)
            .execute(&mut *platform)
            .await?;
        platform.commit().await?;
        assert!(answers(pg, guest, &goals).await?.is_empty());
        assert!(vector_heads(pg, guest).await?.is_empty());
    }
    Ok(())
}

/// A host's index is asked for the versions of a shared Goal the search is
/// about, once each however often the Goal is shared with the reader, and not
/// again where the reader reads the space's Goals anyway. A search with the
/// vector of a model the space has left is refused, on either kind of store: the
/// space's route row is read for a grant, and not for a role that reads no
/// memory.
#[tokio::test]
async fn a_shared_goal_is_asked_for_by_version_and_at_its_spaces_model() -> TestResult {
    let (local, _db) = fresh_pg("proxiima_goal_search_routed").await;
    let index = Arc::new(RecordingIndex::default());
    let (hosted, _hosted_db) =
        fresh_pg_host_index("proxiima_goal_search_versions", index.clone()).await;
    for pg in [&local, &hosted] {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let guest = UserId::new(Uuid::now_v7());
        let group = GroupId::new(Uuid::now_v7());
        create_user(pg.pool_for_tests(), guest).await?;
        create_group(pg.pool_for_tests(), group).await?;
        add_member(pg.pool_for_tests(), group, guest, Relation::Viewer).await?;
        let first = TestGoal::new("first").create(pg, owner).await?;
        let second = TestGoal::new("second").version_of(first.handle);
        let second = second.create(pg, owner).await?;
        for (goal, score) in [(first.t, 1.0), (second.t, 0.8)] {
            embed(pg, owner, GoalId::new(goal), score).await?;
        }
        for reader in [guest.into_inner(), group.into_inner()] {
            share(pg, owner, first.handle, reader).await?;
        }
        pg.drain_vector_index_debt(100).await?;
        let mut platform = pg.platform_scope_for_host().begin().await?;
        publish_embedding_route_revisions(&mut platform, &[(owner, 2)]).await?;
        platform.commit().await?;

        let person = guest;
        let guest = direct(person);
        let guest = guest.owner_scope().ok_or("a direct scope")?;
        let near = |supersession, revision| MemorySearchRequest {
            mode: SearchMode::Semantic,
            semantic: Some(vector(1.0)),
            supersession,
            route_revisions: vec![(owner, Some(revision))],
            ..asked(owner, Some(EntityKind::Goal), "no word of it")
        };
        let [current, every] = [
            SupersessionStatus::HeadsOnly,
            SupersessionStatus::IncludeSuperseded,
        ];
        assert_eq!(answers(pg, guest, &near(current, 2)).await?, [second.t]);
        let both = [first.t, second.t];
        assert_eq!(answers(pg, guest, &near(every, 2)).await?, both);
        assert_eq!(route_rows(pg, guest).await?, 1);
        let colleague = in_space(person, owner, Role::viewer());
        let colleague = colleague.owner_scope().ok_or("a member's scope")?;
        assert_eq!(answers(pg, colleague, &near(current, 2)).await?, [second.t]);
        let nothing = Role::new(AccessCeiling::None, AccessCeiling::None)?;
        let reads_goals = nothing.with_goals(GoalAccess::Reads);
        let elsewhere = in_space(UserId::new(Uuid::now_v7()), owner, reads_goals);
        let elsewhere = elsewhere.owner_scope().ok_or("a member's scope")?;
        assert_eq!(route_rows(pg, elsewhere).await?, 0);
        let refused = answers(pg, guest, &near(current, 1)).await;
        let refused = refused.expect_err("a vector of the model before");
        let refused = refused.downcast_ref::<StorageError>();
        let stale = matches!(refused, Some(StorageError::RouteRevisionStale(_)));
        assert!(stale, "{refused:?}");
    }
    let named = index.versions_named.lock().unwrap();
    let [head, versions, of_the_space, stale] = &named[..] else {
        panic!("one question for each search: {named:?}");
    };
    assert_eq!((head.len(), versions.len()), (1, 2), "{named:?}");
    assert!(versions.contains(&head[0]), "{named:?}");
    assert!(of_the_space.is_empty(), "{named:?}");
    assert_eq!(stale, head);
    Ok(())
}

/// What the index answers is a proposal: the store drops a Goal of somebody else
/// that the index names among the reader's own, and one whose vectors it never
/// committed.
#[tokio::test]
async fn the_store_decides_on_the_goals_an_index_names() -> TestResult {
    let index = Arc::new(InMemoryVectorIndex::default());
    let (pg, _db) = fresh_pg_host_index("proxiima_goal_search_admit", index.clone()).await;
    let [me, other] = [(); 2].map(|()| OwnerId::from(UserId::new(Uuid::now_v7())));
    let [mine, renewed] = ["mine", "renewed"].map(TestGoal::new);
    let mine = mine.create(&pg, me).await?;
    let renewed = renewed.create(&pg, me).await?;
    let foreign = TestGoal::new("foreign").create(&pg, other).await?;
    for (owner, goal, score) in [
        (me, &mine, 0.7),
        (me, &renewed, 0.8),
        (other, &foreign, 0.9),
    ] {
        embed(&pg, owner, GoalId::new(goal.t), score).await?;
    }
    let near = MemorySearchRequest {
        mode: SearchMode::Semantic,
        semantic: Some(vector(1.0)),
        ..asked(me, Some(EntityKind::Goal), "no word of it")
    };
    let own = owner_scope_for_tests(&[me]);
    assert_eq!(answers(&pg, &own, &near).await?, [renewed.t, mine.t]);

    let committed: i64 = sqlx::query_scalar(
        "SELECT vector_generation FROM proxiima_core.embedding_heads WHERE entity_id = $1",
    )
    .bind(foreign.t)
    .fetch_one(pg.pool_for_tests())
    .await?;
    let foreign = VectorMetadataTarget {
        key: VectorKey {
            entity_id: foreign.t,
            space: vector(1.0).space().clone(),
        },
        generation: committed,
    };
    index.set_owner(&[foreign], me, 1_000).await?;
    let renewed = EmbeddableEntityRef::Goal(GoalId::new(renewed.t));
    index
        .put(renewed, me, 2, 1_000, true, &[vector(1.0)])
        .await?;
    let filter = VectorCandidateFilter {
        owners: vec![me],
        kind: VectorCandidateKind::Goal,
        ..VectorCandidateFilter::default()
    };
    let named = index.nearest(&filter, &vector(1.0), 8).await?.candidates;
    assert_eq!(named.len(), 3, "the index names all three");
    assert_eq!(answers(&pg, &own, &near).await?, [mine.t]);
    Ok(())
}

/// A search by vector asks the row policy about the Goals of the Owner it
/// searches alone. For a Goal of anybody else the policy looks up whom it is
/// shared with, so a large store would pay for every Goal it holds.
#[tokio::test]
async fn a_search_by_vector_leaves_the_goals_of_others_alone() -> TestResult {
    const EACH: usize = 60;
    let db = format!("proxiima_test_{}", Uuid::now_v7().simple());
    create_core_db(&db).await?;
    let result: TestResult<(i64, i64)> = async {
        let pg = PgStorage::connect_for_tests(db_url(&db)).await?;
        let [owner, other] = [(); 2].map(|()| OwnerId::from(UserId::new(Uuid::now_v7())));
        for holder in [owner, other] {
            for n in 0..EACH {
                let goal = TestGoal::new(&n.to_string()).create(&pg, holder).await?;
                embed(&pg, holder, GoalId::new(goal.t), 0.5).await?;
            }
        }
        let mut tx = pg.pool_for_tests().begin().await?;
        sqlx::raw_sql(
            "ANALYZE proxiima_core.goal, proxiima_core.goal_head;
             SET LOCAL track_functions = 'all';
             SET LOCAL ROLE proxiima_search",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "SELECT set_config('app.proxiima_scope', 'owner', true),
                    set_config('app.read_goal', '{' || $1 || '}', true),
                    set_config('app.goal_subject', $1, true)",
        )
        .bind(owner.into_inner().to_string())
        .execute(&mut *tx)
        .await?;
        let found: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.vector_candidates_d384(
                 $1, 'goal-search', $2, 100, true, NULL, 'goal')",
        )
        .bind(vec![owner.into_inner()])
        .bind(pgvector::Vector::from(vector(1.0).values().to_vec()))
        .fetch_one(&mut *tx)
        .await?;
        let asked: i64 = sqlx::query_scalar(
            "SELECT COALESCE(sum(calls), 0)::bigint FROM pg_stat_xact_user_functions
              WHERE schemaname = 'proxiima_core' AND funcname = 'goal_read_admitted'",
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.rollback().await?;
        Ok((found, asked))
    }
    .await;
    drop_db(&db).await?;
    assert_eq!(result?, (i64::try_from(EACH)?, 0));
    Ok(())
}

fn vector(score: f32) -> SpaceVector {
    let mut values = vec![0.0; EmbeddingDim::D384.width()];
    values[0] = score;
    values[1] = (1.0 - score * score).sqrt();
    let space = EmbeddingSpace::new("goal-search", EmbeddingDim::D384);
    SpaceVector::new(space, values).expect("384 wide")
}

async fn embed(
    pg: &PgStorage,
    owner: OwnerId,
    entity: impl EmbeddingTarget,
    score: f32,
) -> TestResult {
    let chunks = vec![vector(score).values().to_vec()];
    create_embedding_of(pg, owner, entity, "goal-search", chunks).await?;
    Ok(())
}
