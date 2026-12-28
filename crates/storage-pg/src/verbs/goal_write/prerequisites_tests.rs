#![allow(clippy::too_many_lines)]

use std::sync::Arc;
use std::time::Duration;

use super::held_goal_readiness;
use crate::PgStorage;
use crate::owner_scope::begin_owner_transaction;
use crate::test_fixtures::create_core_db;
use crate::verbs::forget::MemoryColdStore;
use proxiima_core::storage_ports::{FactIngestPort, GoalWritePort, OwnerWritePermit};
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::verbs::goal_write::{
    CreateGoalAtomicRequest, GoalAtomicContext, GoalAuthorship, GoalDraft, GoalEvidenceRef,
    GoalMotivationRef, GoalPayloadWrite, GoalState, GoalTopologyWrite, IdempotencyKey,
    ModifyGoalAtomicRequest,
};
use proxiima_core::{
    EdgeEndpoint, GoalEditPermit, GoalHandle, GoalHeadReadiness, GoalPrerequisites, GoalReadiness,
    MemoryKind, OwnerId, SchemaId, SchemaVersion, SpiiceRegistry, UserId,
};
use proxiima_pg_testkit::{db_url, drop_db};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn memory(kind: MemoryKind, grounds: Option<EdgeEndpoint>) -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new(format!("held/{}", kind.entity_kind().as_str())),
        schema_version: SchemaVersion::new(1),
        handle: None,
        source_id: None,
        ingest_key: None,
        payload: Vec::new(),
        rendered_text: None,
        lexical_language: None,
        receipt: None,
        occurred_at: None,
        citation: None,
        additional_references: grounds.into_iter().collect(),
        refs: Vec::new(),
        blob_id: None,
        kind,
        request: None,
    }
}

/// Wait until a session waits on a lock `holder` holds.
async fn blocked_by(pool: &sqlx::PgPool, holder: i32) -> TestResult {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                 WHERE $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok(())
}

/// A host's readiness read on its unit returns the head and its readiness
/// and holds that head until the unit ends: an edit of the series waits, and
/// the next read sees the edit. A series the owner does not hold reads as
/// none.
#[tokio::test]
async fn a_held_readiness_read_holds_the_head_until_its_unit_ends() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let result: TestResult = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name))
            .await?
            .with_cold(Arc::new(MemoryColdStore));
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let permit = OwnerWritePermit::admin_for_tests(owner);
        let fact = pg
            .ingest_fact_atomic(&permit, &memory(MemoryKind::Fact, None), None)
            .await?;
        let abstraction = memory(
            MemoryKind::Abstraction,
            Some(EdgeEndpoint::memory(MemoryKind::Fact, fact.memory_id)),
        );
        let abstraction = pg.ingest_fact_atomic(&permit, &abstraction, None).await?;
        let perspective = memory(
            MemoryKind::Perspective,
            Some(EdgeEndpoint::memory(
                MemoryKind::Abstraction,
                abstraction.memory_id,
            )),
        );
        let perspective = pg.ingest_fact_atomic(&permit, &perspective, None).await?;
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let context = || GoalAtomicContext {
            registry: &registry,
            author_self_perspective_id: None,
            publication: None,
        };
        let set = |request: &'static str, waits_on: Vec<GoalHandle>| CreateGoalAtomicRequest {
            draft: GoalDraft {
                owner,
                schema_id: SchemaId::new("core/simple-text-v1".into()),
                schema_version: SchemaVersion::new(1),
                title: request.into(),
                text: request.into(),
                payload: Vec::new(),
                sidecar_payload: None,
                state: GoalState::Active,
                topology: GoalTopologyWrite::new(
                    vec![GoalMotivationRef::perspective(perspective.memory_id)],
                    Vec::new(),
                    vec![GoalEvidenceRef::new(fact.memory_id)],
                )
                .expect("test topology")
                .with_prerequisites(GoalPrerequisites::new(waits_on).expect("distinct")),
                supersedes_goal_id: None,
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new(request).expect("test key"),
            },
            context: context(),
            write_act_t: None,
        };
        let a = pg
            .create_goal_atomic(
                &set("held-a", Vec::new()),
                &proxiima_core::WriteSpaces::declined(),
                &permit,
            )
            .await?;
        let c = pg
            .create_goal_atomic(
                &set("held-c", vec![a.goal_handle]),
                &proxiima_core::WriteSpaces::declined(),
                &permit,
            )
            .await?;

        let scope = owner_scope_for_tests(&[owner]);
        let mut unit = begin_owner_transaction(pg.pool_for_tests(), &scope).await?;
        let held = held_goal_readiness(&mut unit, &owner, c.goal_handle).await?;
        assert_eq!(
            held,
            Some(GoalHeadReadiness {
                head: c.goal_id,
                state: GoalState::Active,
                readiness: GoalReadiness::Waiting,
            })
        );
        let gone = GoalHandle::new(Uuid::now_v7());
        assert_eq!(held_goal_readiness(&mut unit, &owner, gone).await?, None);
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *unit)
            .await?;

        let clear = ModifyGoalAtomicRequest {
            prerequisites: Some(GoalPrerequisites::default()),
            motivated_by: None,
            owner,
            prior_goal_id: c.goal_id,
            replacement: GoalPayloadWrite {
                schema_id: SchemaId::new("core/simple-text-v1".into()),
                schema_version: SchemaVersion::new(1),
                title: "held-c-clear".into(),
                text: "held-c-clear".into(),
                payload: Vec::new(),
                sidecar_payload: None,
            },
            authorship: GoalAuthorship::User,
            request_id: IdempotencyKey::new("held-c-clear").expect("test key"),
            context: context(),
            evidence: None,
        };
        let spaces = proxiima_core::WriteSpaces::declined();
        let edit = pg.modify_goal_atomic(&clear, &spaces, GoalEditPermit::Owner(&permit));
        tokio::pin!(edit);
        tokio::select! {
            biased;
            done = &mut edit => panic!("the edit committed under the held head: {done:?}"),
            waited = blocked_by(pg.pool_for_tests(), holder) => waited?,
        }
        unit.commit().await?;
        let edited = edit.await?;

        let mut unit = begin_owner_transaction(pg.pool_for_tests(), &scope).await?;
        let held = held_goal_readiness(&mut unit, &owner, c.goal_handle).await?;
        assert_eq!(
            held,
            Some(GoalHeadReadiness {
                head: edited.goal_id,
                state: GoalState::Active,
                readiness: GoalReadiness::Ready,
            })
        );
        let stranger = OwnerId::from(UserId::new(Uuid::now_v7()));
        assert_eq!(
            held_goal_readiness(&mut unit, &stranger, c.goal_handle).await?,
            None,
            "another owner's series reads as none"
        );
        unit.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.unwrap_or_else(|e| panic!("held readiness: {e}"));
}

/// The hold serializes a read only under `READ COMMITTED`. A fresh read
/// either holds the head before an edit that adds an unmet prerequisite, so
/// the edit waits, or follows that edit and reads it. A snapshot taken before
/// such an edit would still show the replaced head as Ready, so both routes
/// refuse it by its isolation before anything is read or held.
#[tokio::test]
async fn a_held_readiness_read_refuses_a_snapshot_an_edit_has_passed() {
    use proxiima_core::{StorageError, StorageRule};
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let result: TestResult = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name))
            .await?
            .with_cold(Arc::new(MemoryColdStore));
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let permit = OwnerWritePermit::admin_for_tests(owner);
        let fact = pg
            .ingest_fact_atomic(&permit, &memory(MemoryKind::Fact, None), None)
            .await?;
        let abstraction = memory(
            MemoryKind::Abstraction,
            Some(EdgeEndpoint::memory(MemoryKind::Fact, fact.memory_id)),
        );
        let abstraction = pg.ingest_fact_atomic(&permit, &abstraction, None).await?;
        let perspective = memory(
            MemoryKind::Perspective,
            Some(EdgeEndpoint::memory(
                MemoryKind::Abstraction,
                abstraction.memory_id,
            )),
        );
        let perspective = pg.ingest_fact_atomic(&permit, &perspective, None).await?;
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let context = || GoalAtomicContext {
            registry: &registry,
            author_self_perspective_id: None,
            publication: None,
        };
        let set = |request: &'static str, waits_on: Vec<GoalHandle>| CreateGoalAtomicRequest {
            draft: GoalDraft {
                owner,
                schema_id: SchemaId::new("core/simple-text-v1".into()),
                schema_version: SchemaVersion::new(1),
                title: request.into(),
                text: request.into(),
                payload: Vec::new(),
                sidecar_payload: None,
                state: GoalState::Active,
                topology: GoalTopologyWrite::new(
                    vec![GoalMotivationRef::perspective(perspective.memory_id)],
                    Vec::new(),
                    vec![GoalEvidenceRef::new(fact.memory_id)],
                )
                .expect("test topology")
                .with_prerequisites(GoalPrerequisites::new(waits_on).expect("distinct")),
                supersedes_goal_id: None,
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new(request).expect("test key"),
            },
            context: context(),
            write_act_t: None,
        };
        let edit =
            |prior, request: &'static str, waits_on: Vec<GoalHandle>| ModifyGoalAtomicRequest {
                prerequisites: Some(GoalPrerequisites::new(waits_on).expect("distinct")),
                motivated_by: None,
                owner,
                prior_goal_id: prior,
                replacement: GoalPayloadWrite {
                    schema_id: SchemaId::new("core/simple-text-v1".into()),
                    schema_version: SchemaVersion::new(1),
                    title: request.into(),
                    text: request.into(),
                    payload: Vec::new(),
                    sidecar_payload: None,
                },
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new(request).expect("test key"),
                context: context(),
                evidence: None,
            };
        let a = pg
            .create_goal_atomic(
                &set("snapshot-a", Vec::new()),
                &proxiima_core::WriteSpaces::declined(),
                &permit,
            )
            .await?;
        let c = pg
            .create_goal_atomic(
                &set("snapshot-c", Vec::new()),
                &proxiima_core::WriteSpaces::declined(),
                &permit,
            )
            .await?;
        let scope = owner_scope_for_tests(&[owner]);
        let pool = pg.pool_for_tests();
        let held = |head, readiness| {
            Some(GoalHeadReadiness {
                head,
                state: GoalState::Active,
                readiness,
            })
        };

        // A fresh read first: it holds the Ready head, and the edit that
        // adds the unmet prerequisite waits for it.
        let mut unit = begin_owner_transaction(pool, &scope).await?;
        assert_eq!(
            held_goal_readiness(&mut unit, &owner, c.goal_handle).await?,
            held(c.goal_id, GoalReadiness::Ready)
        );
        let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *unit)
            .await?;
        let wait = edit(c.goal_id, "snapshot-c-wait", vec![a.goal_handle]);
        let spaces = proxiima_core::WriteSpaces::declined();
        let waiting = pg.modify_goal_atomic(&wait, &spaces, GoalEditPermit::Owner(&permit));
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            done = &mut waiting => panic!("the edit committed under the held head: {done:?}"),
            waited = blocked_by(pool, holder) => waited?,
        }
        unit.commit().await?;
        let c1 = waiting.await?;
        let c2 = pg
            .modify_goal_atomic(
                &edit(c1.goal_id, "snapshot-c-clear", Vec::new()),
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&permit),
            )
            .await?;

        // A snapshot established while the head is Ready, then an edit that
        // adds the unmet prerequisite commits: both routes refuse the
        // snapshot instead of holding the replaced head.
        let mut snapshot = pool
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ")
            .await?;
        crate::owner_scope::bind_owner_scope(&mut snapshot, &scope).await?;
        let seen: Uuid =
            sqlx::query_scalar("SELECT t FROM proxiima_core.goal_head WHERE handle = $1")
                .bind(c.goal_handle.into_inner())
                .fetch_one(&mut *snapshot)
                .await?;
        assert_eq!(
            seen,
            c2.goal_id.into_inner(),
            "the snapshot shows the Ready head"
        );
        let c3 = pg
            .modify_goal_atomic(
                &edit(c2.goal_id, "snapshot-c-wait-again", vec![a.goal_handle]),
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&permit),
            )
            .await?;
        let refused = |result: Result<Option<GoalHeadReadiness>, StorageError>| {
            assert!(
                matches!(
                    result,
                    Err(StorageError::Refused {
                        rule: StorageRule::ReadCommittedRequired,
                        ..
                    })
                ),
                "a snapshot is refused, not read: {result:?}"
            );
        };
        refused(held_goal_readiness(&mut snapshot, &owner, c.goal_handle).await);
        refused(
            crate::verbs::owner_reads::goal_readiness(&mut snapshot, &owner, c.goal_handle).await,
        );
        snapshot.rollback().await?;

        // A fresh read after that edit reads it.
        let mut unit = begin_owner_transaction(pool, &scope).await?;
        assert_eq!(
            held_goal_readiness(&mut unit, &owner, c.goal_handle).await?,
            held(c3.goal_id, GoalReadiness::Waiting)
        );
        unit.rollback().await?;
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.unwrap_or_else(|e| panic!("held readiness under a snapshot: {e}"));
}
