//! An identical retry that overlaps its first write replays what the first
//! write committed, though a prerequisite it declares stopped being
//! declarable in between: the retry waits on the request before its first
//! replay probe, so no admission against a since changed head refuses it.
//! Each test parks the first write after its admission on one of the version
//! locks its write takes, abandons the prerequisite, then sends the retry.
#![allow(clippy::too_many_lines)]

use std::sync::Arc;
use std::time::Duration;

use crate::PgStorage;
use crate::owner_scope::begin_owner_transaction;
use crate::test_fixtures::create_core_db;
use crate::verbs::forget::{MemoryColdStore, lock_lifecycle_targets_tx};
use proxiima_core::storage_ports::{
    FactIngestPort, GoalWritePort, OwnerWritePermit, WriteSessionFactory,
};
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::verbs::goal_write::{
    ChildGoalDraft, ChildGoalDrafts, CreateGoalAtomicRequest, DecomposeGoalAtomicRequest,
    GoalAtomicContext, GoalAuthorship, GoalDraft, GoalEvidenceRef, GoalMotivationRef,
    GoalPayloadWrite, GoalState, GoalTopologyWrite, GoalTransitionKind, GoalWriteOutcome,
    IdempotencyKey, ModifyGoalAtomicRequest, TransitionGoalAtomicRequest,
};
use proxiima_core::{
    EdgeEndpoint, GoalEditPermit, GoalHandle, GoalId, GoalPrerequisites, MemoryId, MemoryKind,
    OwnerId, SchemaId, SchemaVersion, SpiiceRegistry, SpiiceRegistryFrozen, StorageError, UserId,
};
use proxiima_pg_testkit::{db_url, drop_db};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn memory(kind: MemoryKind, grounds: Option<EdgeEndpoint>) -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new(format!("retry/{}", kind.entity_kind().as_str())),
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

fn payload(title: &str) -> GoalPayloadWrite {
    GoalPayloadWrite {
        schema_id: SchemaId::new("core/simple-text-v1".into()),
        schema_version: SchemaVersion::new(1),
        title: title.into(),
        text: title.into(),
        payload: Vec::new(),
        sidecar_payload: None,
    }
}

fn key(raw: &str) -> IdempotencyKey {
    IdempotencyKey::new(raw).expect("test key")
}

fn waits_on(handles: &[GoalHandle]) -> GoalPrerequisites {
    GoalPrerequisites::new(handles.to_vec()).expect("distinct")
}

/// A Fact and the Perspective it grounds: the evidence and motivation one
/// Goal's writes lock, kept apart from every other Goal's here.
#[derive(Clone, Copy)]
struct Grounds {
    fact: MemoryId,
    perspective: MemoryId,
}

struct Fixture {
    db_name: String,
    pg: PgStorage,
    owner: OwnerId,
    permit: OwnerWritePermit,
    registry: SpiiceRegistryFrozen,
}

impl Fixture {
    async fn new() -> TestResult<Self> {
        let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
        if let Err(e) = create_core_db(&db_name).await {
            panic!("PG required for tests but admin connect failed: {e}");
        }
        let pg = PgStorage::connect_for_tests(db_url(&db_name))
            .await?
            .with_cold(Arc::new(MemoryColdStore));
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        Ok(Self {
            db_name,
            pg,
            owner,
            permit: OwnerWritePermit::admin_for_tests(owner),
            registry: SpiiceRegistry::new().freeze_or_panic_for_tests(),
        })
    }

    async fn catch_ups(&self) -> TestResult<i64> {
        let count = sqlx::query_scalar("SELECT count(*) FROM proxiima_core.embedding_catch_ups");
        Ok(count.fetch_one(self.pg.pool_for_tests()).await?)
    }

    fn context(&self) -> GoalAtomicContext<'_> {
        GoalAtomicContext {
            registry: &self.registry,
            author_self_perspective_id: None,
            publication: None,
        }
    }

    async fn grounds(&self) -> TestResult<Grounds> {
        let fact = self
            .pg
            .ingest_fact_atomic(&self.permit, &memory(MemoryKind::Fact, None), None)
            .await?
            .memory_id;
        let abstraction = memory(
            MemoryKind::Abstraction,
            Some(EdgeEndpoint::memory(MemoryKind::Fact, fact)),
        );
        let abstraction = self
            .pg
            .ingest_fact_atomic(&self.permit, &abstraction, None)
            .await?
            .memory_id;
        let perspective = memory(
            MemoryKind::Perspective,
            Some(EdgeEndpoint::memory(MemoryKind::Abstraction, abstraction)),
        );
        let perspective = self
            .pg
            .ingest_fact_atomic(&self.permit, &perspective, None)
            .await?
            .memory_id;
        Ok(Grounds { fact, perspective })
    }

    fn set_request(
        &self,
        request: &str,
        grounds: Grounds,
        prerequisites: &[GoalHandle],
    ) -> CreateGoalAtomicRequest<'_> {
        CreateGoalAtomicRequest {
            draft: GoalDraft {
                owner: self.owner,
                schema_id: SchemaId::new("core/simple-text-v1".into()),
                schema_version: SchemaVersion::new(1),
                title: request.into(),
                text: request.into(),
                payload: Vec::new(),
                sidecar_payload: None,
                state: GoalState::Active,
                topology: GoalTopologyWrite::new(
                    vec![GoalMotivationRef::perspective(grounds.perspective)],
                    Vec::new(),
                    vec![GoalEvidenceRef::new(grounds.fact)],
                )
                .expect("test topology")
                .with_prerequisites(waits_on(prerequisites)),
                supersedes_goal_id: None,
                authorship: GoalAuthorship::User,
                request_id: key(request),
            },
            context: self.context(),
            write_act_t: None,
        }
    }

    async fn set(&self, request: &str, grounds: Grounds) -> TestResult<GoalWriteOutcome> {
        Ok(self
            .pg
            .create_goal_atomic(
                &self.set_request(request, grounds, &[]),
                &proxiima_core::WriteSpaces::declined(),
                &self.permit,
            )
            .await?)
    }

    fn modify_request(
        &self,
        prior: GoalId,
        request: &str,
        prerequisites: &[GoalHandle],
    ) -> ModifyGoalAtomicRequest<'_> {
        ModifyGoalAtomicRequest {
            prerequisites: Some(waits_on(prerequisites)),
            motivated_by: None,
            owner: self.owner,
            prior_goal_id: prior,
            replacement: payload(request),
            authorship: GoalAuthorship::User,
            request_id: key(request),
            context: self.context(),
            evidence: None,
        }
    }

    fn decompose_request(
        &self,
        parent: GoalId,
        grounds: Grounds,
        child: &str,
        prerequisites: &[GoalHandle],
    ) -> DecomposeGoalAtomicRequest<'_> {
        DecomposeGoalAtomicRequest {
            owner: self.owner,
            parent_goal_id: parent,
            authorship: GoalAuthorship::User,
            context: self.context(),
            topology: GoalTopologyWrite::new(
                vec![GoalMotivationRef::perspective(grounds.perspective)],
                Vec::new(),
                Vec::new(),
            )
            .expect("test topology"),
            children: ChildGoalDrafts::new(vec![ChildGoalDraft {
                payload: payload(child),
                evidence: vec![GoalEvidenceRef::new(grounds.fact)],
                prerequisites: waits_on(prerequisites),
                request_id: key(child),
            }])
            .expect("one child"),
        }
    }

    /// Abandon `goal` and commit, while a write may be parked elsewhere.
    async fn abandon(&self, goal: GoalId, request: &str) -> TestResult {
        self.pg
            .transition_goal_atomic(
                &TransitionGoalAtomicRequest {
                    owner: self.owner,
                    prior_goal_id: goal,
                    transition: GoalTransitionKind::Abandon { note: None },
                    authorship: GoalAuthorship::User,
                    request_id: key(request),
                    context: self.context(),
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.permit),
            )
            .await?;
        Ok(())
    }

    /// A transaction holding the version lock every write naming `target`
    /// takes after its admission, and its backend.
    async fn park_on(
        &self,
        target: Uuid,
    ) -> TestResult<(sqlx::Transaction<'static, sqlx::Postgres>, i32)> {
        let scope = owner_scope_for_tests(&[self.owner]);
        let mut park = begin_owner_transaction(self.pg.pool_for_tests(), &scope).await?;
        lock_lifecycle_targets_tx(&mut park, &[target]).await?;
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *park)
            .await?;
        Ok((park, pid))
    }

    async fn finish(self, result: TestResult, what: &str) {
        let _ = drop_db(&self.db_name).await;
        result.unwrap_or_else(|e| panic!("{what}: {e}"));
    }
}

/// The backend that waits on a lock `holder` holds.
async fn waiter_of(pool: &sqlx::PgPool, holder: i32) -> TestResult<i32> {
    Ok(tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiter: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) LIMIT 1",
            )
            .bind(holder)
            .fetch_optional(pool)
            .await?;
            if let Some(waiter) = waiter {
                return Ok::<i32, sqlx::Error>(waiter);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??)
}

/// Run `first` until it waits on `parked`, abandon `prerequisite`, run
/// `retry` until it waits on `first`, then release the park: the first write
/// commits and the retry replays it.
async fn overlap<F, R, T>(
    f: &Fixture,
    (park, parked): (sqlx::Transaction<'static, sqlx::Postgres>, i32),
    first: F,
    prerequisite: GoalId,
    retry: R,
) -> TestResult<(T, T)>
where
    F: std::future::Future<Output = Result<T, StorageError>>,
    R: std::future::Future<Output = Result<T, StorageError>>,
    T: std::fmt::Debug,
{
    let pool = f.pg.pool_for_tests();
    tokio::pin!(first);
    let first_pid = tokio::select! {
        biased;
        done = &mut first => panic!("the first write finished under the park: {done:?}"),
        waiter = waiter_of(pool, parked) => waiter?,
    };
    f.abandon(prerequisite, "retry-abandon-prerequisite")
        .await?;
    tokio::pin!(retry);
    tokio::select! {
        biased;
        done = &mut retry => panic!("the retry answered before its first write committed: {done:?}"),
        waiter = waiter_of(pool, first_pid) => { waiter?; }
    }
    let before = f.catch_ups().await?;
    park.commit().await?;
    let first = first.await?;
    let retry = retry.await?;
    // The first write names no space; the retry wrote nothing to catch up on.
    assert_eq!(f.catch_ups().await?, before + 1);
    Ok((first, retry))
}

#[tokio::test]
async fn an_overlapping_set_retry_replays_its_committed_write() {
    let f = Fixture::new().await.expect("fixture");
    let result = async {
        let q = f.set("set-q", f.grounds().await?).await?;
        let grounds = f.grounds().await?;
        let request = f.set_request("set-w", grounds, &[q.goal_handle]);
        let park = f.park_on(grounds.fact.into_inner()).await?;
        let (first, retry) = overlap(
            &f,
            park,
            f.pg.create_goal_atomic(
                &request,
                &proxiima_core::WriteSpaces::unrouted(f.owner),
                &f.permit,
            ),
            q.goal_id,
            f.pg.create_goal_atomic(
                &request,
                &proxiima_core::WriteSpaces::unrouted(f.owner),
                &f.permit,
            ),
        )
        .await?;
        assert!(!first.idempotent_replay);
        assert!(retry.idempotent_replay, "{retry:?}");
        assert_eq!(retry.goal_id, first.goal_id);
        Ok(())
    }
    .await;
    f.finish(result, "an overlapping set retry").await;
}

#[tokio::test]
async fn an_overlapping_modify_retry_replays_its_committed_write() {
    let f = Fixture::new().await.expect("fixture");
    let result = async {
        let q = f.set("modify-q", f.grounds().await?).await?;
        let s = f.set("modify-s", f.grounds().await?).await?;
        let request = f.modify_request(s.goal_id, "modify-s-q", &[q.goal_handle]);
        let park = f.park_on(s.goal_id.into_inner()).await?;
        let (first, retry) = overlap(
            &f,
            park,
            f.pg.modify_goal_atomic(
                &request,
                &proxiima_core::WriteSpaces::unrouted(f.owner),
                GoalEditPermit::Owner(&f.permit),
            ),
            q.goal_id,
            f.pg.modify_goal_atomic(
                &request,
                &proxiima_core::WriteSpaces::unrouted(f.owner),
                GoalEditPermit::Owner(&f.permit),
            ),
        )
        .await?;
        assert!(!first.idempotent_replay);
        assert!(retry.idempotent_replay, "{retry:?}");
        assert_eq!(retry.goal_id, first.goal_id);

        // A changed list under the same key still conflicts.
        let changed = f.modify_request(s.goal_id, "modify-s-q", &[]);
        assert!(
            f.pg.modify_goal_atomic(
                &changed,
                &proxiima_core::WriteSpaces::unrouted(f.owner),
                GoalEditPermit::Owner(&f.permit)
            )
            .await
            .is_err(),
            "a changed declaration under the key is no replay"
        );
        Ok(())
    }
    .await;
    f.finish(result, "an overlapping modify retry").await;
}

#[tokio::test]
async fn an_overlapping_decompose_retry_replays_its_committed_write() {
    let f = Fixture::new().await.expect("fixture");
    let result = async {
        let q = f.set("decompose-q", f.grounds().await?).await?;
        let p = f.set("decompose-p", f.grounds().await?).await?;
        let grounds = f.grounds().await?;
        let request = f.decompose_request(p.goal_id, grounds, "decompose-c", &[q.goal_handle]);
        let park = f.park_on(p.goal_id.into_inner()).await?;
        let (first, retry) = overlap(
            &f,
            park,
            f.pg.decompose_goal_atomic(
                &request,
                &proxiima_core::WriteSpaces::unrouted(f.owner),
                &f.permit,
            ),
            q.goal_id,
            f.pg.decompose_goal_atomic(
                &request,
                &proxiima_core::WriteSpaces::unrouted(f.owner),
                &f.permit,
            ),
        )
        .await?;
        assert!(!first.idempotent_replay);
        assert!(retry.idempotent_replay, "{retry:?}");
        assert_eq!(
            retry.children[0].outcome.goal_id,
            first.children[0].outcome.goal_id
        );
        Ok(())
    }
    .await;
    f.finish(result, "an overlapping decompose retry").await;
}

/// A set in a unit of work and a set of its own send one request as the
/// first write of their owner. The unit waits for the owner's row before it
/// holds the request's key, so the other set takes the key and the unit
/// replays it.
#[tokio::test]
async fn a_unit_waits_for_its_owners_first_write_before_it_takes_the_key() {
    let f = Fixture::new().await.expect("fixture");
    let result = async {
        let nothing = Grounds {
            fact: MemoryId::new(Uuid::nil()),
            perspective: MemoryId::new(Uuid::nil()),
        };
        let mut request = f.set_request("first-write", nothing, &[]);
        request.draft.topology = GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())?;
        let named = super::super::authority::GoalWorkSources {
            goals: Vec::new(),
            evidence: &[],
            memories: Vec::new(),
        };
        let spaces = proxiima_core::WriteSpaces::unrouted(f.owner);
        let (mut first, _) =
            super::super::authority::begin_goal_work(&f.pg, &f.permit, &named, &spaces).await?;
        let first_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *first)
            .await?;
        let mut unit = WriteSessionFactory::begin(&f.pg, f.permit.owner_scope()).await?;
        let (stored, replayed) = {
            let in_unit = unit.create_goal(&request, &spaces, &f.permit);
            tokio::pin!(in_unit);
            tokio::select! {
                biased;
                done = &mut in_unit => panic!("the unit did not wait: {done:?}"),
                waiter = waiter_of(f.pg.pool_for_tests(), first_pid) => { waiter?; }
            }
            let (stored, _) = super::super::commands::create_goal_in_tx(
                &mut first,
                &f.pg.sidecars,
                &f.pg.goal_heads(),
                &request,
                &spaces,
                super::super::CreatePermit {
                    permit: &f.permit,
                    role_read: true,
                },
                f.pg.store_number,
            )
            .await?;
            first.commit().await?;
            (stored, in_unit.await?)
        };
        assert!(replayed.idempotent_replay, "{replayed:?}");
        assert_eq!(replayed.goal_id, stored.goal_id);
        // The other set wrote the version and has not persisted its route here.
        unit.commit().await?;
        assert_eq!(f.catch_ups().await?, 0);
        Ok(())
    }
    .await;
    f.finish(result, "a unit beside its owner's first write")
        .await;
}
