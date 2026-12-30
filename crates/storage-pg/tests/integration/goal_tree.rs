//! Decomposed chains share the parent lifecycle locks and close from the leaves up.
#![allow(clippy::doc_markdown, clippy::too_many_lines)]

use std::sync::Arc;

use proxiima_core::publication::{
    PublicationExtensions, PublicationLimits, PublicationSource, PublicationStamp,
};
use proxiima_core::storage_ports::{
    FactIngestPort, GoalWritePort, MemoryReadPort, OwnerWritePermit,
};
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::verbs::goal_write::{
    AchieveGoalAtomicRequest, ChildGoalDraft, CreateGoalAtomicRequest, DecomposeGoalAtomicRequest,
    GoalAtomicContext, GoalAuthorship, GoalDependencyRef, GoalDraft, GoalEvidenceRef,
    GoalMotivationRef, GoalPayloadWrite, GoalState, GoalTopologyWrite, GoalTransitionKind,
    GoalWriteOutcome, IdempotencyKey, ModifyGoalAtomicRequest, TransitionGoalAtomicRequest,
};
use proxiima_core::{
    EdgeEndpoint, GoalId, MemoryId, OwnerId, PendingWork, SchemaId, SchemaVersion, SpiiceRegistry,
    SpiiceRegistryFrozen, StorageError, UserId,
};
use proxiima_core::{GoalEditPermit, MemoryKind};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::create_core_db;
use proxiima_storage_pg::verbs::forget::MemoryColdStore;
use uuid::Uuid;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;
type History = (String, String, i32, Option<Uuid>, Option<String>);
/// A version and its stored change: kind, pending, reason and note.
type Recorded = (
    Uuid,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn fact_draft(kind: MemoryKind) -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new(format!("tree/{}", kind.entity_kind().as_str())),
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
        additional_references: Vec::new(),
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
    IdempotencyKey::new(raw).expect("test idempotency key")
}

struct Tree {
    db_name: String,
    pg: PgStorage,
    owner: OwnerId,
    permit: OwnerWritePermit,
    registry: SpiiceRegistryFrozen,
    /// Set by `new_listenable`: goal writes carry a publication stamp, so
    /// each one also records a `core/goal-change-v1` change.
    feed: Option<(PublicationSource, PublicationExtensions)>,
    fact: MemoryId,
    perspective: MemoryId,
}

impl Tree {
    /// A tree whose goal writes publish `core/goal-change-v1` records.
    async fn new_listenable() -> TestResult<Self> {
        let mut tree = Self::new().await?;
        let mut listenable = SpiiceRegistry::new();
        listenable.publish_goal_changes();
        tree.registry = listenable.freeze_or_panic_for_tests();
        tree.feed = Some((
            PublicationSource::new("urn:proxiima:goal-tree-test")?,
            PublicationExtensions::default(),
        ));
        Ok(tree)
    }

    async fn new() -> TestResult<Self> {
        let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
        if let Err(e) = create_core_db(&db_name).await {
            panic!("PG required for tests but admin connect failed: {e}");
        }
        let pg = PgStorage::connect_for_tests(db_url(&db_name))
            .await?
            .with_cold(Arc::new(MemoryColdStore));
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let permit = OwnerWritePermit::admin_for_tests(owner);
        let fact = pg
            .ingest_fact_atomic(&permit, &fact_draft(MemoryKind::Fact), None)
            .await?;
        let mut abs = fact_draft(MemoryKind::Abstraction);
        abs.additional_references = vec![EdgeEndpoint::memory(
            proxiima_core::MemoryKind::Fact,
            fact.memory_id,
        )];
        let abs = pg.ingest_fact_atomic(&permit, &abs, None).await?;
        let mut perspective = fact_draft(MemoryKind::Perspective);
        perspective.additional_references = vec![EdgeEndpoint::memory(
            proxiima_core::MemoryKind::Abstraction,
            abs.memory_id,
        )];
        let perspective = pg.ingest_fact_atomic(&permit, &perspective, None).await?;
        Ok(Self {
            db_name,
            pg,
            owner,
            permit,
            registry: SpiiceRegistry::new().freeze_or_panic_for_tests(),
            feed: None,
            fact: fact.memory_id,
            perspective: perspective.memory_id,
        })
    }

    fn context(&self) -> GoalAtomicContext<'_> {
        GoalAtomicContext {
            registry: &self.registry,
            author_self_perspective_id: None,
            publication: self.feed.as_ref().map(|(source, extensions)| {
                PublicationStamp::new(source, None, extensions, PublicationLimits::default())
            }),
        }
    }

    fn topology(&self, dependencies: &[GoalId], evidence: bool) -> GoalTopologyWrite {
        GoalTopologyWrite::new(
            vec![GoalMotivationRef::perspective(self.perspective)],
            dependencies
                .iter()
                .copied()
                .map(GoalDependencyRef::new)
                .collect(),
            if evidence {
                vec![GoalEvidenceRef::new(self.fact)]
            } else {
                Vec::new()
            },
        )
        .expect("test topology")
    }

    async fn create(&self, request: &str, dependencies: &[GoalId]) -> TestResult<GoalId> {
        let draft = GoalDraft {
            owner: self.owner,
            schema_id: SchemaId::new("core/simple-text-v1".into()),
            schema_version: SchemaVersion::new(1),
            title: request.into(),
            text: request.into(),
            payload: Vec::new(),
            sidecar_payload: None,
            state: GoalState::Active,
            topology: self.topology(dependencies, true),
            supersedes_goal_id: None,
            authorship: GoalAuthorship::User,
            request_id: proxiima_core::verbs::goal_write::IdempotencyKey::new(request)
                .expect("a valid key"),
        };
        let outcome = self
            .pg
            .create_goal_atomic(
                &CreateGoalAtomicRequest {
                    draft,
                    context: self.context(),
                    write_act_t: None,
                },
                &proxiima_core::WriteSpaces::declined(),
                &self.permit,
            )
            .await?;
        Ok(outcome.goal_id)
    }

    async fn decompose(&self, parent: GoalId, children: &[&str]) -> TestResult<Vec<GoalId>> {
        let outcome = self
            .pg
            .decompose_goal_atomic(
                &DecomposeGoalAtomicRequest {
                    owner: self.owner,
                    parent_goal_id: parent,
                    authorship: GoalAuthorship::User,
                    context: self.context(),
                    topology: self.topology(&[], false),
                    children: proxiima_core::verbs::goal_write::ChildGoalDrafts::new(
                        children
                            .iter()
                            .map(|request| ChildGoalDraft {
                                prerequisites: proxiima_core::GoalPrerequisites::default(),
                                payload: payload(request),
                                evidence: vec![GoalEvidenceRef::new(self.fact)],
                                request_id: key(request),
                            })
                            .collect(),
                    )
                    .expect("admitted children"),
                },
                &proxiima_core::WriteSpaces::declined(),
                &self.permit,
            )
            .await?;
        Ok(outcome.children.iter().map(|c| c.outcome.goal_id).collect())
    }

    async fn transition(
        &self,
        prior: GoalId,
        transition: GoalTransitionKind,
        request: &str,
    ) -> TestResult<GoalId> {
        let outcome = self
            .pg
            .transition_goal_atomic(
                &TransitionGoalAtomicRequest {
                    owner: self.owner,
                    prior_goal_id: prior,
                    transition,
                    authorship: GoalAuthorship::User,
                    request_id: key(request),
                    context: self.context(),
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.permit),
            )
            .await?;
        Ok(outcome.goal_id)
    }

    async fn start_raw(
        &self,
        prior: GoalId,
        request: &str,
    ) -> Result<GoalWriteOutcome, StorageError> {
        self.pg
            .transition_goal_atomic(
                &TransitionGoalAtomicRequest {
                    owner: self.owner,
                    prior_goal_id: prior,
                    transition: GoalTransitionKind::Start,
                    authorship: GoalAuthorship::User,
                    request_id: key(request),
                    context: self.context(),
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.permit),
            )
            .await
    }

    async fn start(&self, prior: GoalId, request: &str) -> TestResult<GoalId> {
        self.transition(prior, GoalTransitionKind::Start, request)
            .await
    }

    async fn release(&self, prior: GoalId, request: &str) -> TestResult<GoalId> {
        self.transition(prior, GoalTransitionKind::Release, request)
            .await
    }

    async fn pause(&self, prior: GoalId, request: &str) -> TestResult<GoalId> {
        self.transition(
            prior,
            GoalTransitionKind::Pause {
                pending: PendingWork::Keep,
                reason: proxiima_core::PauseReason::new("blocked").expect("valid reason"),
            },
            request,
        )
        .await
    }

    async fn modify(&self, prior: GoalId, request: &str) -> TestResult<GoalId> {
        let outcome = self
            .pg
            .modify_goal_atomic(
                &ModifyGoalAtomicRequest {
                    prerequisites: None,
                    motivated_by: None,
                    owner: self.owner,
                    prior_goal_id: prior,
                    replacement: payload(request),
                    authorship: GoalAuthorship::User,
                    request_id: key(request),
                    context: self.context(),
                    evidence: None,
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.permit),
            )
            .await?;
        Ok(outcome.goal_id)
    }

    async fn achieve(
        &self,
        prior: GoalId,
        request: &str,
    ) -> Result<GoalWriteOutcome, StorageError> {
        self.pg
            .achieve_goal_atomic(
                &AchieveGoalAtomicRequest {
                    note: None,
                    owner: self.owner,
                    prior_goal_id: prior,
                    authorship: GoalAuthorship::User,
                    request_id: key(request),
                    context: self.context(),
                    evidence: vec![GoalEvidenceRef::new(self.fact)],
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.permit),
            )
            .await
    }

    async fn abandon(
        &self,
        prior: GoalId,
        request: &str,
    ) -> Result<GoalWriteOutcome, StorageError> {
        self.pg
            .transition_goal_atomic(
                &TransitionGoalAtomicRequest {
                    owner: self.owner,
                    prior_goal_id: prior,
                    transition: GoalTransitionKind::Abandon { note: None },
                    authorship: GoalAuthorship::User,
                    request_id: key(request),
                    context: self.context(),
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.permit),
            )
            .await
    }

    async fn resume_raw(
        &self,
        prior: GoalId,
        request: &str,
    ) -> Result<GoalWriteOutcome, StorageError> {
        self.pg
            .transition_goal_atomic(
                &TransitionGoalAtomicRequest {
                    owner: self.owner,
                    prior_goal_id: prior,
                    transition: GoalTransitionKind::Resume,
                    authorship: GoalAuthorship::User,
                    request_id: key(request),
                    context: self.context(),
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.permit),
            )
            .await
    }

    /// The series' goal-change records: kind, state, revision, prior, pending.
    async fn history(&self, goal: GoalId) -> TestResult<Vec<History>> {
        Ok(sqlx::query_as(
            "SELECT c.change_kind::text, c.state::text, c.revision, c.prior_t, c.pending::text
               FROM proxiima_core.goal_change_v1 c
               JOIN proxiima_core.goal g ON g.t = c.goal_t
              WHERE g.handle = (SELECT handle FROM proxiima_core.goal WHERE t = $1)
              ORDER BY c.revision",
        )
        .bind(goal.into_inner())
        .fetch_all(self.pg.pool_for_tests())
        .await?)
    }

    async fn handle_of(&self, goal: GoalId) -> TestResult<Uuid> {
        Ok(
            sqlx::query_scalar("SELECT handle FROM proxiima_core.goal WHERE t = $1")
                .bind(goal.into_inner())
                .fetch_one(self.pg.pool_for_tests())
                .await?,
        )
    }

    async fn head_of(&self, goal: GoalId) -> TestResult<Uuid> {
        Ok(sqlx::query_scalar(
            "SELECT h.t FROM proxiima_core.goal_head h
               JOIN proxiima_core.goal g ON g.handle = h.handle
              WHERE g.t = $1",
        )
        .bind(goal.into_inner())
        .fetch_one(self.pg.pool_for_tests())
        .await?)
    }

    async fn counts(&self) -> TestResult<Vec<i64>> {
        let row: (i64, i64, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM proxiima_core.goal),
                    (SELECT count(*) FROM proxiima_core.goal_change_v1),
                    (SELECT count(*) FROM proxiima_core.goal_replay_declaration),
                    (SELECT count(*) FROM proxiima_core.memory),
                    (SELECT count(*) FROM proxiima_core.publication_outbox)",
        )
        .fetch_one(self.pg.pool_for_tests())
        .await?;
        Ok(vec![row.0, row.1, row.2, row.3, row.4])
    }

    async fn finish(self, result: TestResult<()>, what: &str) {
        let _ = drop_db(&self.db_name).await;
        result.unwrap_or_else(|e| panic!("{what}: {e}"));
    }
}

fn open_children(result: Result<GoalWriteOutcome, StorageError>, what: &str) -> Vec<GoalId> {
    match result {
        Err(StorageError::GoalChildrenOpen { open }) => open,
        other => panic!("{what}: expected GoalChildrenOpen, got {other:?}"),
    }
}

/// F1: decompose P into A, B; achieving P names both open children.
// `Proxiima.Goals.GoalState.isOpen`.
#[tokio::test]
async fn achieving_a_parent_with_active_children_names_them() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("f1-p", &[]).await?;
        let children = tree.decompose(p, &["f1-a", "f1-b"]).await?;
        let open = open_children(tree.achieve(p, "f1-achieve").await, "F1");
        assert_eq!(open, children);
        Ok(())
    }
    .await;
    tree.finish(result, "F1").await;
}

/// F2: a Paused child is open and is named by its current head t.
// `Proxiima.Goals.GoalState.isOpen`.
#[tokio::test]
async fn a_paused_child_is_open_and_named_by_its_head() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("f2-p", &[]).await?;
        let children = tree.decompose(p, &["f2-a", "f2-b"]).await?;
        let paused = tree.pause(children[0], "f2-a-pause").await?;
        tree.achieve(children[1], "f2-b-achieve").await?;
        let open = open_children(tree.achieve(p, "f2-achieve").await, "F2");
        assert_eq!(open, vec![paused]);
        assert_ne!(paused, children[0], "the head t, not the first t");
        Ok(())
    }
    .await;
    tree.finish(result, "F2").await;
}

/// F3: a parent whose children were all abandoned may still be achieved.
// `Proxiima.Goals.not_achieve_needs_an_achieved_child`.
#[tokio::test]
async fn all_abandoned_children_admit_the_parent() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("f3-p", &[]).await?;
        let children = tree.decompose(p, &["f3-a", "f3-b"]).await?;
        tree.transition(
            children[0],
            GoalTransitionKind::Abandon { note: None },
            "f3-a-abandon",
        )
        .await?;
        tree.transition(
            children[1],
            GoalTransitionKind::Abandon { note: None },
            "f3-b-abandon",
        )
        .await?;
        tree.achieve(p, "f3-achieve").await?;
        Ok(())
    }
    .await;
    tree.finish(result, "F3").await;
}

/// F4: children of an older parent version count after modify, pause and
/// resume.
// `Proxiima.Goals.GoalState.isOpen`.
#[tokio::test]
async fn children_of_an_older_parent_version_count() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p1 = tree.create("f4-p", &[]).await?;
        let children = tree.decompose(p1, &["f4-a"]).await?;
        let p2 = tree.modify(p1, "f4-modify").await?;
        let p3 = tree.pause(p2, "f4-pause").await?;
        let p4 = tree
            .transition(p3, GoalTransitionKind::Resume, "f4-resume")
            .await?;
        let open = open_children(tree.achieve(p4, "f4-achieve").await, "F4");
        assert_eq!(open, children);
        Ok(())
    }
    .await;
    tree.finish(result, "F4").await;
}

/// F5: a refusal writes nothing.
// `Proxiima.Goals.GoalState.isOpen`.
#[tokio::test]
async fn a_refused_achieve_writes_nothing() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("f5-p", &[]).await?;
        tree.decompose(p, &["f5-a"]).await?;
        let before = tree.counts().await?;
        let head = tree.head_of(p).await?;
        open_children(tree.achieve(p, "f5-achieve").await, "F5");
        assert_eq!(
            tree.counts().await?,
            before,
            "goal, change, declaration, memory, outbox"
        );
        assert_eq!(tree.head_of(p).await?, head, "parent head unchanged");
        Ok(())
    }
    .await;
    tree.finish(result, "F5").await;
}

/// F7: the edge is fixed for the life of a series, and a goal is not its
/// own parent.
// `Proxiima.Goals.parentRevision`.
#[tokio::test]
async fn the_parent_edge_is_fixed_and_never_self() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("f7-p", &[]).await?;
        let children = tree.decompose(p, &["f7-a"]).await?;
        for (parent, label) in [(None, "NULL"), (Some(Uuid::now_v7()), "another handle")] {
            // Raw INSERT on purpose: a Goal row with a parent the write path never produces, which a constraint must refuse
            let err = sqlx::query(
                "INSERT INTO proxiima_core.goal
                    (handle, t, owner_id, title, state, request_id, close_fact_t,
                     assignment_t, dependency_t, evidence_t, write_act_t, text, \"by\", via,
                     parent_handle)
                 SELECT handle, $2, owner_id, title, state, $3, close_fact_t,
                        assignment_t, dependency_t, evidence_t, write_act_t, text, \"by\", via,
                        $4
                   FROM proxiima_core.goal WHERE t = $1",
            )
            .bind(children[0].into_inner())
            .bind(Uuid::now_v7())
            .bind(format!("f7-raw-{label}"))
            .bind(parent)
            .execute(tree.pg.pool_for_tests())
            .await
            .expect_err(label);
            let db = err.as_database_error().ok_or("database error")?;
            assert_eq!(db.code().as_deref(), Some("PX001"), "{label}: {db}");
            assert_eq!(
                db.constraint(),
                Some("series_identity_fixed"),
                "{label}: {db}"
            );
        }
        // A fresh series naming itself as parent.
        let fresh = Uuid::now_v7();
        let mut self_parent = tree.pg.pool_for_tests().begin().await?;
        // Raw INSERT on purpose: a Goal row with a parent the write path never produces, which a constraint must refuse
        sqlx::query(
            "INSERT INTO proxiima_core.goal_head(handle,t,owner_id,schema_id)
             SELECT $2,$2,owner_id,schema_id FROM proxiima_core.goal WHERE t=$1",
        )
        .bind(p.into_inner())
        .bind(fresh)
        .execute(&mut *self_parent)
        .await?;
        // Raw INSERT on purpose: a Goal row with a parent the write path never produces, which a constraint must refuse
        let err = sqlx::query(
            "INSERT INTO proxiima_core.goal
                (handle, t, owner_id, title, state, request_id, close_fact_t,
                 assignment_t, dependency_t, evidence_t, write_act_t, text, \"by\", via,
                 parent_handle)
             SELECT $2, $2, owner_id, title, state, 'f7-raw-self', close_fact_t,
                    assignment_t, '{}', evidence_t, write_act_t, text, \"by\", via, $2
               FROM proxiima_core.goal WHERE t = $1",
        )
        .bind(p.into_inner())
        .bind(fresh)
        .execute(&mut *self_parent)
        .await
        .expect_err("self parent");
        let db = err.as_database_error().ok_or("database error")?;
        assert_eq!(db.constraint(), Some("goal_parent_not_self_chk"), "{db}");
        self_parent.rollback().await?;
        Ok(())
    }
    .await;
    tree.finish(result, "F7").await;
}

/// F8: decompose sets parent_handle to the parent's series handle on every
/// child, and each later child version carries it.
// `Proxiima.Goals.parentRevision`.
#[tokio::test]
async fn decompose_sets_the_parent_edge_and_versions_carry_it() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("f8-p", &[]).await?;
        let parent_handle = tree.handle_of(p).await?;
        let children = tree.decompose(p, &["f8-a", "f8-b"]).await?;
        let paused = tree.pause(children[0], "f8-a-pause").await?;
        let resumed = tree
            .transition(paused, GoalTransitionKind::Resume, "f8-a-resume")
            .await?;
        let abandoned = tree
            .transition(
                resumed,
                GoalTransitionKind::Abandon { note: None },
                "f8-a-abandon",
            )
            .await?;
        let p_edge: Option<Uuid> =
            sqlx::query_scalar("SELECT parent_handle FROM proxiima_core.goal WHERE t = $1")
                .bind(p.into_inner())
                .fetch_one(tree.pg.pool_for_tests())
                .await?;
        assert_eq!(p_edge, None, "a root has no parent");
        for (label, goal) in [
            ("a", children[0]),
            ("b", children[1]),
            ("a paused", paused),
            ("a resumed", resumed),
            ("a abandoned", abandoned),
        ] {
            let edge: Option<Uuid> =
                sqlx::query_scalar("SELECT parent_handle FROM proxiima_core.goal WHERE t = $1")
                    .bind(goal.into_inner())
                    .fetch_one(tree.pg.pool_for_tests())
                    .await?;
            assert_eq!(edge, Some(parent_handle), "{label}");
        }
        Ok(())
    }
    .await;
    tree.finish(result, "F8").await;
}

/// A goal's link rows name the series decomposed from it by `parent_handle`,
/// once per series however many versions it has. A goal that only depends on
/// it is not its child. A session that shows the goal's owner nothing sees no
/// rows.
#[tokio::test]
async fn goal_link_rows_name_decomposed_children_not_dependents() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let parent = tree.create("links-p", &[]).await?;
        let parent_handle = tree.handle_of(parent).await?;
        let children = tree.decompose(parent, &["links-a", "links-b"]).await?;
        tree.modify(children[0], "links-a-modified").await?;
        let dependent = tree.create("links-dependent", &[parent]).await?;
        let dependent_handle = tree.handle_of(dependent).await?;
        let scope = owner_scope_for_tests(&[tree.owner]);
        let rows = tree.pg.goal_link_rows(Some(&scope), parent_handle).await?;
        let mut expected = vec![
            tree.handle_of(children[0]).await?,
            tree.handle_of(children[1]).await?,
        ];
        expected.sort_unstable();
        assert_eq!(rows.children, expected, "the decomposed series, once each");
        assert!(
            !rows.children.contains(&dependent_handle),
            "a goal that only depends on the parent is not its child"
        );
        assert!(rows.work.is_empty(), "nothing is bound");
        let none = tree
            .pg
            .goal_link_rows(Some(&scope), dependent_handle)
            .await?;
        assert!(none.children.is_empty(), "the dependent decomposed nothing");

        let stranger = owner_scope_for_tests(&[OwnerId::from(UserId::new(Uuid::now_v7()))]);
        let hidden = tree
            .pg
            .goal_link_rows(Some(&stranger), parent_handle)
            .await?;
        assert!(
            hidden.children.is_empty(),
            "another owner's session sees no children"
        );
        Ok(())
    }
    .await;
    tree.finish(result, "goal link rows").await;
}

/// G1-G3: no children, all Achieved, Achieved plus Abandoned: Ok.
// `Proxiima.Goals.GoalState.isOpen`.
#[tokio::test]
async fn closed_children_or_none_admit_the_parent() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let lone = tree.create("g1-p", &[]).await?;
        tree.achieve(lone, "g1-achieve").await?;

        let p = tree.create("g2-p", &[]).await?;
        let children = tree.decompose(p, &["g2-a", "g2-b"]).await?;
        tree.achieve(children[0], "g2-a-achieve").await?;
        tree.achieve(children[1], "g2-b-achieve").await?;
        tree.achieve(p, "g2-achieve").await?;

        let p = tree.create("g3-p", &[]).await?;
        let children = tree.decompose(p, &["g3-a", "g3-b"]).await?;
        tree.achieve(children[0], "g3-a-achieve").await?;
        tree.transition(
            children[1],
            GoalTransitionKind::Abandon { note: None },
            "g3-b-abandon",
        )
        .await?;
        tree.achieve(p, "g3-achieve").await?;
        Ok(())
    }
    .await;
    tree.finish(result, "G1-G3").await;
}

/// G4: a plain topology dependency is not a child.
// `Proxiima.Goals.GoalState.isOpen`.
#[tokio::test]
async fn a_plain_dependency_is_not_a_child() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let x = tree.create("g4-x", &[]).await?;
        let y = tree.create("g4-y", &[x]).await?;
        let y_dependencies: Vec<Uuid> =
            sqlx::query_scalar("SELECT dependency_t FROM proxiima_core.goal WHERE t = $1")
                .bind(y.into_inner())
                .fetch_one(tree.pg.pool_for_tests())
                .await?;
        assert_eq!(y_dependencies, vec![x.into_inner()], "Y depends on X");
        tree.achieve(x, "g4-achieve").await?;
        Ok(())
    }
    .await;
    tree.finish(result, "G4").await;
}

/// G5: a successful achieve of a parent replays, writing nothing new.
// `Proxiima.Goals.requestReplay`.
#[tokio::test]
async fn an_achieved_parent_replays() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("g5-p", &[]).await?;
        let children = tree.decompose(p, &["g5-a"]).await?;
        tree.achieve(children[0], "g5-a-achieve").await?;
        let first = tree.achieve(p, "g5-achieve").await?;
        let before = tree.counts().await?;
        let replay = tree.achieve(p, "g5-achieve").await?;
        assert!(replay.idempotent_replay, "{replay:?}");
        assert_eq!(replay.goal_id, first.goal_id);
        assert_eq!(tree.counts().await?, before, "a replay writes nothing");
        Ok(())
    }
    .await;
    tree.finish(result, "G5").await;
}

/// Sessions of this test database waiting on an advisory lock. A real lock
/// signal: the race tests wait on it instead of sleeping.
async fn lock_waiters(pool: &sqlx::PgPool) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(DISTINCT pid)
           FROM pg_locks
          WHERE locktype = 'advisory' AND NOT granted
            AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
    )
    .fetch_one(pool)
    .await?)
}

/// Yield until at least `n` sessions wait on an advisory lock, under one deadline.
async fn await_lock_waiters(pool: &sqlx::PgPool, n: i64, what: &str) -> TestResult<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while lock_waiters(pool).await? < n {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{what}: {n} lock waiter(s) never appeared"
        );
        tokio::task::yield_now().await;
    }
    Ok(())
}

/// Hold the lifecycle lock on `t`, the same advisory key every goal write
/// takes on its targets.
async fn hold_lifecycle_lock(
    pool: &sqlx::PgPool,
    t: Uuid,
) -> TestResult<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT proxiima_core.lock_pin_targets(ARRAY[$1])")
        .bind(t)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// No closed (Achieved or Abandoned) parent head has an Active, `InProgress`,
/// or Paused child head: by induction, the depth-independent form of the rule.
async fn assert_tree_invariant(pool: &sqlx::PgPool, what: &str) -> TestResult<()> {
    let broken: i64 = sqlx::query_scalar(
        "SELECT count(*)
           FROM proxiima_core.goal p
           JOIN proxiima_core.goal_head ph ON ph.handle = p.handle AND ph.t = p.t
           JOIN proxiima_core.goal c ON c.parent_handle = p.handle
           JOIN proxiima_core.goal_head ch ON ch.handle = c.handle AND ch.t = c.t
          WHERE p.state IN ('Achieved', 'Abandoned') AND c.state IN ('Active', 'InProgress', 'Paused')",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(broken, 0, "{what}: a closed parent has an open child");
    Ok(())
}

/// F6: decompose and achieve race on one parent; decompose takes the parent
/// lock first. Achieve has already read the parent when it queues, so only a
/// check after its lock sees the child: it is refused, naming the child.
#[tokio::test]
async fn a_racing_decompose_first_refuses_the_achieve() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("f6-p", &[]).await?;
        let pool = tree.pg.pool_for_tests();
        let blocker = hold_lifecycle_lock(pool, p.into_inner()).await?;
        let (decomposed, achieved, released) = tokio::join!(
            tree.decompose(p, &["f6-a"]),
            async {
                await_lock_waiters(pool, 1, "F6 decompose queued").await?;
                Ok::<_, Box<dyn std::error::Error>>(tree.achieve(p, "f6-achieve").await)
            },
            async {
                await_lock_waiters(pool, 2, "F6 achieve queued").await?;
                blocker.commit().await?;
                Ok::<_, Box<dyn std::error::Error>>(())
            },
        );
        released?;
        let children = decomposed?;
        let open = open_children(achieved?, "F6");
        assert_eq!(open, children);
        assert_eq!(
            tree.head_of(p).await?,
            p.into_inner(),
            "parent not achieved"
        );
        assert_tree_invariant(pool, "F6").await?;
        Ok(())
    }
    .await;
    tree.finish(result, "F6").await;
}

/// G6: achieve takes the parent lock first. The queued decompose then finds
/// the parent head moved and terminal, and adds no child.
#[tokio::test]
async fn a_racing_achieve_first_refuses_the_decompose() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("g6-p", &[]).await?;
        let pool = tree.pg.pool_for_tests();
        let blocker = hold_lifecycle_lock(pool, p.into_inner()).await?;
        let (achieved, decomposed, released) = tokio::join!(
            tree.achieve(p, "g6-achieve"),
            async {
                await_lock_waiters(pool, 1, "G6 achieve queued").await?;
                Ok::<_, Box<dyn std::error::Error>>(tree.decompose(p, &["g6-a"]).await)
            },
            async {
                await_lock_waiters(pool, 2, "G6 decompose queued").await?;
                blocker.commit().await?;
                Ok::<_, Box<dyn std::error::Error>>(())
            },
        );
        released?;
        achieved?;
        let err = decomposed?.expect_err("decompose after achieve is refused");
        let err = err
            .downcast::<StorageError>()
            .map_err(|e| format!("G6: not a StorageError: {e}"))?;
        assert!(
            matches!(
                *err,
                StorageError::Conflict(_) | StorageError::ConstraintViolation(_)
            ),
            "G6: {err:?}"
        );
        let children: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.goal WHERE parent_handle IS NOT NULL",
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(children, 0, "no child row");
        assert_tree_invariant(pool, "G6").await?;
        Ok(())
    }
    .await;
    tree.finish(result, "G6").await;
}

// ============================================================
// An open goal never sits under a closed one: abandon (refs #514)
// ============================================================

/// The open children a refusal names, as an error rather than a panic so a
/// red run still drops its database.
fn refused_open(
    result: Result<GoalWriteOutcome, StorageError>,
    what: &str,
) -> TestResult<Vec<GoalId>> {
    match result {
        Err(StorageError::GoalChildrenOpen { open }) => Ok(open),
        other => Err(format!("{what}: expected GoalChildrenOpen, got {other:?}").into()),
    }
}

/// Closed heads with an open descendant at any depth (test-only recursive
/// walk; product code checks one level, post-lock).
async fn open_below_closed(pool: &sqlx::PgPool) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "WITH RECURSIVE heads AS (
             SELECT g.handle, g.state, g.parent_handle
               FROM proxiima_core.goal g
               JOIN proxiima_core.goal_head h ON h.handle = g.handle AND h.t = g.t
         ), below(ancestor, descendant) AS (
             SELECT parent_handle, handle FROM heads WHERE parent_handle IS NOT NULL
             UNION
             SELECT b.ancestor, c.handle FROM below b JOIN heads c ON c.parent_handle = b.descendant
         )
         SELECT count(*)
           FROM below b
           JOIN heads a ON a.handle = b.ancestor
           JOIN heads d ON d.handle = b.descendant
          WHERE a.state IN ('Achieved', 'Abandoned') AND d.state IN ('Active', 'InProgress', 'Paused')",
    )
    .fetch_one(pool)
    .await?)
}

/// T1: decompose P into A, B; abandoning P names both open children.
#[tokio::test]
async fn abandoning_a_parent_with_active_children_names_them() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("t1-p", &[]).await?;
        let children = tree.decompose(p, &["t1-a", "t1-b"]).await?;
        let open = refused_open(tree.abandon(p, "t1-abandon").await, "T1")?;
        assert_eq!(open, children);
        Ok(())
    }
    .await;
    tree.finish(result, "T1").await;
}

/// T2: a Paused child blocks abandon and is named by its head t.
#[tokio::test]
async fn a_paused_child_blocks_abandon_by_its_head() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("t2-p", &[]).await?;
        let children = tree.decompose(p, &["t2-a"]).await?;
        let paused = tree.pause(children[0], "t2-a-pause").await?;
        let open = refused_open(tree.abandon(p, "t2-abandon").await, "T2")?;
        assert_eq!(open, vec![paused]);
        Ok(())
    }
    .await;
    tree.finish(result, "T2").await;
}

/// T3, hole (a): an Abandoned child cannot keep an open grandchild, and the
/// parent closes only bottom-up.
#[tokio::test]
async fn an_abandoned_child_keeps_no_open_grandchild() {
    let tree = Tree::new().await.expect("fixture");
    let pool = tree.pg.pool_for_tests();
    let result = async {
        let p = tree.create("t3-p", &[]).await?;
        let a = tree.decompose(p, &["t3-a"]).await?[0];
        let a1 = tree.decompose(a, &["t3-a1"]).await?[0];
        let open = refused_open(tree.abandon(a, "t3-a-abandon-early").await, "T3")?;
        assert_eq!(open, vec![a1]);
        assert_eq!(tree.head_of(a).await?, a.into_inner(), "A unchanged");
        assert_tree_invariant(pool, "T3 refused").await?;
        tree.achieve(a1, "t3-a1-achieve").await?;
        tree.abandon(a, "t3-a-abandon").await?;
        assert_tree_invariant(pool, "T3 A abandoned").await?;
        tree.achieve(p, "t3-p-achieve").await?;
        assert_tree_invariant(pool, "T3 done").await?;
        assert_eq!(open_below_closed(pool).await?, 0, "T3 any depth");
        Ok(())
    }
    .await;
    tree.finish(result, "T3").await;
}

/// T4: children of an older parent version block abandon.
#[tokio::test]
async fn children_of_an_older_parent_version_block_abandon() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p1 = tree.create("t4-p", &[]).await?;
        let children = tree.decompose(p1, &["t4-a"]).await?;
        let p2 = tree.modify(p1, "t4-modify").await?;
        let p3 = tree.pause(p2, "t4-pause").await?;
        let p4 = tree
            .transition(p3, GoalTransitionKind::Resume, "t4-resume")
            .await?;
        let open = refused_open(tree.abandon(p4, "t4-abandon").await, "T4")?;
        assert_eq!(open, children);
        Ok(())
    }
    .await;
    tree.finish(result, "T4").await;
}

/// T5: a refused abandon writes nothing.
#[tokio::test]
async fn a_refused_abandon_writes_nothing() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("t5-p", &[]).await?;
        tree.decompose(p, &["t5-a"]).await?;
        let before = tree.counts().await?;
        let head = tree.head_of(p).await?;
        refused_open(tree.abandon(p, "t5-abandon").await, "T5")?;
        assert_eq!(
            tree.counts().await?,
            before,
            "goal, change, declaration, memory, outbox"
        );
        assert_eq!(tree.head_of(p).await?, head, "parent head unchanged");
        Ok(())
    }
    .await;
    tree.finish(result, "T5").await;
}

/// T6: decompose and abandon race on one parent; decompose takes the parent
/// lock first. Only a check after abandon's lock sees the child.
#[tokio::test]
async fn a_racing_decompose_first_refuses_the_abandon() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("t6-p", &[]).await?;
        let pool = tree.pg.pool_for_tests();
        let blocker = hold_lifecycle_lock(pool, p.into_inner()).await?;
        let (decomposed, abandoned, released) = tokio::join!(
            tree.decompose(p, &["t6-a"]),
            async {
                await_lock_waiters(pool, 1, "T6 decompose queued").await?;
                Ok::<_, Box<dyn std::error::Error>>(tree.abandon(p, "t6-abandon").await)
            },
            async {
                await_lock_waiters(pool, 2, "T6 abandon queued").await?;
                blocker.commit().await?;
                Ok::<_, Box<dyn std::error::Error>>(())
            },
        );
        released?;
        let children = decomposed?;
        let open = refused_open(abandoned?, "T6")?;
        assert_eq!(open, children);
        assert_eq!(
            tree.head_of(p).await?,
            p.into_inner(),
            "parent not abandoned"
        );
        assert_tree_invariant(pool, "T6").await?;
        Ok(())
    }
    .await;
    tree.finish(result, "T6").await;
}

/// T8: depth 3 by the one-level rule alone: every close above an open level
/// is refused, and the tree closes bottom-up.
#[tokio::test]
async fn a_three_level_tree_closes_only_bottom_up() {
    let tree = Tree::new().await.expect("fixture");
    let pool = tree.pg.pool_for_tests();
    let result = async {
        let p = tree.create("t8-p", &[]).await?;
        let a = tree.decompose(p, &["t8-a"]).await?[0];
        let a1 = tree.decompose(a, &["t8-a1"]).await?[0];
        let a1x = tree.decompose(a1, &["t8-a1x"]).await?[0];
        let levels = [(p, a, "p"), (a, a1, "a"), (a1, a1x, "a1")];
        for (goal, child, label) in levels {
            let open = refused_open(
                tree.abandon(goal, &format!("t8-{label}-abandon-0")).await,
                label,
            )?;
            assert_eq!(open, vec![child], "abandon {label}");
            let open = refused_open(
                tree.achieve(goal, &format!("t8-{label}-achieve-0")).await,
                label,
            )?;
            assert_eq!(open, vec![child], "achieve {label}");
        }
        tree.achieve(a1x, "t8-a1x-achieve").await?;
        // A and P still sit above an open level.
        refused_open(tree.abandon(a, "t8-a-abandon-1").await, "a after a1x")?;
        refused_open(tree.abandon(p, "t8-p-abandon-1").await, "p after a1x")?;
        tree.achieve(a1, "t8-a1-achieve").await?;
        refused_open(tree.abandon(p, "t8-p-abandon-2").await, "p after a1")?;
        tree.abandon(a, "t8-a-abandon").await?;
        tree.abandon(p, "t8-p-abandon").await?;
        assert_tree_invariant(pool, "T8").await?;
        assert_eq!(open_below_closed(pool).await?, 0, "T8 any depth");
        Ok(())
    }
    .await;
    tree.finish(result, "T8").await;
}

/// G1/G2: abandon a goal without children, with all children closed (mixed),
/// and with all children Abandoned.
#[tokio::test]
async fn closed_children_or_none_admit_the_abandon() {
    let tree = Tree::new().await.expect("fixture");
    let pool = tree.pg.pool_for_tests();
    let result = async {
        let lone = tree.create("ag1-p", &[]).await?;
        tree.abandon(lone, "ag1-abandon").await?;

        let p = tree.create("ag2-p", &[]).await?;
        let children = tree.decompose(p, &["ag2-a", "ag2-b"]).await?;
        tree.achieve(children[0], "ag2-a-achieve").await?;
        tree.abandon(children[1], "ag2-b-abandon").await?;
        tree.abandon(p, "ag2-abandon").await?;

        let p = tree.create("ag2b-p", &[]).await?;
        let children = tree.decompose(p, &["ag2b-a", "ag2b-b"]).await?;
        tree.abandon(children[0], "ag2b-a-abandon").await?;
        tree.abandon(children[1], "ag2b-b-abandon").await?;
        tree.abandon(p, "ag2b-abandon").await?;
        assert_tree_invariant(pool, "G1/G2").await?;
        Ok(())
    }
    .await;
    tree.finish(result, "G1/G2 abandon").await;
}

/// G3: pausing a parent over Active children is allowed, and so is resume.
#[tokio::test]
async fn pause_and_resume_ignore_open_children() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("ag3-p", &[]).await?;
        tree.decompose(p, &["ag3-a"]).await?;
        let paused = tree.pause(p, "ag3-pause").await?;
        tree.transition(paused, GoalTransitionKind::Resume, "ag3-resume")
            .await?;
        Ok(())
    }
    .await;
    tree.finish(result, "G3 pause").await;
}

/// G4: a plain dependency is not a child: abandoning X under an Active
/// dependent Y is allowed.
#[tokio::test]
async fn a_plain_dependent_does_not_block_abandon() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let x = tree.create("ag4-x", &[]).await?;
        tree.create("ag4-y", &[x]).await?;
        tree.abandon(x, "ag4-abandon").await?;
        Ok(())
    }
    .await;
    tree.finish(result, "G4 abandon").await;
}

/// G5: a successful abandon replays, writing nothing new.
#[tokio::test]
async fn an_abandoned_parent_replays() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("ag5-p", &[]).await?;
        let children = tree.decompose(p, &["ag5-a"]).await?;
        tree.abandon(children[0], "ag5-a-abandon").await?;
        let first = tree.abandon(p, "ag5-abandon").await?;
        let before = tree.counts().await?;
        let replay = tree.abandon(p, "ag5-abandon").await?;
        assert!(replay.idempotent_replay, "{replay:?}");
        assert_eq!(replay.goal_id, first.goal_id);
        assert_eq!(tree.counts().await?, before, "a replay writes nothing");
        Ok(())
    }
    .await;
    tree.finish(result, "G5 abandon").await;
}

/// G6: abandon takes the parent lock first; the queued decompose finds the
/// parent terminal and adds no child.
#[tokio::test]
async fn a_racing_abandon_first_refuses_the_decompose() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("ag6-p", &[]).await?;
        let pool = tree.pg.pool_for_tests();
        let blocker = hold_lifecycle_lock(pool, p.into_inner()).await?;
        let (abandoned, decomposed, released) = tokio::join!(
            tree.abandon(p, "ag6-abandon"),
            async {
                await_lock_waiters(pool, 1, "G6 abandon queued").await?;
                Ok::<_, Box<dyn std::error::Error>>(tree.decompose(p, &["ag6-a"]).await)
            },
            async {
                await_lock_waiters(pool, 2, "G6 decompose queued").await?;
                blocker.commit().await?;
                Ok::<_, Box<dyn std::error::Error>>(())
            },
        );
        released?;
        abandoned?;
        let Err(err) = decomposed? else {
            return Err("G6: decompose after abandon must be refused".into());
        };
        let err = err
            .downcast::<StorageError>()
            .map_err(|e| format!("G6: not a StorageError: {e}"))?;
        assert!(
            matches!(
                *err,
                StorageError::Conflict(_) | StorageError::ConstraintViolation(_)
            ),
            "G6: {err:?}"
        );
        let children: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.goal WHERE parent_handle IS NOT NULL",
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(children, 0, "no child row");
        assert_tree_invariant(pool, "G6 abandon").await?;
        Ok(())
    }
    .await;
    tree.finish(result, "G6 abandon").await;
}

// ============================================================
// Abandon from Paused (refs #515)
// ============================================================

/// The exact invalid-transition refusal, as an error rather than a panic.
fn refused_transition(
    result: Result<GoalWriteOutcome, StorageError>,
    expected: &str,
    what: &str,
) -> TestResult<()> {
    match result {
        Err(StorageError::ConstraintViolation(m)) if m == expected => Ok(()),
        other => {
            Err(format!("{what}: expected ConstraintViolation({expected:?}), got {other:?}").into())
        }
    }
}

fn delta(after: &[i64], before: &[i64]) -> Vec<i64> {
    after.iter().zip(before).map(|(a, b)| a - b).collect()
}

/// P1: a Paused goal abandons in one write, with the same footprint as an
/// Active abandon.
#[tokio::test]
async fn a_paused_goal_abandons_in_one_write() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let active = tree.create("p1-active", &[]).await?;
        let before = tree.counts().await?;
        tree.abandon(active, "p1-active-abandon").await?;
        let active_delta = delta(&tree.counts().await?, &before);

        let g = tree.create("p1-g", &[]).await?;
        let paused = tree.pause(g, "p1-pause").await?;
        let before = tree.counts().await?;
        let out = tree.abandon(paused, "p1-abandon").await?;
        let paused_delta = delta(&tree.counts().await?, &before);
        assert_eq!(
            tree.head_of(g).await?,
            out.goal_id.into_inner(),
            "the abandon is the head"
        );
        assert_eq!(
            paused_delta, active_delta,
            "goal, change, declaration, memory, outbox: same footprint as an Active abandon"
        );
        assert_eq!(paused_delta[0], 1, "one goal row");
        assert_eq!(paused_delta[2], 1, "one replay declaration");
        assert_eq!(paused_delta[4], 0, "no outbox row");
        let (state, close): (String, Option<Uuid>) =
            sqlx::query_as("SELECT state::text, close_fact_t FROM proxiima_core.goal WHERE t = $1")
                .bind(out.goal_id.into_inner())
                .fetch_one(tree.pg.pool_for_tests())
                .await?;
        assert_eq!(state, "Abandoned");
        assert!(close.is_some(), "a terminal row carries its close fact");
        eprintln!("P1 delta (goal, change, declaration, memory, outbox): {paused_delta:?}");
        Ok(())
    }
    .await;
    tree.finish(result, "P1").await;
}

/// P2: no Active version between the pause and the abandon.
#[tokio::test]
async fn a_paused_abandon_has_no_active_version_between() {
    let tree = Tree::new_listenable().await.expect("fixture");
    let result = async {
        let g = tree.create("p2-g", &[]).await?;
        let paused = tree.pause(g, "p2-pause").await?;
        tree.abandon(paused, "p2-abandon").await?;
        let s = |v: &str| v.to_owned();
        assert_eq!(
            tree.history(g).await?,
            vec![
                (s("set"), s("Active"), 1, None, None),
                (
                    s("pause"),
                    s("Paused"),
                    2,
                    Some(g.into_inner()),
                    Some(s("keep"))
                ),
                (
                    s("abandon"),
                    s("Abandoned"),
                    3,
                    Some(paused.into_inner()),
                    None
                ),
            ]
        );
        Ok(())
    }
    .await;
    tree.finish(result, "P2").await;
}

/// P3: a closed goal refuses abandon and a paused one start. The refusal names
/// the way on and writes nothing.
#[tokio::test]
async fn a_refused_change_names_the_way_on() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let x = tree.create("p3-x", &[]).await?;
        let x = tree.abandon(x, "p3-x-abandon").await?.goal_id;
        let y = tree.create("p3-y", &[]).await?;
        let y = tree.achieve(y, "p3-y-achieve").await?.goal_id;
        let z = tree.create("p3-z", &[]).await?;
        let z = tree.pause(z, "p3-z-pause").await?;
        let before = tree.counts().await?;
        refused_transition(
            tree.abandon(x, "p3-x-again").await,
            "invalid goal transition: Abandoned -> Abandoned; the Goal is there already",
            "P3 abandoned",
        )?;
        refused_transition(
            tree.abandon(y, "p3-y-abandon").await,
            "invalid goal transition: Achieved -> Abandoned; the Goal has ended, `set` a new one",
            "P3 achieved",
        )?;
        refused_transition(
            tree.start_raw(z, "p3-z-start").await,
            "invalid goal transition: Paused -> InProgress; `resume` the Goal first",
            "P3 paused",
        )?;
        assert_eq!(tree.counts().await?, before, "refusals write nothing");
        Ok(())
    }
    .await;
    tree.finish(result, "P3").await;
}

/// P4: a Paused abandon replays, and abandoning its result again is refused.
#[tokio::test]
async fn a_paused_abandon_replays_and_then_refuses() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let g = tree.create("p4-g", &[]).await?;
        let paused = tree.pause(g, "p4-pause").await?;
        let first = tree.abandon(paused, "p4-abandon").await?;
        let before = tree.counts().await?;
        let replay = tree.abandon(paused, "p4-abandon").await?;
        assert!(replay.idempotent_replay, "{replay:?}");
        assert_eq!(replay.goal_id, first.goal_id);
        assert_eq!(tree.counts().await?, before, "a replay writes nothing");
        refused_transition(
            tree.abandon(first.goal_id, "p4-again").await,
            "invalid goal transition: Abandoned -> Abandoned; the Goal is there already",
            "P4",
        )?;
        Ok(())
    }
    .await;
    tree.finish(result, "P4").await;
}

/// P5: a Paused parent with an open child is still refused; children close
/// first, a Paused child in one write too.
#[tokio::test]
async fn a_paused_parent_with_an_open_child_is_refused() {
    let tree = Tree::new().await.expect("fixture");
    let pool = tree.pg.pool_for_tests();
    let result = async {
        let p = tree.create("p5-p", &[]).await?;
        let children = tree.decompose(p, &["p5-a", "p5-b"]).await?;
        let (a, b) = (children[0], children[1]);
        let b_paused = tree.pause(b, "p5-b-pause").await?;
        let p_paused = tree.pause(p, "p5-p-pause").await?;
        let before = tree.counts().await?;
        let mut open = refused_open(tree.abandon(p_paused, "p5-p-abandon-early").await, "P5")?;
        let mut wanted = vec![a, b_paused];
        open.sort();
        wanted.sort();
        assert_eq!(open, wanted, "the open child heads");
        assert_eq!(tree.counts().await?, before, "a refusal writes nothing");
        assert_tree_invariant(pool, "P5 refused").await?;
        tree.abandon(a, "p5-a-abandon").await?;
        tree.abandon(b_paused, "p5-b-abandon").await?;
        let out = tree.abandon(p_paused, "p5-p-abandon").await?;
        assert_eq!(tree.head_of(p).await?, out.goal_id.into_inner());
        assert_tree_invariant(pool, "P5 done").await?;
        Ok(())
    }
    .await;
    tree.finish(result, "P5").await;
}

/// P6: a Paused chain closes only bottom-up.
#[tokio::test]
async fn a_paused_chain_closes_only_bottom_up() {
    let tree = Tree::new().await.expect("fixture");
    let pool = tree.pg.pool_for_tests();
    let result = async {
        let p = tree.create("p6-p", &[]).await?;
        let a = tree.decompose(p, &["p6-a"]).await?[0];
        let a1 = tree.decompose(a, &["p6-a1"]).await?[0];
        let p_paused = tree.pause(p, "p6-p-pause").await?;
        let a_paused = tree.pause(a, "p6-a-pause").await?;
        assert_tree_invariant(pool, "P6 paused").await?;
        let open = refused_open(tree.abandon(p_paused, "p6-p-abandon-early").await, "P6 p")?;
        assert_eq!(open, vec![a_paused], "P names A's head");
        assert_tree_invariant(pool, "P6 p refused").await?;
        let open = refused_open(tree.abandon(a_paused, "p6-a-abandon-early").await, "P6 a")?;
        assert_eq!(open, vec![a1], "A names A1");
        assert_tree_invariant(pool, "P6 a refused").await?;
        tree.abandon(a1, "p6-a1-abandon").await?;
        assert_tree_invariant(pool, "P6 a1").await?;
        tree.abandon(a_paused, "p6-a-abandon").await?;
        assert_tree_invariant(pool, "P6 a").await?;
        tree.abandon(p_paused, "p6-p-abandon").await?;
        assert_tree_invariant(pool, "P6 p").await?;
        Ok(())
    }
    .await;
    tree.finish(result, "P6").await;
}

async fn head_state(tree: &Tree, goal: GoalId) -> TestResult<String> {
    Ok(sqlx::query_scalar(
        "SELECT g.state::text FROM proxiima_core.goal_head h
           JOIN proxiima_core.goal g ON g.t = h.t
          WHERE h.handle = (SELECT handle FROM proxiima_core.goal WHERE t = $1)",
    )
    .bind(goal.into_inner())
    .fetch_one(tree.pg.pool_for_tests())
    .await?)
}

/// P7a: abandon takes the Paused head's lock first; the queued resume loses.
#[tokio::test]
async fn a_racing_abandon_first_refuses_the_resume() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let g = tree.create("p7a-g", &[]).await?;
        let paused = tree.pause(g, "p7a-pause").await?;
        let pool = tree.pg.pool_for_tests();
        let before = tree.counts().await?;
        let blocker = hold_lifecycle_lock(pool, paused.into_inner()).await?;
        let (abandoned, resumed, released) = tokio::join!(
            tree.abandon(paused, "p7a-abandon"),
            async {
                await_lock_waiters(pool, 1, "P7a abandon queued").await?;
                Ok::<_, Box<dyn std::error::Error>>(tree.resume_raw(paused, "p7a-resume").await)
            },
            async {
                await_lock_waiters(pool, 2, "P7a resume queued").await?;
                blocker.commit().await?;
                Ok::<_, Box<dyn std::error::Error>>(())
            },
        );
        released?;
        abandoned?;
        let err = match resumed? {
            Ok(out) => return Err(format!("P7a: the queued resume must lose, got {out:?}").into()),
            Err(err) => err,
        };
        eprintln!("P7a loser: {err:?}");
        assert!(matches!(err, StorageError::Conflict(_)), "P7a: {err:?}");
        assert_eq!(head_state(&tree, g).await?, "Abandoned");
        assert_eq!(
            tree.counts().await?[0] - before[0],
            1,
            "exactly one new goal row"
        );
        Ok(())
    }
    .await;
    tree.finish(result, "P7a").await;
}

/// P7b: resume takes the Paused head's lock first; the queued abandon loses.
#[tokio::test]
async fn a_racing_resume_first_refuses_the_abandon() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let g = tree.create("p7b-g", &[]).await?;
        let paused = tree.pause(g, "p7b-pause").await?;
        let pool = tree.pg.pool_for_tests();
        let before = tree.counts().await?;
        let blocker = hold_lifecycle_lock(pool, paused.into_inner()).await?;
        let (resumed, abandoned, released) = tokio::join!(
            tree.resume_raw(paused, "p7b-resume"),
            async {
                await_lock_waiters(pool, 1, "P7b resume queued").await?;
                Ok::<_, Box<dyn std::error::Error>>(tree.abandon(paused, "p7b-abandon").await)
            },
            async {
                await_lock_waiters(pool, 2, "P7b abandon queued").await?;
                blocker.commit().await?;
                Ok::<_, Box<dyn std::error::Error>>(())
            },
        );
        released?;
        resumed?;
        let err = match abandoned? {
            Ok(out) => return Err(format!("P7b: the queued abandon must lose, got {out:?}").into()),
            Err(err) => err,
        };
        eprintln!("P7b loser: {err:?}");
        assert!(matches!(err, StorageError::Conflict(_)), "P7b: {err:?}");
        assert_eq!(head_state(&tree, g).await?, "Active");
        assert_eq!(
            tree.counts().await?[0] - before[0],
            1,
            "exactly one new goal row"
        );
        Ok(())
    }
    .await;
    tree.finish(result, "P7b").await;
}

/// `InProgress` lifecycle: start, modify preserves `InProgress`, decompose under
/// `InProgress`, `InProgress` child blocks parent closure, release returns to Active,
/// and achieve closes from `InProgress`.
#[tokio::test]
async fn in_progress_lifecycle_and_parent_closure() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let pool = tree.pg.pool_for_tests();
        let p = tree.create("ip-p", &[]).await?;
        let p_started = tree.start(p, "ip-p-start").await?;
        assert_eq!(head_state(&tree, p).await?, "InProgress");

        let p_modified = tree.modify(p_started, "ip-p-modify").await?;
        assert_eq!(
            head_state(&tree, p).await?,
            "InProgress",
            "modify on an InProgress goal preserves InProgress"
        );

        let children = tree.decompose(p_modified, &["ip-c"]).await?;
        let child = children[0];
        assert_eq!(head_state(&tree, child).await?, "Active");

        let child_started = tree.start(child, "ip-c-start").await?;
        assert_eq!(head_state(&tree, child).await?, "InProgress");

        let open_achieve = open_children(
            tree.achieve(p_modified, "ip-p-achieve-early").await,
            "IP achieve",
        );
        assert_eq!(open_achieve, vec![child_started]);
        let open_abandon = refused_open(
            tree.abandon(p_modified, "ip-p-abandon-early").await,
            "IP abandon",
        )?;
        assert_eq!(open_abandon, vec![child_started]);
        assert_tree_invariant(pool, "IP open child").await?;

        let child_released = tree.release(child_started, "ip-c-release").await?;
        assert_eq!(head_state(&tree, child).await?, "Active");
        let child_restarted = tree.start(child_released, "ip-c-restart").await?;
        let child_paused = tree.pause(child_restarted, "ip-c-pause").await?;
        assert_eq!(head_state(&tree, child).await?, "Paused");
        let child_resumed = tree.resume_raw(child_paused, "ip-c-resume").await?.goal_id;
        assert_eq!(head_state(&tree, child).await?, "Active");
        let child_working = tree.start(child_resumed, "ip-c-work").await?;
        tree.achieve(child_working, "ip-c-achieve").await?;
        assert_eq!(head_state(&tree, child).await?, "Achieved");

        tree.achieve(p_modified, "ip-p-achieve").await?;
        assert_eq!(head_state(&tree, p).await?, "Achieved");
        assert_tree_invariant(pool, "IP done").await?;
        Ok(())
    }
    .await;
    tree.finish(result, "IP").await;
}

/// Two concurrent `start` calls naming the same Active head race on the head
/// lock: exactly one transitions the Goal to `InProgress` and the other fails
/// with a stale-head conflict.
#[tokio::test]
async fn concurrent_start_on_same_active_head_admits_exactly_one() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let g = tree.create("cas-g", &[]).await?;
        let pool = tree.pg.pool_for_tests();
        let before = tree.counts().await?;
        let blocker = hold_lifecycle_lock(pool, g.into_inner()).await?;
        let (first, second, released) = tokio::join!(
            tree.start_raw(g, "cas-start-1"),
            async {
                await_lock_waiters(pool, 1, "CAS first start queued").await?;
                Ok::<_, Box<dyn std::error::Error>>(tree.start_raw(g, "cas-start-2").await)
            },
            async {
                await_lock_waiters(pool, 2, "CAS second start queued").await?;
                blocker.commit().await?;
                Ok::<_, Box<dyn std::error::Error>>(())
            },
        );
        released?;
        let first_ok = first.is_ok();
        let second_res = second?;
        let second_ok = second_res.is_ok();
        assert_ne!(first_ok, second_ok, "exactly one start must succeed");
        let loser = if first_ok {
            second_res.expect_err("second lost")
        } else {
            first.expect_err("first lost")
        };
        assert!(
            matches!(loser, StorageError::Conflict(_)),
            "CAS loser: {loser:?}"
        );
        assert_eq!(head_state(&tree, g).await?, "InProgress");
        assert_eq!(
            tree.counts().await?[0] - before[0],
            1,
            "exactly one new goal row"
        );
        Ok(())
    }
    .await;
    tree.finish(result, "CAS").await;
}

/// F-record: every write stores the change that made its version in the
/// version's own row, in its transaction, on a host that publishes no
/// change record.
// `Proxiima.Goals.changeRecord`, `Proxiima.Goals.mayCarryNote`.
#[tokio::test]
async fn each_version_records_its_change_without_a_change_record() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("fr-p", &[]).await?;
        let paused = tree.pause(p, "fr-pause").await?;
        let resumed = tree
            .transition(paused, GoalTransitionKind::Resume, "fr-resume")
            .await?;
        let note = proxiima_core::GoalNote::new("  dropped for a better plan ".to_owned())?;
        let abandoned = tree
            .pg
            .transition_goal_atomic(
                &TransitionGoalAtomicRequest {
                    owner: tree.owner,
                    prior_goal_id: resumed,
                    transition: GoalTransitionKind::Abandon { note: Some(note) },
                    authorship: GoalAuthorship::User,
                    request_id: key("fr-abandon"),
                    context: tree.context(),
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&tree.permit),
            )
            .await?
            .goal_id;
        let rows: Vec<Recorded> = sqlx::query_as(
            "SELECT t, change_kind::text, change_pending::text, change_reason, change_note
                   FROM proxiima_core.goal
                  WHERE handle = (SELECT handle FROM proxiima_core.goal WHERE t = $1)
                  ORDER BY t",
        )
        .bind(p.into_inner())
        .fetch_all(tree.pg.pool_for_tests())
        .await?;
        let some = |s: &str| Some(s.to_owned());
        assert_eq!(
            rows,
            vec![
                (p.into_inner(), some("set"), None, None, None),
                (
                    paused.into_inner(),
                    some("pause"),
                    some("keep"),
                    some("blocked"),
                    None
                ),
                (resumed.into_inner(), some("resume"), None, None, None),
                (
                    abandoned.into_inner(),
                    some("abandon"),
                    None,
                    None,
                    some("dropped for a better plan"),
                ),
            ]
        );
        assert!(
            tree.history(p).await?.is_empty(),
            "no change record written"
        );
        Ok(())
    }
    .await;
    tree.finish(result, "F-record").await;
}

/// F-shape: the stored change and the follow-up refuse what no write makes.
/// Each row copies a live version and breaks one rule.
// `Proxiima.Goals.changeRecord`, `Proxiima.Goals.mayCarryNote`,
// `Proxiima.Goals.followRevision`.
#[tokio::test]
async fn a_planted_change_or_follow_up_is_refused() {
    struct Planted {
        label: &'static str,
        state: &'static str,
        close: bool,
        kind: Option<&'static str>,
        pending: Option<&'static str>,
        reason: Option<&'static str>,
        note: Option<&'static str>,
        follows: bool,
        refused_by: &'static str,
    }
    const fn planted(label: &'static str, refused_by: &'static str) -> Planted {
        Planted {
            label,
            state: "Active",
            close: false,
            kind: Some("modify"),
            pending: None,
            reason: None,
            note: None,
            follows: false,
            refused_by,
        }
    }
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let p = tree.create("fs-p", &[]).await?;
        let cases = [
            Planted {
                follows: true,
                ..planted(
                    "a later version follows another series",
                    "series_identity_fixed",
                )
            },
            Planted {
                kind: Some("pause"),
                pending: Some("keep"),
                reason: Some("blocked"),
                ..planted(
                    "a pause that leaves the goal Active",
                    "goal_change_state_chk",
                )
            },
            Planted {
                state: "Paused",
                kind: Some("pause"),
                pending: Some("keep"),
                ..planted("a pause with no reason", "goal_change_pause_chk")
            },
            Planted {
                state: "Paused",
                kind: Some("pause"),
                pending: Some("keep"),
                reason: Some("blocked"),
                note: Some("noted"),
                ..planted("a noted pause", "goal_change_note_chk")
            },
            Planted {
                kind: None,
                reason: Some("blocked"),
                ..planted(
                    "an unrecorded change with a reason",
                    "goal_change_unrecorded_chk",
                )
            },
            Planted {
                state: "Paused",
                kind: Some("pause"),
                pending: Some("keep"),
                reason: Some(" blocked"),
                ..planted("an untrimmed reason", "goal_change_reason_text_chk")
            },
            Planted {
                state: "Abandoned",
                close: true,
                kind: Some("abandon"),
                note: Some(""),
                ..planted("a blank note", "goal_change_note_text_chk")
            },
        ];
        for case in cases {
            // Raw INSERT on purpose: a Goal version no write produces, which the schema must refuse
            let err = sqlx::query(
                "INSERT INTO proxiima_core.goal
                    (handle, t, owner_id, title, state, request_id, close_fact_t,
                     assignment_t, dependency_t, evidence_t, write_act_t, text, \"by\", via,
                     parent_handle, change_kind, change_pending, change_reason, change_note,
                     follows_handle)
                 SELECT handle, $2, owner_id, title, $4::proxiima_core.goal_state, $3,
                        CASE WHEN $5 THEN $11 ELSE close_fact_t END,
                        assignment_t, dependency_t, evidence_t, write_act_t, text, \"by\", via,
                        parent_handle, $6::proxiima_core.goal_change_kind,
                        $7::proxiima_core.goal_pending_work, $8, $9,
                        CASE WHEN $10 THEN gen_random_uuid() END
                   FROM proxiima_core.goal WHERE t = $1",
            )
            .bind(p.into_inner())
            .bind(Uuid::now_v7())
            .bind(format!("fs-raw-{}", case.label))
            .bind(case.state)
            .bind(case.close)
            .bind(case.kind)
            .bind(case.pending)
            .bind(case.reason)
            .bind(case.note)
            .bind(case.follows)
            .bind(tree.fact.into_inner())
            .execute(tree.pg.pool_for_tests())
            .await
            .expect_err(case.label);
            let db = err.as_database_error().ok_or("database error")?;
            assert_eq!(
                db.constraint(),
                Some(case.refused_by),
                "{}: {db}",
                case.label
            );
        }
        // A fresh series that follows itself.
        let fresh = Uuid::now_v7();
        let mut own = tree.pg.pool_for_tests().begin().await?;
        // Raw INSERT on purpose: the head of a series no write produces
        sqlx::query(
            "INSERT INTO proxiima_core.goal_head(handle,t,owner_id,schema_id)
             SELECT $2,$2,owner_id,schema_id FROM proxiima_core.goal WHERE t=$1",
        )
        .bind(p.into_inner())
        .bind(fresh)
        .execute(&mut *own)
        .await?;
        // Raw INSERT on purpose: a Goal version no write produces, which the schema must refuse
        let err = sqlx::query(
            "INSERT INTO proxiima_core.goal
                (handle, t, owner_id, title, state, request_id, close_fact_t,
                 assignment_t, dependency_t, evidence_t, write_act_t, text, \"by\", via,
                 change_kind, follows_handle)
             SELECT $2, $2, owner_id, title, state, 'fs-raw-own', close_fact_t,
                    assignment_t, '{}', evidence_t, write_act_t, text, \"by\", via, 'set', $2
               FROM proxiima_core.goal WHERE t = $1",
        )
        .bind(p.into_inner())
        .bind(fresh)
        .execute(&mut *own)
        .await
        .expect_err("a series that follows itself");
        let db = err.as_database_error().ok_or("database error")?;
        assert_eq!(db.constraint(), Some("goal_follows_not_own_chk"), "{db}");
        own.rollback().await?;
        Ok(())
    }
    .await;
    tree.finish(result, "F-shape").await;
}

/// F-leaves: `Proxiima.Goals.changeLeaves` replayed against the schema.
/// Each recorded change is planted on a later version in each state, its
/// other columns valid; the state check refuses exactly the pairs the
/// ledger refuses, among them `Proxiima.Goals.start_never_leaves_active`,
/// and admits the rest.
#[tokio::test]
async fn a_recorded_change_stands_only_where_the_lifecycle_leaves_it() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../core/tests/ledger_vectors.json"))?;
        let rows = vectors["Proxiima.Goals.changeLeaves"]
            .as_array()
            .ok_or("the ledger emits changeLeaves")?;
        assert_eq!(rows.len(), 50, "every change and state");
        let p = tree.create("fl-p", &[]).await?;
        let mut refused = 0;
        for row in rows {
            let (event, state) = (&row["in"][0], row["in"][1].as_str().ok_or("state")?);
            let (kind, pending) = match event {
                serde_json::Value::String(kind) if kind == "decompose" => ("decompose_child", None),
                serde_json::Value::String(kind) => (kind.as_str(), None),
                other => ("pause", other["pause"][0].as_str()),
            };
            let terminal = matches!(state, "Achieved" | "Abandoned");
            let mut tx = tree.pg.pool_for_tests().begin().await?;
            // Raw INSERT on purpose: a Goal version with a recorded change the write path may never produce
            let planted = sqlx::query(
                "INSERT INTO proxiima_core.goal
                    (handle, t, owner_id, title, state, request_id, close_fact_t,
                     assignment_t, dependency_t, evidence_t, write_act_t, text, \"by\", via,
                     change_kind, change_pending, change_reason)
                 SELECT handle, $2, owner_id, title, $3::proxiima_core.goal_state, $4,
                        CASE WHEN $5 THEN $6 END, assignment_t, dependency_t, evidence_t,
                        write_act_t, text, \"by\", via, $7::proxiima_core.goal_change_kind,
                        $8::proxiima_core.goal_pending_work,
                        CASE WHEN $8 IS NOT NULL THEN 'held' END
                   FROM proxiima_core.goal WHERE t = $1",
            )
            .bind(p.into_inner())
            .bind(Uuid::now_v7())
            .bind(state)
            .bind(format!("fl-{kind}-{state}-{}", pending.unwrap_or("")))
            .bind(terminal)
            .bind(tree.fact.into_inner())
            .bind(kind)
            .bind(pending)
            .execute(&mut *tx)
            .await;
            let by_state = planted
                .as_ref()
                .err()
                .and_then(sqlx::Error::as_database_error)
                .and_then(|db| db.constraint().map(str::to_owned))
                .is_some_and(|constraint| constraint == "goal_change_state_chk");
            let admitted = row["out"].as_bool().ok_or("out")?;
            assert_eq!(!by_state, admitted, "{row}: {planted:?}");
            if admitted {
                planted?;
            } else {
                refused += 1;
            }
            tx.rollback().await?;
        }
        assert_eq!(
            refused, 39,
            "the planted mismatches, `start` on Active among them"
        );
        Ok(())
    }
    .await;
    tree.finish(result, "F-leaves").await;
}

/// F-child: a decomposition's child follows up nothing at any version
/// (`Proxiima.Goals.followRevision`), even an Achieved series of its owner.
/// A child series planted with such a link is refused; a root series with
/// the same link, the control, is admitted.
#[tokio::test]
async fn a_decomposed_child_never_follows_up() {
    let tree = Tree::new().await.expect("fixture");
    let result = async {
        let done = tree.create("fc-done", &[]).await?;
        tree.achieve(done, "fc-done-achieve").await?;
        let done_series = tree.handle_of(done).await?;
        let p = tree.create("fc-p", &[]).await?;
        let parent = tree.handle_of(p).await?;
        for (parent_handle, refused_by) in [
            (Some(parent), Some("goal_follows_root_chk")),
            (None, None),
        ] {
            let fresh = Uuid::now_v7();
            let mut tx = tree.pg.pool_for_tests().begin().await?;
            // Raw INSERT on purpose: the head of a series no write produces
            sqlx::query(
                "INSERT INTO proxiima_core.goal_head(handle,t,owner_id,schema_id)
                 SELECT $2,$2,owner_id,schema_id FROM proxiima_core.goal WHERE t=$1",
            )
            .bind(p.into_inner())
            .bind(fresh)
            .execute(&mut *tx)
            .await?;
            // Raw INSERT on purpose: a decomposed child carrying a follow-up, which no write produces
            let planted = sqlx::query(
                "INSERT INTO proxiima_core.goal
                    (handle, t, owner_id, title, state, request_id, close_fact_t,
                     assignment_t, dependency_t, evidence_t, write_act_t, text, \"by\", via,
                     parent_handle, change_kind, follows_handle)
                 SELECT $2, $2, owner_id, title, state, $3, close_fact_t,
                        assignment_t, '{}', evidence_t, write_act_t, text, \"by\", via, $4,
                        CASE WHEN $4 IS NULL THEN 'set' ELSE 'decompose_child' END::proxiima_core.goal_change_kind,
                        $5
                   FROM proxiima_core.goal WHERE t = $1",
            )
            .bind(p.into_inner())
            .bind(fresh)
            .bind(format!("fc-raw-{}", parent_handle.is_some()))
            .bind(parent_handle)
            .bind(done_series)
            .execute(&mut *tx)
            .await;
            let constraint = planted
                .as_ref()
                .err()
                .and_then(sqlx::Error::as_database_error)
                .and_then(|db| db.constraint().map(str::to_owned));
            assert_eq!(constraint.as_deref(), refused_by, "{planted:?}");
            if refused_by.is_none() {
                planted?;
            }
            tx.rollback().await?;
        }
        Ok(())
    }
    .await;
    tree.finish(result, "F-child").await;
}
