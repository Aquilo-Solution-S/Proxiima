//! Goal series selectors, mutation-safe paging, and Fact reference filters.
#![allow(clippy::missing_errors_doc, clippy::too_many_lines)]

use proxiima_core::read_models::MemorySchemaSpec;
use proxiima_core::storage_ports::{FactIngestPort, MemoryReadPort, OwnerWritePermit};
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::fact_ingest::{
    AuthorizedFactWrite, AuthorizedNodeLinks, FactWriteCommand,
};
use proxiima_core::verbs::goal_write::GoalState;
use proxiima_core::verbs::query::{EntityKind, QueryRequest, SupersessionStatus};
use proxiima_core::{
    EdgeEndpoint, GoalId, MemoryId, MemoryKind, OwnerId, SchemaId, SchemaVersion, UserId,
};
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::{TestGoal, create_group, fresh_pg};
use proxiima_storage_pg::verbs::goal_timeseries::{GoalWriteCommand, GoalWriteOutcome, write_goal};
use uuid::Uuid;

const FACT_SCHEMA: &str = "core/test-fact-v1";
const OTHER_SCHEMA: &str = "core/other-test-fact-v1";

type TestError = Box<dyn std::error::Error>;

fn owner() -> OwnerId {
    OwnerId::from(UserId::new(Uuid::now_v7()))
}

fn schemas() -> Vec<MemorySchemaSpec> {
    [FACT_SCHEMA, OTHER_SCHEMA]
        .map(|schema| {
            MemorySchemaSpec::new(
                EntityKind::Fact,
                SchemaId::new(schema.into()),
                SchemaVersion::new(1),
                None,
            )
        })
        .into()
}

fn fact_draft(schema: &str, handle: Option<Uuid>) -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new(schema.into()),
        schema_version: SchemaVersion::new(1),
        handle,
        source_id: None,
        ingest_key: None,
        payload: Vec::new(),
        rendered_text: None,
        lexical_language: None,
        receipt: None,
        occurred_at: None,
        citation: None,
        additional_references: Vec::new(),
        refs: Vec::new(),
        blob_id: None,
        kind: proxiima_core::MemoryKind::Fact,
        request: None,
    }
}

async fn fact(pg: &PgStorage, owner: OwnerId, schema: &str, targets: &[Uuid]) -> MemoryId {
    let permit = OwnerWritePermit::new_for_tests(owner, MemoryKind::Fact);
    let draft = fact_draft(schema, None);
    let links = AuthorizedNodeLinks::new_for_tests(
        Vec::new(),
        targets
            .iter()
            .map(|t| EdgeEndpoint::goal(GoalId::new(*t)))
            .collect(),
    );
    let authorized =
        AuthorizedFactWrite::new_with_links_for_tests(permit, draft, None, Vec::new(), links);
    pg.ingest_authorized_fact_atomic(&authorized, &proxiima_core::WriteSpaces::declined())
        .await
        .unwrap()
        .memory_id
}

async fn goal(
    pg: &PgStorage,
    owner: OwnerId,
    handle: Option<Uuid>,
    state: GoalState,
) -> GoalWriteOutcome {
    let close_fact_t = if matches!(state, GoalState::Achieved | GoalState::Abandoned) {
        Some(fact(pg, owner, FACT_SCHEMA, &[]).await.into_inner())
    } else {
        None
    };
    let mut tx = pg.pool_for_tests().begin().await.unwrap();
    let result = write_goal(
        &mut tx,
        &owner,
        proxiima_storage_pg::test_fixtures::writer(),
        &GoalWriteCommand {
            prerequisite_handles: Vec::new(),
            handle,
            schema_id: "core/task-v1".into(),
            title: "goal read fixture".into(),
            text: None,
            state,
            request_id: proxiima_storage_pg::test_fixtures::goal_request_key(
                &Uuid::now_v7().to_string(),
            ),
            close_fact_t,

            motivated_by: Vec::new(),
            dependency_t: Vec::new(),
            evidence_t: Vec::new(),
            evidence_cleared: false,
            mint_write_act: false,
            write_act_t: None,
            parent_handle: None,
        },
        1,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    result
}

#[tokio::test]
async fn goal_handles_find_latest_and_open_pages_survive_lifecycle_writes() -> Result<(), TestError>
{
    let (pg, _db) = fresh_pg("proxiima_goal_reads").await;
    let reader = owner();
    let reader_scope = owner_scope_for_tests(&[reader]);
    let a = goal(&pg, reader, None, GoalState::Active).await;
    let a_paused = goal(&pg, reader, Some(a.handle), GoalState::Paused).await;
    let a_resumed = goal(&pg, reader, Some(a.handle), GoalState::Active).await;
    let b = goal(&pg, reader, None, GoalState::Active).await;
    let c = goal(&pg, reader, None, GoalState::Active).await;
    let terminal = goal(&pg, reader, None, GoalState::Abandoned).await;
    let foreign = goal(&pg, owner(), None, GoalState::Active).await;
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    req.goal_handles = vec![a.handle, b.handle, foreign.handle, Uuid::now_v7()];
    let heads = pg
        .query_memories(Some(&reader_scope), &[reader], &req, &[])
        .await?;
    assert_eq!(
        heads
            .goals
            .iter()
            .map(|g| g.id.into_inner())
            .collect::<Vec<_>>(),
        [b.t, a_resumed.t]
    );
    for absent in [foreign.handle, Uuid::now_v7()] {
        req.goal_handles = vec![absent];
        assert!(
            pg.query_memories(Some(&reader_scope), &[reader], &req, &[])
                .await?
                .goals
                .is_empty()
        );
    }
    req.goal_handles = vec![a.handle];
    req.schema_id = Some(SchemaId::new("core/task-v1".into()));
    assert_eq!(
        pg.query_memories(Some(&reader_scope), &[reader], &req, &[])
            .await?
            .goals[0]
            .id
            .into_inner(),
        a_resumed.t
    );
    req.schema_id = Some(SchemaId::new("core/other-goal-v1".into()));
    assert!(
        pg.query_memories(Some(&reader_scope), &[reader], &req, &[])
            .await?
            .goals
            .is_empty()
    );

    req.schema_id = None;
    req.goal_handles.clear();
    req.goal_states = [GoalState::Active, GoalState::Paused].into();
    req.limit = 1;
    let page = pg
        .query_memories(Some(&reader_scope), &[reader], &req, &[])
        .await?;
    assert_eq!(page.goals[0].handle, c.handle);
    let c_paused = goal(&pg, reader, Some(c.handle), GoalState::Paused).await;
    let a_paused_again = goal(&pg, reader, Some(a.handle), GoalState::Paused).await;
    let mut seen = vec![page.goals[0].handle];
    req.page.after = page.next_cursor;
    loop {
        let page = pg
            .query_memories(Some(&reader_scope), &[reader], &req, &[])
            .await?;
        seen.extend(page.goals.iter().map(|g| g.handle));
        assert!(
            seen.len() <= 3,
            "no duplicate series after lifecycle changes"
        );
        let Some(cursor) = page.next_cursor else {
            break;
        };
        req.page.after = Some(cursor);
    }
    assert_eq!(seen, [c.handle, b.handle, a.handle]);

    req.supersession = SupersessionStatus::IncludeSuperseded;
    req.goal_states.clear();
    req.page.after = None;
    let mut history = Vec::new();
    loop {
        let page = pg
            .query_memories(Some(&reader_scope), &[reader], &req, &[])
            .await?;
        history.extend(page.goals.iter().map(|g| (g.handle, g.id.into_inner())));
        assert!(history.len() <= 8);
        let Some(cursor) = page.next_cursor else {
            break;
        };
        req.page.after = Some(cursor);
    }
    let mut expected = [
        a,
        a_paused,
        a_resumed,
        b,
        c,
        terminal,
        c_paused,
        a_paused_again,
    ]
    .iter()
    .map(|g| (g.handle, g.t))
    .collect::<Vec<_>>();
    expected.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(history, expected);
    Ok(())
}

// Fact Goal filters match references to any readable revision of a selected series before page limiting.
#[tokio::test]
async fn fact_goal_series_filters_match_all_versions_before_paging_and_respect_scope()
-> Result<(), TestError> {
    let (pg, _db) = fresh_pg("proxiima_goal_fact_reads").await;
    let reader = owner();
    let reader_scope = owner_scope_for_tests(&[reader]);
    let foreign_owner = owner();
    let a = goal(&pg, reader, None, GoalState::Active).await;
    let a_paused = goal(&pg, reader, Some(a.handle), GoalState::Paused).await;
    let b = goal(&pg, reader, None, GoalState::Active).await;
    let hidden = goal(&pg, foreign_owner, None, GoalState::Active).await;
    let old = fact(&pg, reader, FACT_SCHEMA, &[a.t]).await;
    let latest = fact(&pg, reader, FACT_SCHEMA, &[a_paused.t]).await;
    let both = fact(&pg, reader, FACT_SCHEMA, &[a.t, b.t]).await;
    let b_only = fact(&pg, reader, FACT_SCHEMA, &[b.t]).await;
    let other_schema = fact(&pg, reader, OTHER_SCHEMA, &[a.t]).await;
    fact(&pg, foreign_owner, FACT_SCHEMA, &[a.t]).await;
    fact(&pg, reader, FACT_SCHEMA, &[hidden.t]).await;
    // Newer unrelated rows must not consume any slot in the filtered pages.
    for _ in 0..8 {
        fact(&pg, reader, FACT_SCHEMA, &[]).await;
    }
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Fact);
    req.schema_id = Some(SchemaId::new(FACT_SCHEMA.into()));
    req.referenced_goal_handles = vec![a.handle];
    req.limit = 1;
    for supersession in [
        SupersessionStatus::HeadsOnly,
        SupersessionStatus::IncludeSuperseded,
    ] {
        req.supersession = supersession;
        req.page.after = None;
        let mut seen = Vec::new();
        loop {
            let page = pg
                .query_memories(Some(&reader_scope), &[reader], &req, &schemas())
                .await?;
            seen.extend(page.memories.iter().map(|m| m.id));
            assert!(seen.len() <= 3);
            let Some(cursor) = page.next_cursor else {
                break;
            };
            req.page.after = Some(cursor);
        }
        assert_eq!(seen, [both, latest, old]);
    }
    req.page.after = None;
    req.limit = 100;
    req.referenced_goal_handles.push(b.handle);
    let rows = pg
        .query_memories(Some(&reader_scope), &[reader], &req, &schemas())
        .await?;
    assert_eq!(
        rows.memories.iter().map(|m| m.id).collect::<Vec<_>>(),
        [b_only, both, latest, old]
    );
    req.schema_id = Some(SchemaId::new(OTHER_SCHEMA.into()));
    assert_eq!(
        pg.query_memories(Some(&reader_scope), &[reader], &req, &schemas())
            .await?
            .memories[0]
            .id,
        other_schema
    );
    req.schema_id = None;
    for handle in [hidden.handle, Uuid::now_v7()] {
        req.referenced_goal_handles = vec![handle];
        assert!(
            pg.query_memories(Some(&reader_scope), &[reader], &req, &schemas())
                .await?
                .memories
                .is_empty()
        );
    }
    req.referenced_goal_handles = vec![a.handle];
    req.entity_kind = Some(EntityKind::Abstraction);
    assert!(
        pg.query_memories(Some(&reader_scope), &[reader], &req, &schemas())
            .await?
            .memories
            .is_empty()
    );
    Ok(())
}

/// Around a Goal read by its series, a memory that names any version is listed
/// with the version it names, and both Goal pin columns are matched through
/// their GIN index. Around one version, only a memory that names it is.
///
/// The plan is measured without row-level security, on the administrator's
/// connection. `&&` is not `LEAKPROOF`, so under forced row-level security
/// PostgreSQL may not use the indexes.
#[tokio::test]
async fn a_goal_series_star_matches_every_version_through_the_pin_indexes() -> Result<(), TestError>
{
    use super::hot_path_plans::{gin_index_cond, seed_projection_corpus};
    use proxiima_core::EntityRef;
    use proxiima_core::verbs::query::PinStar;

    let (pg, _db) = fresh_pg("proxiima_goal_series_star").await;
    let reader = owner();
    let scope = owner_scope_for_tests(&[reader]);
    let first = goal(&pg, reader, None, GoalState::Active).await;
    let head = goal(&pg, reader, Some(first.handle), GoalState::Paused).await;
    let other = goal(&pg, reader, None, GoalState::Active).await;
    let on_first = fact(&pg, reader, FACT_SCHEMA, &[first.t]).await;
    let on_both = fact(&pg, reader, FACT_SCHEMA, &[first.t, head.t, other.t]).await;
    fact(&pg, reader, FACT_SCHEMA, &[other.t]).await;
    fact(&pg, owner(), FACT_SCHEMA, &[first.t]).await;

    let series = PinStar::GoalSeries(GoalId::new(head.t));
    let version = PinStar::Version(EntityRef::Goal(GoalId::new(head.t)));
    let every = vec![(on_first, first.t), (on_both, first.t), (on_both, head.t)];
    for (star, expected) in [(series, every), (version, vec![(on_both, head.t)])] {
        let named: Vec<_> = pg
            .surrounding_pins(Some(&scope), &[reader], star, 0, 100)
            .await?
            .into_iter()
            .map(|pin| (pin.source, pin.target, pin.field))
            .collect();
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(memory, goal)| {
                (
                    EntityRef::Memory(memory),
                    EntityRef::Goal(GoalId::new(goal)),
                    "goal_refs".to_owned(),
                )
            })
            .collect();
        assert_eq!(named, expected, "{star:?}");
    }

    let pool = pg.pool_for_tests();
    seed_projection_corpus(pool, reader, "haystack", 5000).await?;
    // Flush the GIN pending lists and count the rows the planner weighs.
    sqlx::query("VACUUM (ANALYZE) proxiima_core.memory, proxiima_core.memory_head")
        .execute(pool)
        .await?;
    let mut explained = proxiima_core::SqlText::new("EXPLAIN (FORMAT JSON) ");
    explained.push_text(&proxiima_storage_pg::verbs::query::surrounding_pins_sql_for_tests(series));
    let plan: serde_json::Value = sqlx::query_scalar(explained)
        .bind(head.t)
        .bind(vec![reader.into_inner()])
        .bind(0_i64)
        .bind(100_i64)
        .fetch_one(pool)
        .await?;
    for (index, column) in [
        ("memory_goal_refs_gin", "goal_refs &&"),
        ("memory_guided_by_gin", "guided_by &&"),
    ] {
        let cond = gin_index_cond(&plan, index)
            .unwrap_or_else(|| panic!("the plan never reaches {index}: {plan}"));
        assert!(cond.contains(column), "{index}: {cond}");
    }
    Ok(())
}

struct Verifier(proxiima_core::OwnerRoles);

#[async_trait::async_trait]
impl proxiima_core::Authenticator for Verifier {
    async fn authenticate(
        &self,
        _: &proxiima_core::Credentials,
    ) -> Result<proxiima_core::AuthzContext, proxiima_core::AuthError> {
        Ok(proxiima_core::AuthzContext::server_resolved(
            self.0.clone(),
            proxiima_core::AuthPath::HostBearer,
        ))
    }
}

// Fact Goal filters match references to any readable revision of a selected series before page limiting.
#[tokio::test]
async fn goal_reference_filters_preserve_kind_and_owner_nondisclosure_under_rls()
-> Result<(), TestError> {
    use proxiima_core::{Credentials, GroupId, OwnerRoles, Role};
    use proxiima_pg_testkit::SplitRoleDb;
    use proxiima_storage_pg::{PgPoolConfig, PgTuning};

    let db = SplitRoleDb::create("proxiima_goal_rls", &[]).await?;
    let platform = proxiima_storage_pg::PgMigrationStorage::connect_with_config(
        db.platform_url(),
        PgPoolConfig::default(),
        PgTuning::default(),
    )
    .await?;
    platform.run_migrations().await?;
    let admin = sqlx::PgPool::connect(&db.admin_url()).await?;
    let runtime = PgStorage::connect_for_tests(db.runtime_url().to_owned()).await?;
    let owner_ids = [(); 3].map(|()| OwnerId::from(GroupId::new(Uuid::now_v7())));
    let mut handles = Vec::new();
    let mut versions = Vec::new();
    for owner in owner_ids {
        create_group(&admin, owner.as_group()).await?;
        let goal = TestGoal::new(&Uuid::now_v7().to_string())
            .create(&runtime, owner)
            .await?;
        handles.push(goal.handle);
        versions.push(goal.t);
    }
    let mut facts = Vec::new();
    for (source, target) in [
        (owner_ids[0], versions[0]),
        (owner_ids[1], versions[1]),
        (owner_ids[2], versions[0]),
        (owner_ids[0], versions[2]),
    ] {
        facts.push(fact(&runtime, source, FACT_SCHEMA, &[target]).await);
    }
    let authz = proxiima_core::authenticate(
        &Verifier(OwnerRoles::for_subject(
            UserId::new(Uuid::now_v7()),
            [
                (owner_ids[0], Role::viewer()),
                (owner_ids[1], Role::ingest()),
            ],
        )?),
        &Credentials::Bearer("goal-rls-fixture".into()),
    )
    .await?;
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    req.goal_handles = handles.clone();
    let goals = runtime
        .query_memories(authz.owner_scope(), &owner_ids, &req, &[])
        .await?;
    assert_eq!(
        goals.goals.iter().map(|g| g.handle).collect::<Vec<_>>(),
        [handles[0]]
    );

    req.entity_kind = Some(EntityKind::Fact);
    req.goal_handles.clear();
    req.referenced_goal_handles = handles.clone();
    for supersession in [
        SupersessionStatus::HeadsOnly,
        SupersessionStatus::IncludeSuperseded,
    ] {
        req.supersession = supersession;
        let visible = runtime
            .query_memories(authz.owner_scope(), &owner_ids, &req, &schemas())
            .await?;
        assert_eq!(
            visible.memories.iter().map(|m| m.id).collect::<Vec<_>>(),
            [facts[0]]
        );
        for handle in [handles[1], handles[2], Uuid::now_v7()] {
            req.referenced_goal_handles = vec![handle];
            assert!(
                runtime
                    .query_memories(authz.owner_scope(), &owner_ids, &req, &schemas())
                    .await?
                    .memories
                    .is_empty()
            );
        }
        req.referenced_goal_handles = handles.clone();
    }
    runtime.pool_for_tests().close().await;
    platform.clone_pool_for_backend().close().await;
    admin.close().await;
    Ok(())
}

/// A goal page is the newest series across every readable owner, in pages that
/// neither repeat nor skip a series, and never shows an owner the reader lacks.
#[tokio::test]
async fn goal_pages_merge_the_heads_of_every_readable_owner() -> Result<(), TestError> {
    let (pg, _db) = fresh_pg("proxiima_goal_owner_merge").await;
    let (one, two, outsider) = (owner(), owner(), owner());
    let scope = owner_scope_for_tests(&[one, two]);
    let mut written = Vec::new();
    for writer in [one, two, outsider, one, outsider, two, one, two, one] {
        let goal = goal(&pg, writer, None, GoalState::Active).await;
        if writer != outsider {
            written.push(goal.handle);
        }
    }
    written.sort_unstable_by(|a, b| b.cmp(a));
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(EntityKind::Goal);
    req.limit = 2;
    let mut seen = Vec::new();
    loop {
        let page = pg
            .query_memories(Some(&scope), &[one, two], &req, &[])
            .await?;
        seen.extend(page.goals.iter().map(|goal| goal.handle));
        assert!(
            seen.len() <= written.len(),
            "no series repeats across pages"
        );
        let Some(cursor) = page.next_cursor else {
            break;
        };
        req.page.after = Some(cursor);
    }
    assert_eq!(seen, written);
    Ok(())
}

/// `memory_handles` selects series, and the page finds each series' readable
/// head when it runs: a version written to a selected series changes the head
/// the page returns, never whether the series is returned.
#[tokio::test]
async fn memory_handles_find_each_selected_series_head() -> Result<(), TestError> {
    let (pg, _db) = fresh_pg("proxiima_memory_handle_reads").await;
    let reader = owner();
    let scope = owner_scope_for_tests(&[reader]);
    let first = fact(&pg, reader, FACT_SCHEMA, &[]).await;
    let unselected = fact(&pg, reader, FACT_SCHEMA, &[]).await;
    let foreign = fact(&pg, owner(), FACT_SCHEMA, &[]).await;
    let handle_of = |t: MemoryId| {
        let pool = pg.pool_for_tests().clone();
        async move {
            sqlx::query_scalar::<_, Uuid>("SELECT handle FROM proxiima_core.memory WHERE t = $1")
                .bind(t.into_inner())
                .fetch_one(&pool)
                .await
        }
    };
    let (series, foreign_series) = (handle_of(first).await?, handle_of(foreign).await?);
    let mut req = QueryRequest::readable();
    req.memory_handles = vec![series, foreign_series];
    let heads = |page: proxiima_core::verbs::query::QueryResponse| {
        page.memories.iter().map(|m| m.id).collect::<Vec<_>>()
    };
    let page = pg
        .query_memories(Some(&scope), &[reader], &req, &schemas())
        .await?;
    assert_eq!(
        heads(page),
        vec![first],
        "the readable selected series only"
    );

    let permit = OwnerWritePermit::new_for_tests(reader, MemoryKind::Fact);
    let second = pg
        .ingest_fact_atomic(&permit, &fact_draft(FACT_SCHEMA, Some(series)), None)
        .await?
        .memory_id;
    let page = pg
        .query_memories(Some(&scope), &[reader], &req, &schemas())
        .await?;
    assert_eq!(heads(page), vec![second], "the new head of the same series");
    assert_ne!(unselected, second);
    Ok(())
}

/// `Proxiima.Query.id_read_stays_on_named_streams`: an exact-id read answers
/// only the streams it names ids for, so a Goal-only id read reads no memory
/// row, and an unrelated row the reader cannot project (here a schema missing
/// from its list) cannot fail it.
#[tokio::test]
async fn goal_id_hydration_reads_no_memory_rows() -> Result<(), TestError> {
    let (pg, _db) = fresh_pg("proxiima_goal_id_hydration").await;
    let reader = owner();
    let scope = owner_scope_for_tests(&[reader]);
    let target = goal(&pg, reader, None, GoalState::Active).await;
    let target_id = GoalId::new(target.t);
    let named = fact(&pg, reader, FACT_SCHEMA, &[]).await;
    for _ in 0..3 {
        fact(&pg, reader, OTHER_SCHEMA, &[]).await;
    }
    let fact_schema_only: Vec<_> = schemas()
        .into_iter()
        .filter(|spec| spec.schema_id.as_str() == FACT_SCHEMA)
        .collect();
    let mut req = QueryRequest::readable();
    req.goal_ids = vec![target_id];
    req.supersession = SupersessionStatus::IncludeSuperseded;
    req.include_payloads = false;
    req.limit = 5;
    for (label, specs) in [
        ("one schema", fact_schema_only.clone()),
        ("every schema", schemas()),
    ] {
        let answer = pg
            .query_memories(Some(&scope), &[reader], &req, &specs)
            .await
            .map_err(|error| format!("{label}: {error}"))?;
        assert!(answer.memories.is_empty(), "{label}: {:?}", answer.memories);
        let goals: Vec<_> = answer.goals.iter().map(|row| row.id).collect();
        assert_eq!(goals, vec![target_id], "{label}");
    }

    req.memory_ids = vec![named];
    let mixed = pg
        .query_memories(Some(&scope), &[reader], &req, &fact_schema_only)
        .await?;
    let memories: Vec<_> = mixed.memories.iter().map(|row| row.id).collect();
    assert_eq!(memories, vec![named], "a mixed read names its memory");
    let goals: Vec<_> = mixed.goals.iter().map(|row| row.id).collect();
    assert_eq!(goals, vec![target_id], "and its Goal");

    req.goal_ids.clear();
    let memory_only = pg
        .query_memories(Some(&scope), &[reader], &req, &fact_schema_only)
        .await?;
    assert!(memory_only.goals.is_empty(), "{:?}", memory_only.goals);
    Ok(())
}
