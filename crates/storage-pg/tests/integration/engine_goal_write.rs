//! The Engine's Goal writes over Postgres: a Perspective the caller does not
//! own is refused as a motivation target and as the author's Self, and a host
//! hook judges each write under the need it declares.

use std::sync::{Arc, Mutex};

use proxiima_core::authz::{
    AuthorizationHook, AuthzInput, AuthzOperation, AuthzOutcome, AuthzVeto,
};
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::verbs::goal_write::{
    ChildGoalDraft, GoalAuthorship, GoalEvidenceRef, GoalMotivationRef, GoalPayloadWrite,
    GoalTopologyWrite, GoalTransitionKind, GoalWriteOutcome, IdempotencyKey,
};
use proxiima_core::verbs::query::QueryRequest;
use proxiima_core::{
    AuthPath, AuthzContext, Engine, ErrorCode, GoalCreatePayloadWriteRequest, GoalDecomposeRequest,
    GoalMarkAchievedRequest, GoalModifyRequest, GoalTransitionRequest, MemoryId, MemoryKind,
    OwnerId, PendingWork, SimpleTextGoalV1, SpiiceRegistry, UserId,
};
use proxiima_pg_testkit::DbGuard;
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::{
    TestDerived, TestNote, fresh_pg, goal_authorship_category,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Records the write need each gate reports to a host hook.
#[derive(Debug, Default)]
struct WriteNeeds(Mutex<Vec<AuthzOperation>>);

impl WriteNeeds {
    fn take(&self) -> Vec<AuthzOperation> {
        std::mem::take(&mut *self.0.lock().expect("write need recorder lock"))
    }
}

impl AuthorizationHook for WriteNeeds {
    fn observe(&self, input: &AuthzInput<'_>, _: AuthzOutcome) {
        if matches!(
            input.operation,
            AuthzOperation::Write { .. } | AuthzOperation::GoalWork | AuthzOperation::OwnerAdmin
        ) {
            self.0
                .lock()
                .expect("write need recorder lock")
                .push(input.operation.clone());
        }
    }
}

struct World {
    pg: PgStorage,
    engine: Engine,
    owner: OwnerId,
    authz: AuthzContext,
    _db: DbGuard,
}

impl World {
    async fn new(prefix: &str) -> Self {
        Self::with_hooks(prefix, Vec::new()).await
    }

    async fn with_hooks(prefix: &str, hooks: Vec<Arc<dyn AuthorizationHook>>) -> Self {
        let (pg, db) = fresh_pg(prefix).await;
        let mut registry = SpiiceRegistry::new();
        for hook in hooks {
            registry.add_authorization_hook(hook);
        }
        let engine = Engine::new_or_panic_for_tests(
            registry.freeze_or_panic_for_tests(),
            Arc::new(pg.clone()).storage_ports(),
        );
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        Self {
            pg,
            engine,
            owner,
            authz: authenticated_context(AuthzContext::single_owner(&owner, AuthPath::HostBearer)),
            _db: db,
        }
    }

    async fn fact(&self, owner: OwnerId) -> TestResult<MemoryId> {
        Ok(TestNote::new("note", "note")
            .create(&self.pg, owner)
            .await?
            .memory_id)
    }

    /// A Perspective of `owner`, over an Abstraction over a Fact.
    async fn perspective(&self, owner: OwnerId) -> TestResult<MemoryId> {
        let fact = self.fact(owner).await?;
        let abstraction = TestDerived::abstraction(fact)
            .create(&self.pg, owner)
            .await?
            .memory_id;
        Ok(TestDerived::perspective(abstraction)
            .create(&self.pg, owner)
            .await?
            .memory_id)
    }

    fn create_request(
        &self,
        key: &str,
        motivated_by: Vec<GoalMotivationRef>,
        self_perspective: Option<MemoryId>,
    ) -> GoalCreatePayloadWriteRequest {
        GoalCreatePayloadWriteRequest {
            owner: self.owner,
            topology: topology(motivated_by),
            payload: payload_write("created"),
            request_id: request_id(key),
            authorship: GoalAuthorship::User,
            author_self_perspective_id: self_perspective,
        }
    }

    async fn create_goal(&self, key: &str) -> TestResult<GoalWriteOutcome> {
        Ok(self
            .engine
            .create_goal_from_payload_write(
                &self.authz,
                &self.create_request(key, Vec::new(), None),
            )
            .await?)
    }

    async fn goal_ids(&self) -> TestResult<Vec<proxiima_core::GoalId>> {
        let mut ids: Vec<_> = self
            .engine
            .query(&self.authz, &QueryRequest::readable())
            .await?
            .goals
            .iter()
            .map(|goal| goal.id)
            .collect();
        ids.sort();
        Ok(ids)
    }

    async fn goal_count(&self) -> TestResult<usize> {
        Ok(self
            .engine
            .query(&self.authz, &QueryRequest::readable())
            .await?
            .goals
            .len())
    }
}

fn topology(motivated_by: Vec<GoalMotivationRef>) -> GoalTopologyWrite {
    GoalTopologyWrite::new(motivated_by, Vec::new(), Vec::new()).expect("test topology")
}

fn payload_write(title: &str) -> GoalPayloadWrite {
    GoalPayloadWrite::from_payload(title, "Test goal", SimpleTextGoalV1 {}).expect("test payload")
}

fn request_id(key: &str) -> IdempotencyKey {
    IdempotencyKey::new(key).expect("valid idempotency key")
}

fn foreign_owner() -> OwnerId {
    OwnerId::from(UserId::new(Uuid::now_v7()))
}

#[tokio::test]
async fn author_self_perspective_denies_foreign_write_owner() -> TestResult {
    let w = World::new("engine_goal_self_foreign").await;
    let foreign = w.perspective(foreign_owner()).await?;

    let err = w
        .engine
        .create_goal_from_payload_write(
            &w.authz,
            &w.create_request("self-foreign", Vec::new(), Some(foreign)),
        )
        .await
        .expect_err("a foreign author Self perspective must be refused");

    assert_eq!(err.code, ErrorCode::Forbidden);
    assert_eq!(w.goal_count().await?, 0);
    Ok(())
}

#[tokio::test]
async fn author_self_perspective_allows_writable_perspective() -> TestResult {
    let w = World::new("engine_goal_self_own").await;
    let own = w.perspective(w.owner).await?;

    w.engine
        .create_goal_from_payload_write(
            &w.authz,
            &w.create_request("self-own", Vec::new(), Some(own)),
        )
        .await?;

    assert_eq!(w.goal_count().await?, 1);
    Ok(())
}

// `Causa.goal_motivations_valid`.
#[tokio::test]
async fn create_goal_from_payload_write_rejects_foreign_perspective_target() -> TestResult {
    let w = World::new("engine_goal_create_foreign").await;
    let foreign = w.perspective(foreign_owner()).await?;

    let err = w
        .engine
        .create_goal_from_payload_write(
            &w.authz,
            &w.create_request(
                "create-foreign-target",
                vec![GoalMotivationRef::perspective(foreign)],
                None,
            ),
        )
        .await
        .expect_err("a foreign target Perspective must be rejected before the write");

    assert_eq!(err.code, ErrorCode::NotFound);
    assert_eq!(
        err.message,
        format!("memory {} not found", foreign.into_inner())
    );
    assert_eq!(w.goal_count().await?, 0);
    Ok(())
}

// `Causa.goal_motivations_valid`.
#[tokio::test]
async fn decompose_goal_rejects_foreign_perspective_target() -> TestResult {
    let w = World::new("engine_goal_decompose_foreign").await;
    let parent = w.create_goal("decompose-parent").await?;
    let foreign = w.perspective(foreign_owner()).await?;

    let err = w
        .engine
        .decompose_goal(
            &w.authz,
            &GoalDecomposeRequest {
                owner: w.owner,
                parent_goal_id: parent.goal_id,
                authorship: GoalAuthorship::User,
                topology: topology(vec![GoalMotivationRef::perspective(foreign)]),
                children: proxiima_core::verbs::goal_write::ChildGoalDrafts::new(vec![
                    ChildGoalDraft {
                        prerequisites: proxiima_core::GoalPrerequisites::default(),
                        payload: payload_write("child"),
                        evidence: Vec::new(),
                        request_id: request_id("decompose-foreign-target"),
                    },
                ])
                .expect("admitted children"),
                author_self_perspective_id: None,
            },
        )
        .await
        .expect_err("a foreign target Perspective must be rejected before the write");

    assert_eq!(err.code, ErrorCode::NotFound);
    assert_eq!(
        err.message,
        format!("memory {} not found", foreign.into_inner())
    );
    assert_eq!(w.goal_count().await?, 1, "only the parent exists");
    Ok(())
}

/// A host hook judges each Goal write under the need it declares: set, modify
/// and transition are Goal work, achieve and decompose are owner
/// administration, and none of them is a memory write.
#[tokio::test]
async fn a_hook_sees_each_goal_write_under_its_declared_need() -> TestResult {
    let needs = Arc::new(WriteNeeds::default());
    let w = World::with_hooks("engine_goal_needs", vec![needs.clone()]).await;

    let created = w.create_goal("need-create").await?;
    assert_eq!(needs.take(), [AuthzOperation::GoalWork], "set");

    let modified = w
        .engine
        .modify_goal(
            &w.authz,
            &GoalModifyRequest {
                prerequisites: None,
                owner: w.owner,
                prior_goal_id: created.goal_id,
                replacement: payload_write("modified"),
                authorship: GoalAuthorship::User,
                request_id: request_id("need-modify"),
                evidence: None,
                motivated_by: None,
                author_self_perspective_id: None,
            },
        )
        .await?;
    assert_eq!(needs.take(), [AuthzOperation::GoalWork], "modify");

    w.engine
        .transition_goal(
            &w.authz,
            &GoalTransitionRequest {
                owner: w.owner,
                prior_goal_id: modified.goal_id,
                transition: GoalTransitionKind::Pause {
                    pending: PendingWork::Keep,
                    reason: proxiima_core::PauseReason::new("waiting on input")
                        .expect("valid reason"),
                },
                authorship: GoalAuthorship::User,
                request_id: request_id("need-transition"),
                author_self_perspective_id: None,
            },
        )
        .await?;
    assert_eq!(needs.take(), [AuthzOperation::GoalWork], "transition");

    let to_achieve = w.create_goal("need-to-achieve").await?;
    let evidence = w.fact(w.owner).await?;
    needs.take();
    w.engine
        .mark_goal_achieved(
            &w.authz,
            &GoalMarkAchievedRequest {
                note: None,
                owner: w.owner,
                prior_goal_id: to_achieve.goal_id,
                authorship: GoalAuthorship::User,
                request_id: request_id("need-achieve"),
                evidence: vec![GoalEvidenceRef::new(evidence)],
                author_self_perspective_id: None,
            },
        )
        .await?;
    assert_eq!(needs.take(), [AuthzOperation::OwnerAdmin], "achieve");

    let parent = w.create_goal("need-parent").await?;
    needs.take();
    w.engine
        .decompose_goal(
            &w.authz,
            &GoalDecomposeRequest {
                owner: w.owner,
                parent_goal_id: parent.goal_id,
                authorship: GoalAuthorship::User,
                topology: topology(Vec::new()),
                children: proxiima_core::verbs::goal_write::ChildGoalDrafts::new(vec![
                    ChildGoalDraft {
                        prerequisites: proxiima_core::GoalPrerequisites::default(),
                        payload: payload_write("child"),
                        evidence: Vec::new(),
                        request_id: request_id("need-decompose-child"),
                    },
                ])
                .expect("admitted children"),
                author_self_perspective_id: None,
            },
        )
        .await?;
    assert_eq!(needs.take(), [AuthzOperation::OwnerAdmin], "decompose");
    Ok(())
}

// `Proxiima.Goals.decomposeReplay`.
#[tokio::test]
async fn a_decomposition_replays_only_its_own_batch() -> TestResult {
    let w = World::new("engine_goal_decompose_batch").await;
    let parent = w.create_goal("batch-parent").await?;
    let child = |title: &str| ChildGoalDraft {
        prerequisites: proxiima_core::GoalPrerequisites::default(),
        payload: payload_write(title),
        evidence: Vec::new(),
        request_id: request_id(title),
    };
    let w = &w;
    let decompose = |children: Vec<ChildGoalDraft>| {
        let request = GoalDecomposeRequest {
            owner: w.owner,
            parent_goal_id: parent.goal_id,
            authorship: GoalAuthorship::User,
            topology: topology(Vec::new()),
            children: proxiima_core::verbs::goal_write::ChildGoalDrafts::new(children)
                .expect("admitted children"),
            author_self_perspective_id: None,
        };
        async move { w.engine.decompose_goal(&w.authz, &request).await }
    };
    decompose(vec![child("batch-one-a"), child("batch-one-b")]).await?;
    decompose(vec![child("batch-two-a"), child("batch-two-b")]).await?;
    let replayed = decompose(vec![child("batch-one-a"), child("batch-one-b")]).await?;
    assert!(replayed.idempotent_replay, "a batch replays as a whole");

    let goals = w.goal_count().await?;
    let mixed = decompose(vec![child("batch-one-a"), child("batch-two-b")])
        .await
        .expect_err("children of two batches are no committed batch");
    assert_eq!(mixed.code, ErrorCode::IdempotencyConflict, "{mixed:?}");
    assert_eq!(w.goal_count().await?, goals, "nothing is written");
    Ok(())
}

/// A decomposition whose shared topology waits on an unmet Goal, with a child
/// that declares no prerequisite of its own, is refused as an invalid
/// `prerequisites` argument and writes nothing; the same child under the same
/// key then decomposes as a fresh write.
#[tokio::test]
async fn a_decomposition_shares_no_prerequisite() -> TestResult {
    let w = World::new("engine_goal_decompose_shared_prerequisite").await;
    let parent = w.create_goal("shared-parent").await?;
    let unmet = w.create_goal("shared-unmet").await?;
    let request = |shared: GoalTopologyWrite| GoalDecomposeRequest {
        owner: w.owner,
        parent_goal_id: parent.goal_id,
        authorship: GoalAuthorship::User,
        topology: shared,
        children: proxiima_core::verbs::goal_write::ChildGoalDrafts::new(vec![ChildGoalDraft {
            prerequisites: proxiima_core::GoalPrerequisites::default(),
            payload: payload_write("shared-child"),
            evidence: Vec::new(),
            request_id: request_id("shared-child"),
        }])
        .expect("admitted children"),
        author_self_perspective_id: None,
    };
    let goals = w.goal_count().await?;
    let refused = w
        .engine
        .decompose_goal(
            &w.authz,
            &request(
                topology(Vec::new()).with_prerequisites(
                    proxiima_core::GoalPrerequisites::new(vec![unmet.goal_handle])
                        .expect("one prerequisite"),
                ),
            ),
        )
        .await
        .expect_err("a shared prerequisite is refused");
    assert_eq!(refused.code, ErrorCode::InvalidArgument, "{refused:?}");
    assert_eq!(
        refused.message,
        format!(
            "invalid argument prerequisites: {}",
            proxiima_core::verbs::goal_write::DECOMPOSE_PREREQUISITES_PER_CHILD
        )
    );
    assert_eq!(w.goal_count().await?, goals, "nothing is written");
    let written = w
        .engine
        .decompose_goal(&w.authz, &request(topology(Vec::new())))
        .await?;
    assert!(!written.idempotent_replay, "the refusal recorded no replay");
    Ok(())
}

/// Refuses reads of one memory kind while it is set.
#[derive(Debug, Default)]
struct RefuseKind(Mutex<Option<MemoryKind>>);

impl RefuseKind {
    fn set(&self, kind: Option<MemoryKind>) {
        *self.0.lock().expect("refused kind lock") = kind;
    }
}

impl AuthorizationHook for RefuseKind {
    fn veto(&self, input: &AuthzInput<'_>) -> Result<(), AuthzVeto> {
        match input.operation {
            AuthzOperation::Read { kind }
                if Some(kind) == *self.0.lock().expect("refused kind lock") =>
            {
                Err(AuthzVeto("evidence refused".into()))
            }
            _ => Ok(()),
        }
    }
}

/// A modify that omits evidence names none (`Proxiima.Goals.evidenceStatement`):
/// a host hook that refuses reading the evidence in force does not refuse it,
/// its row pins nothing, and a read of it still lists that evidence as the set
/// declared it. A modify that supplies a refused target is refused and leaves
/// the Goal as it was.
#[tokio::test]
async fn a_modify_that_omits_evidence_authorizes_none_of_it() -> TestResult {
    let hook = Arc::new(RefuseKind::default());
    let w = World::with_hooks("engine_goal_omitted", vec![hook.clone()]).await;
    let fact = w.fact(w.owner).await?;
    let abstraction = TestDerived::abstraction(fact)
        .create(&w.pg, w.owner)
        .await?
        .memory_id;
    let goal = w
        .engine
        .create_goal_from_payload_write(
            &w.authz,
            &GoalCreatePayloadWriteRequest {
                topology: GoalTopologyWrite::new(
                    Vec::new(),
                    Vec::new(),
                    vec![
                        GoalEvidenceRef::new(fact),
                        GoalEvidenceRef::new(abstraction),
                    ],
                )?,
                ..w.create_request("omitted-create", Vec::new(), None)
            },
        )
        .await?;
    let modify = |prior, key: &str, evidence: Option<Vec<GoalEvidenceRef>>| GoalModifyRequest {
        prerequisites: None,
        owner: w.owner,
        prior_goal_id: prior,
        replacement: payload_write("modified"),
        authorship: GoalAuthorship::User,
        request_id: request_id(key),
        evidence,
        motivated_by: None,
        author_self_perspective_id: None,
    };

    hook.set(Some(MemoryKind::Fact));
    let kept = w
        .engine
        .modify_goal(&w.authz, &modify(goal.goal_id, "omitted", None))
        .await?;
    assert_eq!(kept.edge_count, 0, "the modify pins nothing");
    // A row read probes the veto with a Fact read, so it reads with none.
    hook.set(None);
    let mut read = QueryRequest::readable();
    read.entity_kind = Some(proxiima_core::EntityKind::Goal);
    read.goal_ids = vec![kept.goal_id];
    let rows = w.engine.query(&w.authz, &read).await?.goals;
    assert_eq!(rows.len(), 1, "the kept version reads");
    assert_eq!(
        rows[0].evidence,
        vec![
            proxiima_core::DeclaredEvidence {
                memory: fact,
                declared_by: goal.goal_id,
            },
            proxiima_core::DeclaredEvidence {
                memory: abstraction,
                declared_by: goal.goal_id,
            },
        ],
    );

    let before = w.goal_ids().await?;
    hook.set(Some(MemoryKind::Fact));
    let err = w
        .engine
        .modify_goal(
            &w.authz,
            &modify(
                kept.goal_id,
                "supplied",
                Some(vec![GoalEvidenceRef::new(fact)]),
            ),
        )
        .await
        .expect_err("a refused supplied target refuses the modify");
    assert_eq!(err.code, ErrorCode::NotFound);
    assert_eq!(
        err.message,
        format!("memory {} not found", fact.into_inner())
    );
    hook.set(None);
    assert_eq!(w.goal_ids().await?, before);
    Ok(())
}

/// The author category the store keeps for a user-authored write is `user`.
#[tokio::test]
async fn a_user_authored_goal_stores_the_user_category() -> TestResult {
    let w = World::new("engine_goal_user_category").await;
    let goal = w.create_goal("user-category").await?;

    assert_eq!(
        goal_authorship_category(w.pg.pool_for_tests(), goal.goal_id).await?,
        "user"
    );
    Ok(())
}
