//! A host command declared Goal work commits for every member who works the
//! Goal owner's Goals, together with the Facts it declares, owned by the
//! Goal's owner. The member's other writes keep the relation's ceiling.
//! The unit names that one owner to the participant in `app.work_goal`; no
//! other platform-scope transaction names one there.
#![allow(clippy::too_many_lines)]

#[path = "fixtures/host_state/mod.rs"]
#[allow(
    dead_code,
    reason = "this suite reuses only the host fixture's app and tables"
)]
mod host_state_fixture;
#[path = "fixtures/migrated_app.rs"]
mod migrated_app;
#[path = "fixtures/split_core_db.rs"]
mod split_core_db;

use std::sync::Arc;

use async_trait::async_trait;
use host_state_fixture::{AUXILIARY_TABLE, HostFixtureApp, PARTICIPANT};
use proxiima::host::{
    AgreedCommand, GoalWorkCommand, HostStateCommand, HostStateHandler, HostStatePayloadOwners,
    HostStateWritePermit, PgCommandDispatcher, StateSurfaceName,
};
use proxiima::{
    AuthPath, AuthzContext, ErrorCode, HostStateOutcome, PgHostStateSession, Proxiima,
    ServedSurface,
};
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::verbs::goal_write::{
    GoalAuthorship, GoalCreateRequest, GoalTopologyWrite, IdempotencyKey,
};
use proxiima_core::{
    AgentNoteV1, DerivedMemory, GoalId, GroupId, InterpretationV1, MemoryKind, MemoryTarget,
    OwnerId, OwnerRoles, Relation, Role, SeriesHandle, SimpleTextGoalV1, StorageError, UserId,
};
use proxiima_pg_testkit::db_url;
use proxiima_storage_pg::PgPlatformScope;
use split_core_db::clone_split_core_db;
use sqlx::PgPool;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const TABLES: &[StateSurfaceName] = &[StateSurfaceName::new(AUXILIARY_TABLE)];

/// Arms a Goal: one host row, keyed by the invocation, on the Goal's owner.
struct Arm {
    owner: OwnerId,
    goal: GoalId,
    invocation: Uuid,
}

impl HostStateCommand for Arm {
    const PARTICIPANT_ID: proxiima::HostStateParticipantId = PARTICIPANT;
    const TABLES: &'static [StateSurfaceName] = TABLES;
    /// The owners the transaction names in `app.work_goal`.
    type Outcome = Vec<Uuid>;

    fn owner(&self) -> OwnerId {
        self.owner
    }
}

impl HostStatePayloadOwners for Arm {
    fn payload_owners(&self) -> Vec<OwnerId> {
        Vec::new()
    }
}

impl GoalWorkCommand for Arm {
    type Fact = AgentNoteV1;

    fn goal(&self) -> GoalId {
        self.goal
    }
}

struct ArmHandler;

#[async_trait]
impl HostStateHandler<Arm> for ArmHandler {
    async fn handle(
        &self,
        session: &mut PgHostStateSession<'_, '_>,
        permit: &HostStateWritePermit,
        command: AgreedCommand<Arm>,
    ) -> Result<HostStateOutcome<Vec<Uuid>>, StorageError> {
        sqlx::query("INSERT INTO host_fixture.auxiliary (invocation_id, owner_id) VALUES ($1, $2)")
            .bind(command.into_inner().invocation)
            .bind(permit.owner().into_inner())
            .execute(&mut **session.transaction())
            .await
            .map_err(proxiima_storage_pg::map_err)?;
        let work_goal = work_goal(session.transaction()).await?;
        Ok(HostStateOutcome::Permitted(work_goal))
    }
}

async fn work_goal(tx: &mut sqlx::PgConnection) -> Result<Vec<Uuid>, StorageError> {
    sqlx::query_scalar("SELECT current_setting('app.work_goal')::uuid[]")
        .fetch_one(tx)
        .await
        .map_err(proxiima_storage_pg::map_err)
}

fn named(outcome: &HostStateOutcome<Vec<Uuid>>) -> &[Uuid] {
    let HostStateOutcome::Permitted(owners) = outcome else {
        panic!("the arm applies: {outcome:?}");
    };
    owners
}

fn member(user: UserId, roles: &[(OwnerId, Role)]) -> AuthzContext {
    authenticated_context(AuthzContext::server_resolved(
        OwnerRoles::for_subject(user, roles.iter().copied()).expect("member roles"),
        AuthPath::HostBearer,
    ))
}

fn note(title: &str) -> AgentNoteV1 {
    AgentNoteV1 {
        note_id: Uuid::now_v7(),
        title: title.into(),
        body: title.into(),
        tags: Vec::new(),
        idempotency_key: Some(title.into()),
    }
}

fn arm(owner: OwnerId, goal: GoalId) -> Arm {
    Arm {
        owner,
        goal,
        invocation: Uuid::now_v7(),
    }
}

fn goal_request(owner: OwnerId, key: &str) -> GoalCreateRequest<SimpleTextGoalV1> {
    GoalCreateRequest {
        owner,
        topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).expect("topology"),
        title: "Group goal".into(),
        text: "group work".into(),
        payload: SimpleTextGoalV1 {},
        request_id: IdempotencyKey::new(key).expect("key"),
        authorship: GoalAuthorship::User,
        author_self_perspective_id: None,
    }
}

#[tokio::test]
async fn a_member_who_works_goals_commits_declared_goal_work_and_writes_nothing_else() -> TestResult
{
    let db = clone_split_core_db("proxiima_goal_work_unit").await?;
    migrated_app::migrate::<HostFixtureApp>(db.platform_url())
        .await
        .map_err(|error| error.to_string())?;
    let participant =
        Arc::new(PgCommandDispatcher::new(PARTICIPANT, TABLES).register::<Arm, _>(ArmHandler)?);
    let built = Proxiima::<HostFixtureApp>::app()
        .configure(|b| {
            b.database_url(db.runtime_url())
                .platform_database_url(db.platform_url())
                .store_number(0)
                .owner(UserId::new(Uuid::now_v7()).into())
                .allow_insecure_single_owner()
                .served_surface(ServedSurface::All)
                .host_state_participant(participant)
        })
        .build()
        .await?;
    let engine = built.host().engine();
    let admin_pool = PgPool::connect(&db_url(db.name())).await?;
    let platform = PgPlatformScope::new(
        PgPool::connect(db.platform_url()).await?,
        &["proxiima_core", "host_fixture"],
    )
    .await?;

    let (admin_user, editor_user, viewer_user, outsider_user) = (
        UserId::new(Uuid::now_v7()),
        UserId::new(Uuid::now_v7()),
        UserId::new(Uuid::now_v7()),
        UserId::new(Uuid::now_v7()),
    );
    let (group, secret) = (GroupId::new(Uuid::now_v7()), GroupId::new(Uuid::now_v7()));
    let mut tx = platform.begin().await?;
    for (owned, members) in [
        (
            group,
            &[
                (admin_user, Relation::Admin),
                (editor_user, Relation::Editor),
                (viewer_user, Relation::Viewer),
            ][..],
        ),
        (secret, &[(admin_user, Relation::Admin)][..]),
    ] {
        proxiima::register_group(&mut tx, owned).await?;
        for (user, relation) in members {
            proxiima::add_group_member(&mut tx, owned, (*user).into(), *relation).await?;
        }
    }
    tx.commit().await?;
    let (group, secret) = (OwnerId::from(group), OwnerId::from(secret));
    let admin = member(
        admin_user,
        &[(group, Role::admin()), (secret, Role::admin())],
    );
    let editor = member(editor_user, &[(group, Role::editor())]);
    let viewer = member(viewer_user, &[(group, Role::viewer())]);
    let outsider = authenticated_context(AuthzContext::for_subject(
        outsider_user,
        AuthPath::HostBearer,
    ));
    let goal = engine
        .create_goal(&admin, goal_request(group, "group-goal"))
        .await?
        .goal_id;
    let secret_goal = engine
        .create_goal(&admin, goal_request(secret, "secret-goal"))
        .await?
        .goal_id;

    // The viewer arms the group's Goal: the host row and the declared Fact
    // commit together, both owned by the group, and the participant reads
    // the group as the one owner whose Goal the unit works.
    let armed = arm(group, goal);
    let invocation = armed.invocation;
    let mut unit = engine.goal_work_unit_of_work(&viewer, group, goal);
    let outcome = unit
        .apply_goal_work(
            armed,
            [proxiima::FactWrite::new(group, "goal-arm", &note("armed"))],
        )
        .await?;
    assert_eq!(named(&outcome.state), [group.into_inner()]);
    let [fact] = outcome.facts.as_slice() else {
        panic!("one declared Fact: {:?}", outcome.facts);
    };
    unit.commit().await?;
    let host_owner: Uuid =
        sqlx::query_scalar("SELECT owner_id FROM host_fixture.auxiliary WHERE invocation_id = $1")
            .bind(invocation)
            .fetch_one(&admin_pool)
            .await?;
    assert_eq!(
        host_owner,
        group.into_inner(),
        "the group owns the host state"
    );
    let fact_owner: Uuid =
        sqlx::query_scalar("SELECT owner_id FROM proxiima_core.memory WHERE t = $1")
            .bind(fact.memory_id.into_inner())
            .fetch_one(&admin_pool)
            .await?;
    assert_eq!(
        fact_owner,
        group.into_inner(),
        "the group owns the declared Fact"
    );

    // The editor works it as the viewer does.
    let mut unit = engine.goal_work_unit_of_work(&editor, group, goal);
    let outcome = unit.apply_goal_work(arm(group, goal), []).await?;
    assert_eq!(named(&outcome.state), [group.into_inner()]);
    unit.commit().await?;

    // The same command undeclared, a plain Fact and a Perspective keep the
    // viewer's ceiling.
    let mut ordinary = engine.unit_of_work(&viewer).await?;
    let refused = ordinary
        .apply_host_state(arm(group, goal))
        .await
        .expect_err("an undeclared host write keeps the Fact ceiling");
    assert_eq!(refused.code, ErrorCode::Forbidden);
    drop(ordinary);
    let refused = engine
        .ingest_fact(
            &viewer,
            proxiima::FactWrite::new(group, "plain", &note("plain")),
        )
        .await
        .expect_err("a plain Fact keeps the ceiling");
    assert_eq!(refused.code, ErrorCode::Forbidden);
    let refused = engine
        .derive_memory(
            &viewer,
            DerivedMemory::interpretation(
                MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                group,
                "viewer perspective",
                InterpretationV1::fixture("armed", 90, [(fact.memory_id, MemoryKind::Fact)]),
            ),
        )
        .await
        .expect_err("a Perspective keeps the ceiling");
    assert_eq!(refused.code, ErrorCode::Forbidden);

    // Goal work names its own Goal and owner, and declares Facts on that
    // owner only.
    let mut unit = engine.goal_work_unit_of_work(&viewer, group, goal);
    assert!(
        unit.apply_goal_work(arm(group, secret_goal), [])
            .await
            .is_err(),
        "a command of another Goal is refused"
    );
    assert!(
        unit.apply_goal_work(
            arm(group, goal),
            [proxiima::FactWrite::new(
                viewer_user.into(),
                "elsewhere",
                &note("elsewhere")
            )],
        )
        .await
        .is_err(),
        "a declared Fact on another owner is refused"
    );
    assert!(
        unit.apply_goal_work(
            arm(group, goal),
            [proxiima::FactWrite::new(group, "pinned", &note("pinned")).refs([fact.memory_id])],
        )
        .await
        .is_err(),
        "a declared Fact pins no memory"
    );
    drop(unit);
    let mut unit = engine.goal_work_unit_of_work(&viewer, group, secret_goal);
    assert!(
        unit.apply_goal_work(arm(group, secret_goal), [])
            .await
            .is_err(),
        "a Goal of another owner is not the group's"
    );
    drop(unit);
    let mut unit = engine.goal_work_unit_of_work(&viewer, secret, secret_goal);
    let refused = unit
        .apply_goal_work(arm(secret, secret_goal), [])
        .await
        .expect_err("the viewer works no Goal of a group it is not in");
    assert_eq!(refused.code, ErrorCode::Forbidden);
    drop(unit);

    // A non-member works none of the group's Goals.
    let mut unit = engine.goal_work_unit_of_work(&outsider, group, goal);
    let refused = unit
        .apply_goal_work(
            arm(group, goal),
            [proxiima::FactWrite::new(
                group,
                "outsider",
                &note("outsider"),
            )],
        )
        .await
        .expect_err("a non-member works no group Goal");
    assert_eq!(refused.code, ErrorCode::Forbidden);
    drop(unit);

    // The admin works it too, and its unit names the group alone, though
    // the admin also works the other group's Goals.
    let mut unit = engine.goal_work_unit_of_work(&admin, group, goal);
    let outcome = unit
        .apply_goal_work(
            arm(group, goal),
            [proxiima::FactWrite::new(group, "admin-arm", &note("admin"))],
        )
        .await?;
    assert_eq!(outcome.facts.len(), 1);
    assert_eq!(named(&outcome.state), [group.into_inner()]);
    unit.commit().await?;

    // A platform-scope transaction that is not Goal work names no owner:
    // a maintenance unit of the group, and a plain platform transaction.
    let maintenance = engine
        .host_state_maintenance_authority(built.system_authority())?
        .expect("the participant is registered");
    let mut unit = engine.host_state_unit_of_work(&maintenance, group)?;
    let outcome = unit.apply_host_state(arm(group, goal)).await?;
    assert_eq!(named(&outcome), [] as [Uuid; 0]);
    drop(unit);
    let mut tx = platform.begin().await?;
    assert_eq!(work_goal(&mut tx).await?, [] as [Uuid; 0]);
    tx.rollback().await?;

    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM host_fixture.auxiliary")
        .fetch_one(&admin_pool)
        .await?;
    assert_eq!(
        rows, 3,
        "only the viewer's, the editor's and the admin's Goal work committed"
    );
    built.shutdown().await;
    admin_pool.close().await;
    drop(db);
    Ok(())
}

/// Routes every Owner to one client, and parks the embedding worker that
/// `build()` starts at its first lookup, so the worker holds none of a
/// one-connection pool while the test writes. The test's own lookups run
/// outside any task and pass straight through.
#[derive(Debug)]
struct ParkedWorker {
    route: proxiima_core::embedding::EmbeddingRoute,
    held: std::sync::atomic::AtomicBool,
    parked: tokio::sync::Notify,
    released: tokio::sync::Notify,
}

#[async_trait]
impl proxiima_core::embedding::EmbeddingRouter for ParkedWorker {
    async fn route(
        &self,
        _owner: &OwnerId,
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
        Ok(self.route.clone())
    }
}

/// On a pool of one connection with an embedding router, a viewer's Goal
/// work with an embeddable companion Fact and a unit of two Facts both
/// commit: each routes its later writes with the minimum read on the
/// connection the unit already holds, never waiting for a second one.
#[tokio::test]
async fn units_route_their_writes_on_the_one_connection_they_hold() -> TestResult {
    let db = clone_split_core_db("proxiima_goal_work_one_connection").await?;
    migrated_app::migrate::<HostFixtureApp>(db.platform_url())
        .await
        .map_err(|error| error.to_string())?;
    let participant =
        Arc::new(PgCommandDispatcher::new(PARTICIPANT, TABLES).register::<Arm, _>(ArmHandler)?);
    let admin_pool = PgPool::connect(&db_url(db.name())).await?;
    let platform = PgPlatformScope::new(
        PgPool::connect(db.platform_url()).await?,
        &["proxiima_core", "host_fixture"],
    )
    .await?;
    let (admin_user, viewer_user) = (UserId::new(Uuid::now_v7()), UserId::new(Uuid::now_v7()));
    let group = GroupId::new(Uuid::now_v7());
    let mut tx = platform.begin().await?;
    proxiima::register_group(&mut tx, group).await?;
    for (user, relation) in [
        (admin_user, Relation::Admin),
        (viewer_user, Relation::Viewer),
    ] {
        proxiima::add_group_member(&mut tx, group, user.into(), relation).await?;
    }
    tx.commit().await?;
    let group = OwnerId::from(group);

    let router = Arc::new(ParkedWorker {
        route: proxiima_core::embedding::EmbeddingRoute::current(
            proxiima_core::embedding::BoundEmbeddingClient::bind(Arc::new(
                proxiima_core::test_fixtures::ConstantEmbedding::zero("one-connection-embed"),
            ))?,
        ),
        held: std::sync::atomic::AtomicBool::new(false),
        parked: tokio::sync::Notify::new(),
        released: tokio::sync::Notify::new(),
    });
    let built = Proxiima::<HostFixtureApp>::app()
        .configure(|b| {
            b.database_url(db.runtime_url())
                .platform_database_url(db.platform_url())
                .store_number(0)
                .owner(UserId::new(Uuid::now_v7()).into())
                .allow_insecure_single_owner()
                .served_surface(ServedSurface::All)
                .host_state_participant(participant)
                .embedding_router(router.clone())
                .pg_pool_config(proxiima_storage_pg::PgPoolConfig {
                    max_connections: 1,
                    acquire_timeout: std::time::Duration::from_secs(5),
                    ..proxiima_storage_pg::PgPoolConfig::default()
                })
        })
        .build()
        .await?;
    tokio::time::timeout(std::time::Duration::from_mins(1), router.parked.notified())
        .await
        .map_err(|_| "the embedding worker never routed")?;
    let engine = built.host().engine();
    let admin = member(admin_user, &[(group, Role::admin())]);
    let viewer = member(viewer_user, &[(group, Role::viewer())]);
    let goal = engine
        .create_goal(&admin, goal_request(group, "one-connection-goal"))
        .await?
        .goal_id;

    let mut unit = engine.goal_work_unit_of_work(&viewer, group, goal);
    let outcome = unit
        .apply_goal_work(
            arm(group, goal),
            [proxiima::FactWrite::new(group, "goal-arm", &note("armed"))],
        )
        .await?;
    unit.commit().await?;
    let mut written: Vec<Uuid> = outcome
        .facts
        .iter()
        .map(|fact| fact.memory_id.into_inner())
        .collect();

    let (first, second) = (note("first of two"), note("second of two"));
    let mut unit = engine.unit_of_work(&admin).await?;
    for fact in [&first, &second] {
        written.push(
            unit.ingest_fact(proxiima::FactWrite::new(group, "two-facts", fact))
                .await?
                .memory_id
                .into_inner(),
        );
    }
    unit.commit().await?;

    // A derived write whose only origin is a Fact of the same unit reads
    // nothing past the unit's session, the route's minimum included: here
    // a Goal work unit holds the platform pool's one connection meanwhile.
    let mut unit = engine.unit_of_work(&admin).await?;
    let fact = unit
        .ingest_fact(proxiima::FactWrite::new(
            group,
            "derived-origin",
            &note("derived origin"),
        ))
        .await?
        .memory_id;
    let mut goal_unit = engine.goal_work_unit_of_work(&viewer, group, goal);
    let goal_outcome = goal_unit
        .apply_goal_work(
            arm(group, goal),
            [proxiima::FactWrite::new(
                group,
                "goal-arm-again",
                &note("armed again"),
            )],
        )
        .await?;
    let derived = unit
        .derive_memory(proxiima_core::DerivedMemory::abstraction(
            proxiima_core::MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
            group,
            "derived on the unit's connection",
            proxiima_core::memory::payloads::AgentDerivationV1 {
                title: "derived on the unit's connection".into(),
                body: "an Abstraction over a Fact of the same unit".into(),
                tags: Vec::new(),
                idempotency_key: None,
                source_memory_ids: vec![fact.into_inner()],
                model_id: "one-connection".into(),
                client_name: "one-connection".into(),
                client_version: "1".into(),
            },
            [fact],
            proxiima_core::DerivationIdentity::new(
                proxiima_core::OperatorId::new(Uuid::now_v7()),
                proxiima_core::InputContractId::new(Uuid::now_v7()),
            ),
        )?)
        .await?
        .memory_id;
    unit.commit().await?;
    goal_unit.commit().await?;
    written.extend([fact.into_inner(), derived.into_inner()]);
    written.extend(
        goal_outcome
            .facts
            .iter()
            .map(|fact| fact.memory_id.into_inner()),
    );

    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM proxiima_core.embedding_jobs WHERE entity_id = ANY($1)",
    )
    .bind(&written)
    .fetch_one(&admin_pool)
    .await?;
    assert_eq!(queued, 6, "every write is queued in the routed space");
    router.released.notify_one();
    built.shutdown().await;
    admin_pool.close().await;
    drop(db);
    Ok(())
}
