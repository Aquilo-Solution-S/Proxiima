//! Goal series selectors, mutation-safe paging, and Fact reference filters.
#![allow(clippy::missing_errors_doc, clippy::too_many_lines)]

use std::collections::HashSet;

use proxiima_core::read_models::MemorySchemaSpec;
use proxiima_core::storage_ports::{
    FactIngestPort, MemoryAuthoringPort, MemoryReadPort, OwnerWritePermit, PinTargetKind,
};
use proxiima_core::test_fixtures::{authenticated_context, owner_scope_for_tests};
use proxiima_core::verbs::fact_ingest::{
    AuthorizedFactWrite, AuthorizedNodeLinks, FactWriteCommand,
};
use proxiima_core::verbs::goal_write::GoalState;
use proxiima_core::verbs::query::{EntityKind, PinStar, QueryRequest, SupersessionStatus};
use proxiima_core::{
    AccessCeiling, AuthPath, AuthzContext, EdgeEndpoint, EdgeKind, EdgeScope, EntityRef,
    GoalAccess, GoalId, InboundPinFilter, MemoryId, MemoryKind, OwnerId, OwnerScope, Role,
    SchemaId, SchemaVersion, SqlText, UserId,
};
use proxiima_storage_pg::pin_fields::{any_overlap, inbound_overlap};
use proxiima_storage_pg::test_fixtures::{
    TestGoal, TestNote, TestUpload, create_external_origin, create_group, create_user, fresh_pg,
    insert_goal_grant,
};
use proxiima_storage_pg::verbs::goal_timeseries::{GoalWriteCommand, GoalWriteOutcome, write_goal};
use proxiima_storage_pg::verbs::query::{
    inbound_pin_sql_for_tests, surrounding_pins_sql_for_tests,
};
use proxiima_storage_pg::{PgStorage, begin_owner_transaction};
use uuid::Uuid;

use super::hot_path_plans::{memory_tuples_read, seed_projection_corpus};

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
/// with the version it names. Around one version, only a memory that names it
/// is.
#[tokio::test]
async fn a_goal_series_star_matches_every_version() -> Result<(), TestError> {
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
    Ok(())
}

/// A memory of `kind` that names the Goal version `goal`, made from `origins`;
/// a version of `handle` where one is given.
async fn naming(
    pg: &PgStorage,
    owner: OwnerId,
    kind: MemoryKind,
    handle: Option<Uuid>,
    origins: Vec<EdgeEndpoint>,
    goal: Uuid,
) -> MemoryId {
    let authorized = AuthorizedFactWrite::new_with_links_for_tests(
        OwnerWritePermit::admin_for_tests(owner),
        FactWriteCommand {
            kind,
            ..fact_draft(FACT_SCHEMA, handle)
        },
        None,
        Vec::new(),
        AuthorizedNodeLinks::new_for_tests(origins, vec![EdgeEndpoint::goal(GoalId::new(goal))]),
    );
    pg.ingest_authorized_fact_atomic(&authorized, &proxiima_core::WriteSpaces::declined())
        .await
        .unwrap()
        .memory_id
}

fn scope_of(subject: UserId, roles: &[(OwnerId, Role)]) -> OwnerScope {
    authenticated_context(AuthzContext::for_subject_with_role(
        subject,
        roles.iter().copied(),
        AuthPath::HostBearer,
    ))
    .owner_scope()
    .expect("a sealed scope")
    .clone()
}

/// Around a star the serving role reads the memories that name it and the
/// star itself, however many others its owner holds, each with an external
/// origin of its own. The Goal has many versions, from which PostgreSQL
/// expects many matches. Repeated in one session, so a plan that PostgreSQL
/// keeps after some runs is held as well.
#[tokio::test]
async fn surroundings_read_only_the_memories_around_the_star() -> Result<(), TestError> {
    const REVISIONS: i32 = 20;
    const OTHER_MEMORIES: i32 = 4_000;
    const READ_AT_MOST: i64 = 60;
    let (pg, _db) = fresh_pg("proxiima_surroundings_work").await;
    let reader = owner();
    let first = goal(&pg, reader, None, GoalState::Active).await;
    let mut head = goal(&pg, reader, Some(first.handle), GoalState::Paused).await;
    for revision in 1..REVISIONS {
        let state = if revision % 2 == 0 {
            GoalState::Paused
        } else {
            GoalState::Active
        };
        head = goal(&pg, reader, Some(first.handle), state).await;
    }
    let source = naming(&pg, reader, MemoryKind::Fact, None, Vec::new(), first.t).await;
    let from_source = vec![EdgeEndpoint::memory(MemoryKind::Fact, source)];
    let derived = naming(
        &pg,
        reader,
        MemoryKind::Abstraction,
        None,
        from_source,
        head.t,
    )
    .await;
    seed_projection_corpus(pg.pool_for_tests(), reader, "haystack", OTHER_MEMORIES).await?;
    // Raw INSERT on purpose: bulk volume.
    sqlx::query(
        "INSERT INTO proxiima_core.memory_external_origin (t, memory, edge_kind)
         SELECT t, uuidv7(), 'origin' FROM proxiima_core.memory",
    )
    .execute(pg.pool_for_tests())
    .await?;
    create_external_origin(pg.pool_for_tests(), derived, source.into_inner()).await?;
    // Flush the GIN pending lists and count the rows the planner weighs.
    sqlx::query(
        "VACUUM (ANALYZE) proxiima_core.memory, proxiima_core.memory_head, \
         proxiima_core.memory_external_origin",
    )
    .execute(pg.pool_for_tests())
    .await?;

    let goal_head = GoalId::new(head.t);
    let mut tx = begin_owner_transaction(
        &pg.clone_pool_for_backend(),
        &owner_scope_for_tests(&[reader]),
    )
    .await?;
    for (star, id, pins) in [
        (PinStar::GoalSeries(goal_head), head.t, 2),
        (PinStar::Version(EntityRef::Goal(goal_head)), head.t, 1),
        // Its own Goal pin and external origin, and the Abstraction's origin
        // in either table.
        (
            PinStar::Version(EntityRef::Memory(source)),
            source.into_inner(),
            4,
        ),
    ] {
        for run in 0..8 {
            let before = memory_tuples_read(&mut tx).await?;
            let found = sqlx::query(surrounding_pins_sql_for_tests(star))
                .bind(id)
                .bind(vec![reader.into_inner()])
                .bind(0_i64)
                .bind(100_i64)
                .fetch_all(&mut *tx)
                .await?;
            let read = memory_tuples_read(&mut tx).await? - before;
            assert_eq!(found.len(), pins, "{star:?}, run {run}");
            assert!(
                read <= READ_AT_MOST,
                "{star:?}, run {run}: read {read} memory rows beside {OTHER_MEMORIES} others"
            );
        }
    }
    tx.rollback().await?;
    Ok(())
}

/// `proxiima_core.memories_naming` runs as a role that reads every memory. A
/// direct call by the serving role returns exactly the ids that the row
/// policy shows the same caller. The surroundings list the heads among them.
/// A head is shown to the readers of its owner alone, so the holder of a Goal
/// grant finds the published memory by id and in no surroundings.
#[tokio::test]
async fn memories_naming_returns_the_ids_its_caller_reads_and_no_other() -> Result<(), TestError> {
    let (pg, _db) = fresh_pg("proxiima_memories_naming").await;
    let (home, elsewhere, guest) = (owner(), owner(), UserId::new(Uuid::now_v7()));
    let named = goal(&pg, home, None, GoalState::Active).await;
    let fact_of = |owner, handle| naming(&pg, owner, MemoryKind::Fact, handle, Vec::new(), named.t);
    let observed = fact_of(home, None).await;
    let derived = naming(
        &pg,
        home,
        MemoryKind::Abstraction,
        None,
        vec![EdgeEndpoint::memory(MemoryKind::Fact, observed)],
        named.t,
    )
    .await;
    let judged = naming(
        &pg,
        home,
        MemoryKind::Perspective,
        None,
        vec![EdgeEndpoint::memory(MemoryKind::Abstraction, derived)],
        named.t,
    )
    .await;
    let change = fact(&pg, home, "core/goal-change-v1", &[named.t]).await;
    let revised = fact_of(home, None).await;
    let series: Uuid = sqlx::query_scalar("SELECT handle FROM proxiima_core.memory WHERE t = $1")
        .bind(revised.into_inner())
        .fetch_one(pg.pool_for_tests())
        .await?;
    let revision = fact_of(home, Some(series)).await;
    let forgotten = fact_of(home, None).await;
    pg.forget_memory(&OwnerWritePermit::admin_for_tests(home), forgotten)
        .await?;
    let foreign = fact_of(elsewhere, None).await;
    share_with_guest(&pg, named.handle, home, guest, observed).await?;

    let someone = || UserId::new(Uuid::now_v7());
    let cases = [
        (
            "reader",
            scope_of(someone(), &[(home, Role::viewer())]),
            vec![observed, derived, judged, change, revised, revision],
            vec![observed, derived, judged, change, revision],
        ),
        (
            "reader of Facts",
            scope_of(someone(), &[(home, Role::ingest())]),
            vec![observed, revised, revision],
            vec![observed, revision],
        ),
        (
            "holder of a Goal grant",
            scope_of(guest, &[]),
            vec![observed],
            Vec::new(),
        ),
        (
            "stranger",
            scope_of(someone(), &[(elsewhere, Role::viewer())]),
            vec![foreign],
            vec![foreign],
        ),
    ];
    let pool = pg.clone_pool_for_backend();
    let ids = |rows: Vec<Uuid>| rows.into_iter().map(MemoryId::new).collect::<HashSet<_>>();
    let mut by_policy = SqlText::new("SELECT m.t FROM proxiima_core.live_memory m WHERE ");
    by_policy.push_text(&any_overlap("m."));
    for (caller, scope, named_ids, heads) in cases {
        let mut tx = begin_owner_transaction(&pool, &scope).await?;
        for targets in [
            vec![named.t],
            vec![observed.into_inner(), derived.into_inner()],
        ] {
            let direct: Vec<Uuid> = sqlx::query_scalar("SELECT proxiima_core.memories_naming($1)")
                .bind(&targets)
                .fetch_all(&mut *tx)
                .await?;
            let readable: Vec<Uuid> = sqlx::query_scalar(by_policy.clone())
                .bind(&targets)
                .fetch_all(&mut *tx)
                .await?;
            assert_eq!(ids(direct.clone()), ids(readable), "{caller}");
            if targets == [named.t] {
                assert_eq!(ids(direct), named_ids.iter().copied().collect(), "{caller}");
            }
        }
        // Compare one-row pages against the unpaged policy read, including
        // readers who see only some kinds or only a Goal publication.
        // Inbound pages also admit the latest version visible through a Goal
        // grant. The surroundings assertion below uses only owner heads.
        let inbound_heads: Vec<Uuid> = sqlx::query_scalar(
            "SELECT t FROM proxiima_core.memory_head
             UNION SELECT memory_t FROM proxiima_core.goal_visible_memory_heads()",
        )
        .fetch_all(&mut *tx)
        .await?;
        let targets = [named.t, observed.into_inner(), derived.into_inner()];
        let owners = [home.into_inner(), elsewhere.into_inner()];
        for target in [PinTargetKind::Memory, PinTargetKind::Goal] {
            for filter in EdgeKind::ALL
                .into_iter()
                .map(InboundPinFilter::Only)
                .chain(EdgeScope::ALL.into_iter().map(InboundPinFilter::Scope))
            {
                let mut reference = SqlText::new(
                    "SELECT m.t FROM proxiima_core.live_memory m
                      WHERE $1::uuid[] IS NOT NULL AND m.owner_id=ANY($2) AND ",
                );
                reference
                    .push_text(&inbound_overlap("m.", target, filter))
                    .push(" ORDER BY m.t DESC");
                let all: Vec<Uuid> = sqlx::query_scalar(reference)
                    .bind(&targets[..])
                    .bind(&owners[..])
                    .fetch_all(&mut *tx)
                    .await?;
                for status in [
                    SupersessionStatus::HeadsOnly,
                    SupersessionStatus::IncludeSuperseded,
                ] {
                    let mut expected = all.clone();
                    if status == SupersessionStatus::HeadsOnly {
                        expected.retain(|t| inbound_heads.contains(t));
                    }
                    let mut actual = Vec::new();
                    loop {
                        let sql = inbound_pin_sql_for_tests(status, filter, target);
                        let page: Vec<Uuid> = sqlx::query_scalar(sql)
                            .bind(&targets[..])
                            .bind(&owners[..])
                            .bind(actual.last().copied())
                            .bind(1_i64)
                            .fetch_all(&mut *tx)
                            .await?;
                        if page.is_empty() {
                            break;
                        }
                        actual.extend(page);
                        assert!(
                            actual.len() <= expected.len(),
                            "{caller} {target:?} {filter:?} {status:?}"
                        );
                    }
                    assert_eq!(
                        actual, expected,
                        "{caller} {target:?} {filter:?} {status:?}"
                    );
                }
            }
        }
        tx.rollback().await?;

        let star = PinStar::Version(EntityRef::Goal(GoalId::new(named.t)));
        let listed: HashSet<_> = pg
            .surrounding_pins(Some(&scope), &[home, elsewhere], star, 0, 100)
            .await?
            .into_iter()
            .map(|pin| pin.source)
            .collect();
        let heads = heads.into_iter().map(EntityRef::Memory).collect();
        assert_eq!(listed, heads, "{caller}");
    }
    let unscoped: Vec<Uuid> = sqlx::query_scalar("SELECT proxiima_core.memories_naming($1)")
        .bind(vec![named.t])
        .fetch_all(&pool)
        .await?;
    assert_eq!(unscoped, Vec::<Uuid>::new(), "without an owner scope");
    Ok(())
}

/// A listing on the observation clock answers, in the same order, the rows
/// that the plain reading of the rule answers under the caller's row security:
/// the Facts of the named owners that are heads to the caller, newest
/// observation first and the newer id first within one. Asked for one space,
/// two spaces and memories a Goal shows, for heads and for every version,
/// whole, inside a window and past skipped rows.
#[tokio::test]
async fn an_observed_listing_is_the_readable_heads_in_observation_order() -> Result<(), TestError> {
    use proxiima_core::verbs::query::{
        MemorySearchRequest, MemorySearchScope, SearchMode, SearchOrder, SearchTimeBasis,
    };
    let (pg, _db) = fresh_pg("proxiima_observed_listing").await;
    let (home, team, elsewhere, guest) = (owner(), owner(), owner(), UserId::new(Uuid::now_v7()));
    let day = |day| time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(day);
    let note = |on| TestNote::new("Counter", "entrance reading").occurred_at(day(on));
    // Written out of order, with observations that tie within and across spaces.
    for (space, on) in [
        (home, 9),
        (team, 5),
        (home, 3),
        (home, 5),
        (elsewhere, 6),
        (team, 8),
        (home, 5),
        (team, 1),
        (elsewhere, 12),
    ] {
        note(on).create(&pg, space).await?;
    }
    TestUpload::new("reading.txt").create(&pg, home).await?;
    // The version a series left behind was observed after its head.
    let left_behind = note(11).create(&pg, home).await?;
    note(4).handle(left_behind.handle).create(&pg, home).await?;
    let forgotten = note(10).create(&pg, home).await?;
    pg.forget_memory(
        &OwnerWritePermit::admin_for_tests(home),
        forgotten.memory_id,
    )
    .await?;
    // A Goal shows the guest one head, and a version that has had a successor
    // since, which stays the guest's head of that series.
    let shown = goal(&pg, home, None, GoalState::Active).await;
    let head = note(7).create(&pg, home).await?;
    share_with_guest(&pg, shown.handle, home, guest, head.memory_id).await?;
    let earlier = note(2).create(&pg, home).await?;
    publish(&pg, shown.handle, earlier.memory_id).await?;
    note(6).handle(earlier.handle).create(&pg, home).await?;
    note(5).create(&pg, OwnerId::from(guest)).await?;

    let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
    let projections: Vec<_> = registry
        .search_projections()
        .iter()
        .filter(|projection| {
            ["core/agent-note-v1", "core/upload-v1"].contains(&projection.schema_id.as_str())
        })
        .cloned()
        .collect();
    let member = UserId::new(Uuid::now_v7());
    let viewer = Role::viewer();
    let own = OwnerId::from(guest);
    let readers = [
        (
            "one space",
            scope_of(member, &[(home, viewer)]),
            vec![home],
            8,
        ),
        (
            "two spaces",
            scope_of(member, &[(home, viewer), (team, viewer)]),
            vec![home, team],
            11,
        ),
        ("a Goal's guest", scope_of(guest, &[]), vec![own, home], 3),
    ];
    let pool = pg.clone_pool_for_backend();
    for (reader, scope, owners, heads) in readers {
        for supersession in [
            SupersessionStatus::HeadsOnly,
            SupersessionStatus::IncludeSuperseded,
        ] {
            for (since, until) in [(None, None), (Some(day(3)), Some(day(7)))] {
                for (skip, limit) in [(0, 50), (0, 2), (2, 3)] {
                    let mut req = MemorySearchRequest::matching(
                        MemorySearchScope::Readable,
                        "unused".into(),
                        SearchMode::Lexical,
                        limit,
                    );
                    req.query = None;
                    req.kind = Some(EntityKind::Fact);
                    req.order = SearchOrder::Recency;
                    req.time_basis = SearchTimeBasis::Observed;
                    req.read_owners.clone_from(&owners);
                    (req.supersession, req.since, req.until, req.skip) =
                        (supersession, since, until, skip);
                    let listed: Vec<Uuid> = pg
                        .search_memories(Some(&scope), &req, &projections)
                        .await?
                        .results
                        .iter()
                        .map(|hit| hit.memory_id.into_inner())
                        .collect();
                    let mut tx = begin_owner_transaction(&pool, &scope).await?;
                    let by_rule: Vec<Uuid> = sqlx::query_scalar(
                        "SELECT m.t FROM proxiima_core.live_memory m
                          WHERE m.owner_id = ANY($1)
                            AND m.schema_id = ANY(ARRAY['core/agent-note-v1', 'core/upload-v1'])
                            AND ($2::timestamptz IS NULL OR m.occurred_at >= $2)
                            AND ($3::timestamptz IS NULL OR m.occurred_at <= $3)
                            AND ($4 OR m.t IN (SELECT t FROM proxiima_core.memory_head)
                                 OR m.t IN (SELECT memory_t
                                              FROM proxiima_core.goal_visible_memory_heads()))
                          ORDER BY m.occurred_at DESC, m.t DESC OFFSET $5 LIMIT $6",
                    )
                    .bind(owners.iter().map(|id| id.into_inner()).collect::<Vec<_>>())
                    .bind(since)
                    .bind(until)
                    .bind(supersession == SupersessionStatus::IncludeSuperseded)
                    .bind(i64::from(skip))
                    .bind(i64::from(limit))
                    .fetch_all(&mut *tx)
                    .await?;
                    tx.rollback().await?;
                    let asked = format!(
                        "{reader}, {supersession:?}, since {since:?}, skip {skip}, limit {limit}"
                    );
                    assert_eq!(listed, by_rule, "{asked}");
                    if (supersession, since, limit) == (SupersessionStatus::HeadsOnly, None, 50) {
                        assert_eq!(listed.len(), heads, "{asked}");
                    }
                }
            }
        }
    }
    Ok(())
}

/// Grant `guest` the Goal series `goal` of `home` and publish `memory` there.
async fn share_with_guest(
    pg: &PgStorage,
    goal: Uuid,
    home: OwnerId,
    guest: UserId,
    memory: MemoryId,
) -> Result<(), TestError> {
    create_user(pg.pool_for_tests(), guest).await?;
    let mut platform = pg.platform_scope_for_host().begin().await?;
    insert_goal_grant(
        &mut *platform,
        goal,
        guest.into_inner(),
        home.into_inner(),
        Role::new(AccessCeiling::Perspective, AccessCeiling::None)?.with_goals(GoalAccess::Reads),
    )
    .await?;
    platform.commit().await?;
    publish(pg, goal, memory).await
}

/// Publish `memory`, a head, to the Goal series `goal`.
async fn publish(pg: &PgStorage, goal: Uuid, memory: MemoryId) -> Result<(), TestError> {
    let mut platform = pg.platform_scope_for_host().begin().await?;
    // Raw INSERT: no write path for goal_memory_publication is reachable from
    // the test fixtures.
    sqlx::query(
        "INSERT INTO proxiima_core.goal_memory_publication
             (goal_handle, memory_t, source_owner, source_generation,
              controller_generation, permitted_use, published_by)
         SELECT gh.handle, mh.t, mh.owner_id, mh.authority_generation,
                gh.authority_generation, 'read', gh.owner_id
           FROM proxiima_core.goal_head gh, proxiima_core.memory_head mh
          WHERE gh.handle = $1 AND mh.t = $2",
    )
    .bind(goal)
    .bind(memory.into_inner())
    .execute(&mut *platform)
    .await?;
    platform.commit().await?;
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
    use proxiima_core::{Credentials, GroupId, OwnerRoles};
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
