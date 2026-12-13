//! Engine `UnitOfWork` — one-shot ingest, multi-write rollback, advisory lock.
#![allow(clippy::too_many_lines)]

use crate::split_core_db;

use proxiima::spiice::{NamedMigrator, SpiiceBundle};
use proxiima::{
    AppInfo, AuthPath, AuthzContext, Proxiima, ServedSurface, SpiiceApp, company_owner,
};
use proxiima_core::verbs::goal_write::{
    GoalAuthorship, GoalCreateRequest, GoalEvidenceRef, GoalMotivationRef, GoalTopologyWrite,
    IdempotencyKey,
};
use proxiima_core::{
    AgentNoteV1, DerivedMemory, InterpretationV1, MemoryId, MemoryKind, MemoryTarget, SeriesHandle,
    SimpleTextGoalV1,
};
use proxiima_core::{ErrorCode, Role, UserId};
use proxiima_pg_testkit::db_url;
use split_core_db::clone_split_core_db;
use uuid::Uuid;

struct EmptyApp;

impl SpiiceBundle for EmptyApp {
    fn register(
        _: &mut proxiima_core::SpiiceRegistry,
    ) -> Result<(), proxiima_core::SpiiceRegistryError> {
        Ok(())
    }
    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for EmptyApp {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "uow-test",
            title: "uow-test",
            version: "0",
        }
    }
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

fn typed_goal_request(
    owner: proxiima_core::OwnerId,
    assignment: MemoryId,
    evidence: Vec<GoalEvidenceRef>,
    request_id: &str,
    author_self_perspective_id: Option<MemoryId>,
) -> GoalCreateRequest<SimpleTextGoalV1> {
    GoalCreateRequest {
        owner,
        topology: GoalTopologyWrite::new(
            vec![GoalMotivationRef::perspective(assignment)],
            Vec::new(),
            evidence,
        )
        .expect("fixture topology is valid"),
        title: "typed goal".to_owned(),
        text: "typed goal text".to_owned(),
        payload: SimpleTextGoalV1 {},
        request_id: IdempotencyKey::new(request_id).expect("fixture request id is valid"),
        authorship: GoalAuthorship::User,
        author_self_perspective_id,
    }
}

#[tokio::test]
async fn typed_goal_standalone_and_uow_validate_pending_kinds() {
    let split_db = clone_split_core_db("proxiima_typed_goal")
        .await
        .expect("PG required");
    let db_name = split_db.name().to_owned();
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let admin_pool = sqlx::PgPool::connect(&db_url(&db_name)).await?;
        let owner = company_owner(Uuid::now_v7());
        let built = Proxiima::<EmptyApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .allow_insecure_single_owner()
                    .served_surface(ServedSurface::All)
            })
            .build()
            .await?;
        let authz = built.single_owner_authz().expect("single owner");
        let engine = built.host().engine();
        let fact = engine
            .ingest_fact(
                &authz,
                proxiima::FactWrite::new(owner, "typed-goal-fact", &note("evidence")),
            )
            .await?;
        let perspective = engine
            .derive_memory(
                &authz,
                DerivedMemory::interpretation(
                    MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                    owner,
                    "pending perspective",
                    InterpretationV1::fixture("claim", 80, [(fact.memory_id, MemoryKind::Fact)]),
                ),
            )
            .await?;
        let standalone = engine
            .create_goal(
                &authz,
                typed_goal_request(
                    owner,
                    perspective.memory_id,
                    vec![GoalEvidenceRef::new(fact.memory_id)],
                    "typed-goal-standalone",
                    None,
                ),
            )
            .await?;
        let mut uow = engine.unit_of_work(&authz).await?;
        let replay = uow
            .create_goal(typed_goal_request(
                owner,
                perspective.memory_id,
                vec![GoalEvidenceRef::new(fact.memory_id)],
                "typed-goal-standalone",
                None,
            ))
            .await?;
        assert_eq!(replay.goal_id, standalone.goal_id);
        assert!(replay.idempotent_replay);
        uow.commit().await?;

        // These three rows are all uncommitted in one UoW. Goal validation
        // must use the actual kinds recorded by the preceding writes.
        let mut pending = engine.unit_of_work(&authz).await?;
        let pending_fact = pending
            .ingest_fact(proxiima::FactWrite::new(
                owner,
                "typed-goal-pending-fact",
                &note("pending evidence"),
            ))
            .await?;
        let pending_perspective = pending
            .derive_memory(DerivedMemory::interpretation(
                MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                owner,
                "pending perspective",
                InterpretationV1::fixture(
                    "pending claim",
                    90,
                    [(pending_fact.memory_id, MemoryKind::Fact)],
                ),
            ))
            .await?;
        let pending_goal = pending
            .create_goal(typed_goal_request(
                owner,
                pending_perspective.memory_id,
                vec![GoalEvidenceRef::new(pending_fact.memory_id)],
                "typed-goal-pending-valid",
                Some(pending_perspective.memory_id),
            ))
            .await?;
        assert!(!pending_goal.idempotent_replay);

        let error = pending
            .create_goal(typed_goal_request(
                owner,
                pending_fact.memory_id,
                vec![GoalEvidenceRef::new(pending_fact.memory_id)],
                "typed-goal-wrong-motivation",
                None,
            ))
            .await
            .expect_err("a Fact cannot be a motivating Perspective");
        assert!(error.message.contains("Perspective"));

        let error = pending
            .create_goal(typed_goal_request(
                owner,
                pending_perspective.memory_id,
                vec![GoalEvidenceRef::new(pending_perspective.memory_id)],
                "typed-goal-wrong-evidence",
                None,
            ))
            .await
            .expect_err("Perspective evidence must be rejected");
        assert!(error.message.contains("evidence"));

        let error = pending
            .create_goal(typed_goal_request(
                owner,
                pending_perspective.memory_id,
                vec![GoalEvidenceRef::new(pending_fact.memory_id)],
                "typed-goal-wrong-self",
                Some(pending_fact.memory_id),
            ))
            .await
            .expect_err("Fact author-self must be rejected");
        assert!(error.message.contains("author_self_perspective_id"));

        let pending_fact_id = pending_fact.memory_id.into_inner();
        let pending_perspective_id = pending_perspective.memory_id.into_inner();
        let pending_goal_id = pending_goal.goal_id.into_inner();
        drop(pending);
        let missing: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM proxiima_core.memory WHERE t = ANY($1)",
        )
        .bind(vec![pending_fact_id, pending_perspective_id])
        .fetch_one(&admin_pool)
        .await?;
        assert_eq!(missing, 0, "dropped UoW must roll back pending memories");
        let missing_goal: i64 =
            sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.goal WHERE t = $1")
                .bind(pending_goal_id)
                .fetch_one(&admin_pool)
                .await?;
        assert_eq!(missing_goal, 0, "dropped UoW must roll back pending goals");

        let mut committed = engine.unit_of_work(&authz).await?;
        let committed_fact = committed
            .ingest_fact(proxiima::FactWrite::new(
                owner,
                "typed-goal-committed-fact",
                &note("committed evidence"),
            ))
            .await?;
        let committed_perspective = committed
            .derive_memory(DerivedMemory::interpretation(
                MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                owner,
                "committed perspective",
                InterpretationV1::fixture(
                    "committed claim",
                    90,
                    [(committed_fact.memory_id, MemoryKind::Fact)],
                ),
            ))
            .await?;
        let committed_goal = committed
            .create_goal(typed_goal_request(
                owner,
                committed_perspective.memory_id,
                vec![GoalEvidenceRef::new(committed_fact.memory_id)],
                "typed-goal-committed",
                Some(committed_perspective.memory_id),
            ))
            .await?;
        committed.commit().await?;
        let topology: (Vec<Uuid>, Vec<Uuid>) =
            sqlx::query_as("SELECT motivated_by, evidence_t FROM proxiima_core.goal WHERE t = $1")
                .bind(committed_goal.goal_id.into_inner())
                .fetch_one(&admin_pool)
                .await?;
        assert_eq!(
            topology.0,
            vec![committed_perspective.memory_id.into_inner()]
        );
        assert_eq!(topology.1, vec![committed_fact.memory_id.into_inner()]);

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("typed Goal UoW test failed");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn typed_goal_pending_foreign_perspective_rejects_cross_owner_assignment() {
    let split_db = clone_split_core_db("proxiima_typed_goal_foreign_pending")
        .await
        .expect("PG required");
    let db_name = split_db.name().to_owned();
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let admin_pool = sqlx::PgPool::connect(&db_url(&db_name)).await?;
        let owner_a = company_owner(Uuid::now_v7());
        let owner_b = company_owner(Uuid::now_v7());
        let built = Proxiima::<EmptyApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner_a)
                    .allow_insecure_single_owner()
                    .served_surface(ServedSurface::All)
            })
            .build()
            .await?;
        let authz = proxiima_core::test_fixtures::authenticated_context(
            AuthzContext::for_subject_with_role(
                UserId::new(Uuid::now_v7()),
                [(owner_a, Role::admin()), (owner_b, Role::admin())],
                AuthPath::HostBearer,
            ),
        );
        let engine = built.host().engine();
        let mut uow = engine.unit_of_work(&authz).await?;
        let foreign_fact = uow
            .ingest_fact(proxiima::FactWrite::new(
                owner_b,
                "typed-goal-foreign-pending-fact",
                &note("foreign pending evidence"),
            ))
            .await?;
        let foreign_perspective = uow
            .derive_memory(DerivedMemory::interpretation(
                MemoryTarget::Series(SeriesHandle::new(Uuid::now_v7())),
                owner_b,
                "foreign pending perspective",
                InterpretationV1::fixture(
                    "foreign claim",
                    90,
                    [(foreign_fact.memory_id, MemoryKind::Fact)],
                ),
            ))
            .await?;
        let foreign_fact_id = foreign_fact.memory_id.into_inner();
        let foreign_perspective_id = foreign_perspective.memory_id.into_inner();
        let error = uow
            .create_goal(typed_goal_request(
                owner_a,
                foreign_perspective.memory_id,
                Vec::new(),
                "typed-goal-cross-owner-pending",
                None,
            ))
            .await
            .expect_err("pending foreign Perspective must be rejected");
        assert_eq!(error.code, ErrorCode::NotFound);
        assert_eq!(
            error.message,
            format!("memory {foreign_perspective_id} not found")
        );
        drop(uow);

        let missing_memory: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM proxiima_core.memory WHERE t = ANY($1)",
        )
        .bind(vec![foreign_fact_id, foreign_perspective_id])
        .fetch_one(&admin_pool)
        .await?;
        assert_eq!(missing_memory, 0, "dropped UoW must roll back foreign rows");
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("cross-owner pending typed Goal regression failed");
}

/// A host's holder cap refuses a unit at its commit, and the refusal reaches
/// the caller as the cap's own code, not `Internal`.
#[tokio::test]
async fn a_unit_over_the_holder_cap_commits_as_the_cap_refusal() {
    let split_db = clone_split_core_db("proxiima_uow_cap")
        .await
        .expect("PG required");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = company_owner(Uuid::now_v7());
        let built = Proxiima::<EmptyApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .allow_insecure_single_owner()
                    .served_surface(ServedSurface::All)
            })
            .build()
            .await?;
        let authz = built.single_owner_authz().expect("single owner");
        let engine = built.host().engine();
        engine
            .ingest_fact(
                &authz,
                proxiima::FactWrite::new(owner, "cap-first", &note("first")),
            )
            .await?;
        proxiima_storage_pg::test_fixtures::set_holder_cap_for_url(
            &platform_url,
            owner,
            proxiima::HolderCap {
                memories: Some(1),
                cited_bytes: None,
            },
        )
        .await?;

        let mut unit = engine.unit_of_work(&authz).await?;
        unit.ingest_fact(proxiima::FactWrite::new(
            owner,
            "cap-second",
            &note("second"),
        ))
        .await?;
        let refused = unit.commit().await.expect_err("the unit is over the cap");
        assert_eq!(refused.code, ErrorCode::HolderCapMemories, "{refused}");

        // The refusal rolled the unit back: the owner still holds one.
        let held =
            proxiima_storage_pg::test_fixtures::holder_holdings_for_url(&platform_url, &[owner])
                .await?;
        assert_eq!(held[0].1.memories, 1);
        Ok(())
    }
    .await;
    drop(split_db);
    result.expect("holder cap unit test failed");
}

/// A host's space cap refuses a unit at its commit, counted whole: a unit of
/// two into a space with room for one fails as the cap's own code and leaves
/// nothing behind, and a unit that fits commits.
#[tokio::test]
async fn a_unit_past_the_space_cap_commits_as_the_cap_refusal() {
    let split_db = clone_split_core_db("proxiima_uow_space_cap")
        .await
        .expect("PG required");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = company_owner(Uuid::now_v7());
        let built = Proxiima::<EmptyApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(owner)
                    .allow_insecure_single_owner()
                    .served_surface(ServedSurface::All)
            })
            .build()
            .await?;
        let authz = built.single_owner_authz().expect("single owner");
        let engine = built.host().engine();
        engine
            .ingest_fact(
                &authz,
                proxiima::FactWrite::new(owner, "space-cap-first", &note("first")),
            )
            .await?;
        proxiima_storage_pg::test_fixtures::set_space_cap_for_url(&platform_url, owner, Some(2))
            .await?;

        let mut unit = engine.unit_of_work(&authz).await?;
        for key in ["space-cap-second", "space-cap-third"] {
            unit.ingest_fact(proxiima::FactWrite::new(owner, key, &note(key)))
                .await?;
        }
        let refused = unit.commit().await.expect_err("the unit is past the cap");
        assert_eq!(refused.code, ErrorCode::SpaceCapMemories, "{refused}");
        assert!(
            !refused.message.chars().any(|c| c.is_ascii_digit()),
            "the refusal names neither the space's count nor its cap: {refused}"
        );
        let held =
            proxiima_storage_pg::test_fixtures::holder_holdings_for_url(&platform_url, &[owner])
                .await?;
        assert_eq!(held[0].1.memories, 1, "the refused unit left nothing");

        let mut unit = engine.unit_of_work(&authz).await?;
        unit.ingest_fact(proxiima::FactWrite::new(
            owner,
            "space-cap-fits",
            &note("fits"),
        ))
        .await?;
        unit.commit().await?;
        Ok(())
    }
    .await;
    drop(split_db);
    result.expect("space cap unit test failed");
}
