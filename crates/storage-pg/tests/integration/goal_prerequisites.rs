//! A Goal waits on the series its prerequisites name: only their Achieved
//! current heads admit its start, a declaration closes no cycle through
//! prerequisites and decomposition, and reads show each Goal's prerequisites,
//! readiness and dependents (`Proxiima.Goals.Readiness`).
#![allow(
    clippy::doc_markdown,
    clippy::many_single_char_names,
    clippy::too_many_lines
)]

use std::sync::Arc;

use proxiima_core::storage_ports::{
    FactIngestPort, GoalWritePort, MemoryReadPort, OwnerWritePermit,
};
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::verbs::goal_write::{
    AchieveGoalAtomicRequest, ChildGoalDraft, ChildGoalDrafts, CreateGoalAtomicRequest,
    DecomposeGoalAtomicRequest, GoalAtomicContext, GoalAuthorship, GoalDraft, GoalEvidenceRef,
    GoalMotivationRef, GoalPayloadWrite, GoalState, GoalTopologyWrite, GoalTransitionKind,
    GoalWriteOutcome, IdempotencyKey, ModifyGoalAtomicRequest, TransitionGoalAtomicRequest,
};
use proxiima_core::verbs::query::{GoalRow, QueryRequest};
use proxiima_core::{
    EdgeEndpoint, EntityKind, GoalEditPermit, GoalHandle, GoalId, GoalPrerequisites, GoalReadiness,
    MemoryId, MemoryKind, OwnerId, PendingWork, SchemaId, SchemaVersion, SpiiceRegistry,
    SpiiceRegistryFrozen, StorageError, UserId,
};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::create_core_db;
use proxiima_storage_pg::verbs::forget::MemoryColdStore;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const NOT_DECLARABLE: &str = "a goal prerequisite must name an open or achieved goal";
const OWN_SERIES: &str = "a goal cannot be its own prerequisite";
const CYCLE: &str = "goal prerequisites would close a cycle";
const DESCENDANT: &str = "a goal cannot wait on its own descendant";

fn fact_draft(kind: MemoryKind) -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new(format!("prerequisites/{}", kind.entity_kind().as_str())),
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

fn prerequisites(handles: &[GoalHandle]) -> GoalPrerequisites {
    GoalPrerequisites::new(handles.to_vec()).expect("distinct test prerequisites")
}

/// One owner's grounds for writing Goals.
struct Writer {
    owner: OwnerId,
    permit: OwnerWritePermit,
    fact: MemoryId,
    perspective: MemoryId,
}

impl Writer {
    async fn new(pg: &PgStorage) -> TestResult<Self> {
        Self::of(pg, OwnerId::from(UserId::new(Uuid::now_v7()))).await
    }

    /// An administrator of a group with no members left, whose erase the
    /// store admits.
    async fn group(pg: &PgStorage) -> TestResult<Self> {
        let group = proxiima_core::GroupId::new(Uuid::now_v7());
        proxiima_storage_pg::test_fixtures::create_group(pg.pool_for_tests(), group).await?;
        Self::of(pg, OwnerId::from(group)).await
    }

    async fn of(pg: &PgStorage, owner: OwnerId) -> TestResult<Self> {
        let permit = OwnerWritePermit::admin_for_tests(owner);
        let fact = pg
            .ingest_fact_atomic(&permit, &fact_draft(MemoryKind::Fact), None)
            .await?;
        let mut abstraction = fact_draft(MemoryKind::Abstraction);
        abstraction.additional_references =
            vec![EdgeEndpoint::memory(MemoryKind::Fact, fact.memory_id)];
        let abstraction = pg.ingest_fact_atomic(&permit, &abstraction, None).await?;
        let mut perspective = fact_draft(MemoryKind::Perspective);
        perspective.additional_references = vec![EdgeEndpoint::memory(
            MemoryKind::Abstraction,
            abstraction.memory_id,
        )];
        let perspective = pg.ingest_fact_atomic(&permit, &perspective, None).await?;
        Ok(Self {
            owner,
            permit,
            fact: fact.memory_id,
            perspective: perspective.memory_id,
        })
    }
}

struct Space {
    db_name: String,
    pg: PgStorage,
    registry: SpiiceRegistryFrozen,
    me: Writer,
}

impl Space {
    async fn new() -> TestResult<Self> {
        let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
        if let Err(e) = create_core_db(&db_name).await {
            panic!("PG required for tests but admin connect failed: {e}");
        }
        let pg = PgStorage::connect_for_tests(db_url(&db_name))
            .await?
            .with_cold(Arc::new(MemoryColdStore));
        let me = Writer::new(&pg).await?;
        Ok(Self {
            db_name,
            pg,
            registry: SpiiceRegistry::new().freeze_or_panic_for_tests(),
            me,
        })
    }

    fn context(&self) -> GoalAtomicContext<'_> {
        GoalAtomicContext {
            registry: &self.registry,
            author_self_perspective_id: None,
            publication: None,
        }
    }

    async fn set_by(
        &self,
        writer: &Writer,
        request: &str,
        waits_on: &[GoalHandle],
    ) -> Result<GoalWriteOutcome, StorageError> {
        let topology = GoalTopologyWrite::new(
            vec![GoalMotivationRef::perspective(writer.perspective)],
            Vec::new(),
            vec![GoalEvidenceRef::new(writer.fact)],
        )
        .expect("test topology")
        .with_prerequisites(prerequisites(waits_on));
        self.set_with(writer, request, topology).await
    }

    /// A set by `writer` that pins nothing and waits on `waits_on`.
    async fn set_bare(
        &self,
        writer: &Writer,
        request: &str,
        waits_on: &[GoalHandle],
    ) -> Result<GoalWriteOutcome, StorageError> {
        let topology = GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
            .expect("test topology")
            .with_prerequisites(prerequisites(waits_on));
        self.set_with(writer, request, topology).await
    }

    async fn set_with(
        &self,
        writer: &Writer,
        request: &str,
        topology: GoalTopologyWrite,
    ) -> Result<GoalWriteOutcome, StorageError> {
        self.pg
            .create_goal_atomic(
                &CreateGoalAtomicRequest {
                    draft: GoalDraft {
                        owner: writer.owner,
                        schema_id: SchemaId::new("core/simple-text-v1".into()),
                        schema_version: SchemaVersion::new(1),
                        title: request.into(),
                        text: request.into(),
                        payload: Vec::new(),
                        sidecar_payload: None,
                        state: GoalState::Active,
                        topology,
                        supersedes_goal_id: None,
                        authorship: GoalAuthorship::User,
                        request_id: key(request),
                    },
                    context: self.context(),
                    write_act_t: None,
                },
                &proxiima_core::WriteSpaces::declined(),
                &writer.permit,
            )
            .await
    }

    async fn set(
        &self,
        request: &str,
        waits_on: &[GoalHandle],
    ) -> Result<GoalWriteOutcome, StorageError> {
        self.set_by(&self.me, request, waits_on).await
    }

    /// A set following up `follows` and waiting on `waits_on`.
    async fn set_following(
        &self,
        request: &str,
        follows: GoalHandle,
        waits_on: &[GoalHandle],
    ) -> Result<GoalWriteOutcome, StorageError> {
        let topology = GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())
            .expect("test topology")
            .with_follows(Some(follows))
            .with_prerequisites(prerequisites(waits_on));
        self.set_with(&self.me, request, topology).await
    }

    async fn modify(
        &self,
        prior: GoalId,
        request: &str,
        waits_on: Option<&[GoalHandle]>,
    ) -> Result<GoalWriteOutcome, StorageError> {
        self.pg
            .modify_goal_atomic(
                &ModifyGoalAtomicRequest {
                    prerequisites: waits_on.map(prerequisites),
                    motivated_by: None,
                    owner: self.me.owner,
                    prior_goal_id: prior,
                    replacement: payload(request),
                    authorship: GoalAuthorship::User,
                    request_id: key(request),
                    context: self.context(),
                    evidence: None,
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.me.permit),
            )
            .await
    }

    async fn transition(
        &self,
        prior: GoalId,
        transition: GoalTransitionKind,
        request: &str,
    ) -> Result<GoalWriteOutcome, StorageError> {
        self.pg
            .transition_goal_atomic(
                &TransitionGoalAtomicRequest {
                    owner: self.me.owner,
                    prior_goal_id: prior,
                    transition,
                    authorship: GoalAuthorship::User,
                    request_id: key(request),
                    context: self.context(),
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.me.permit),
            )
            .await
    }

    async fn start(&self, prior: GoalId, request: &str) -> Result<GoalWriteOutcome, StorageError> {
        self.transition(prior, GoalTransitionKind::Start, request)
            .await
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
                    owner: self.me.owner,
                    prior_goal_id: prior,
                    authorship: GoalAuthorship::User,
                    request_id: key(request),
                    context: self.context(),
                    evidence: vec![GoalEvidenceRef::new(self.me.fact)],
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.me.permit),
            )
            .await
    }

    async fn decompose(
        &self,
        parent: GoalId,
        children: &[(&str, &[GoalHandle])],
    ) -> Result<Vec<GoalWriteOutcome>, StorageError> {
        self.decompose_sharing(parent, self.shared(), children)
            .await
    }

    /// The topology a decomposition here shares with its children.
    fn shared(&self) -> GoalTopologyWrite {
        GoalTopologyWrite::new(
            vec![GoalMotivationRef::perspective(self.me.perspective)],
            Vec::new(),
            Vec::new(),
        )
        .expect("test topology")
    }

    async fn decompose_sharing(
        &self,
        parent: GoalId,
        shared: GoalTopologyWrite,
        children: &[(&str, &[GoalHandle])],
    ) -> Result<Vec<GoalWriteOutcome>, StorageError> {
        let outcome = self
            .pg
            .decompose_goal_atomic(
                &DecomposeGoalAtomicRequest {
                    owner: self.me.owner,
                    parent_goal_id: parent,
                    authorship: GoalAuthorship::User,
                    context: self.context(),
                    topology: shared,
                    children: ChildGoalDrafts::new(
                        children
                            .iter()
                            .map(|(request, waits_on)| ChildGoalDraft {
                                prerequisites: prerequisites(waits_on),
                                payload: payload(request),
                                evidence: vec![GoalEvidenceRef::new(self.me.fact)],
                                request_id: key(request),
                            })
                            .collect(),
                    )
                    .expect("admitted children"),
                },
                &proxiima_core::WriteSpaces::declined(),
                &self.me.permit,
            )
            .await?;
        Ok(outcome
            .children
            .into_iter()
            .map(|child| child.outcome)
            .collect())
    }

    /// One Goal version as the owner's read returns it.
    async fn read(&self, goal: GoalId) -> TestResult<GoalRow> {
        let mut req = QueryRequest::readable();
        req.entity_kind = Some(EntityKind::Goal);
        req.goal_ids = vec![goal];
        req.limit = 1;
        let response = self
            .pg
            .query_memories(
                Some(&owner_scope_for_tests(&[self.me.owner])),
                &[self.me.owner],
                &req,
                &[],
            )
            .await?;
        Ok(response
            .goals
            .into_iter()
            .next()
            .ok_or("the owner reads the version")?)
    }

    /// What one version's own row stores.
    async fn stored(&self, goal: GoalId) -> TestResult<Vec<Uuid>> {
        Ok(
            sqlx::query_scalar("SELECT prerequisite_handles FROM proxiima_core.goal WHERE t = $1")
                .bind(goal.into_inner())
                .fetch_one(self.pg.pool_for_tests())
                .await?,
        )
    }

    async fn versions(&self, series: GoalHandle) -> TestResult<i64> {
        Ok(
            sqlx::query_scalar("SELECT count(*) FROM proxiima_core.goal WHERE handle = $1")
                .bind(series.into_inner())
                .fetch_one(self.pg.pool_for_tests())
                .await?,
        )
    }

    /// The whole erase of `group`'s owner.
    async fn erase(
        &self,
        group: &Writer,
    ) -> Result<proxiima_core::owner_inverse::OwnerEraseOutcome, StorageError> {
        use proxiima_core::owner_inverse::{EraseAuthorization, OwnerEraseTarget};
        use proxiima_core::storage_ports::OwnerInversePort;
        let group_id = group.owner.as_group();
        self.pg
            .erase_group_owner(
                &EraseAuthorization::new_for_tests(OwnerEraseTarget::GroupOwner { group_id }),
                group_id,
                self.pg.surfaces(),
            )
            .await
    }

    async fn finish(self, result: TestResult, what: &str) {
        let _ = drop_db(&self.db_name).await;
        result.unwrap_or_else(|e| panic!("{what}: {e}"));
    }
}

fn uuids(handles: &[GoalHandle]) -> Vec<Uuid> {
    handles.iter().map(|handle| handle.into_inner()).collect()
}

/// The refusal a write returned, which must start with `expected`.
fn refused(result: Result<impl std::fmt::Debug, StorageError>, expected: &str) -> String {
    match result {
        Err(StorageError::ConstraintViolation(message)) => {
            assert!(
                message.starts_with(expected),
                "expected `{expected}`, got `{message}`"
            );
            message
        }
        other => panic!("expected the refusal `{expected}`, got {other:?}"),
    }
}

fn pause() -> GoalTransitionKind {
    GoalTransitionKind::Pause {
        pending: PendingWork::Keep,
        reason: proxiima_core::PauseReason::new("waiting").expect("valid reason"),
    }
}

/// Only Achieved satisfies a prerequisite, and every one must be: an open
/// prerequisite keeps the start waiting while the Goal is planned, edited,
/// paused and resumed, each version carrying what the last declared.
#[tokio::test]
async fn a_start_waits_until_every_prerequisite_is_achieved() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        let a = s.set("t1-a", &[]).await?;
        let b = s.set("t1-b", &[]).await?;
        let waits_on = [a.goal_handle, b.goal_handle];
        let c = s.set("t1-c", &waits_on).await?;
        let row = s.read(c.goal_id).await?;
        assert_eq!(row.prerequisites, waits_on.to_vec());
        assert_eq!(row.readiness, GoalReadiness::Waiting);
        refused(
            s.start(c.goal_id, "t1-c-start-early").await,
            "goal prerequisites are not achieved: Waiting",
        );

        let edited = s.modify(c.goal_id, "t1-c-edit", None).await?;
        let paused = s.transition(edited.goal_id, pause(), "t1-c-pause").await?;
        let resumed = s
            .transition(paused.goal_id, GoalTransitionKind::Resume, "t1-c-resume")
            .await?;
        for version in [edited.goal_id, paused.goal_id, resumed.goal_id] {
            assert_eq!(s.stored(version).await?, uuids(&waits_on), "carried");
        }

        let a_started = s.start(a.goal_id, "t1-a-start").await?;
        assert_eq!(
            s.read(resumed.goal_id).await?.readiness,
            GoalReadiness::Waiting,
            "an InProgress prerequisite still waits"
        );
        s.achieve(a_started.goal_id, "t1-a-achieve").await?;
        assert_eq!(
            s.read(resumed.goal_id).await?.readiness,
            GoalReadiness::Waiting,
            "one Achieved prerequisite of two does not admit a start"
        );
        refused(
            s.start(resumed.goal_id, "t1-c-start-half").await,
            "goal prerequisites are not achieved: Waiting",
        );
        s.achieve(b.goal_id, "t1-b-achieve").await?;
        assert_eq!(
            s.read(resumed.goal_id).await?.readiness,
            GoalReadiness::Ready
        );
        let started = s.start(resumed.goal_id, "t1-c-start").await?;
        assert_eq!(s.stored(started.goal_id).await?, uuids(&waits_on));
        assert_eq!(
            s.versions(c.goal_handle).await?,
            5,
            "a refused start writes no version"
        );
        Ok(())
    }
    .await;
    s.finish(result, "a start waits until every prerequisite is achieved")
        .await;
}

/// An Abandoned prerequisite blocks a start, cannot be declared again, and
/// stays until a revision drops it; an omitted list carries it and an empty
/// one clears it.
#[tokio::test]
async fn an_abandoned_prerequisite_blocks_until_a_revision_removes_it() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        let a = s.set("t2-a", &[]).await?;
        let c = s.set("t2-c", &[a.goal_handle]).await?;
        s.transition(
            a.goal_id,
            GoalTransitionKind::Abandon { note: None },
            "t2-a-abandon",
        )
        .await?;
        assert_eq!(s.read(c.goal_id).await?.readiness, GoalReadiness::Blocked);
        refused(
            s.start(c.goal_id, "t2-c-start").await,
            "goal prerequisites are not achieved: Blocked",
        );
        refused(s.set("t2-d", &[a.goal_handle]).await, NOT_DECLARABLE);
        refused(
            s.modify(c.goal_id, "t2-c-again", Some(&[a.goal_handle]))
                .await,
            NOT_DECLARABLE,
        );

        let kept = s.modify(c.goal_id, "t2-c-edit", None).await?;
        assert_eq!(
            s.stored(kept.goal_id).await?,
            vec![a.goal_handle.into_inner()]
        );
        assert_eq!(
            s.read(kept.goal_id).await?.readiness,
            GoalReadiness::Blocked
        );

        let cleared = s.modify(kept.goal_id, "t2-c-clear", Some(&[])).await?;
        assert!(s.stored(cleared.goal_id).await?.is_empty());
        assert_eq!(
            s.stored(kept.goal_id).await?,
            vec![a.goal_handle.into_inner()],
            "history keeps what each version declared"
        );
        assert_eq!(
            s.read(cleared.goal_id).await?.readiness,
            GoalReadiness::Ready
        );
        s.start(cleared.goal_id, "t2-c-start-after").await?;
        Ok(())
    }
    .await;
    s.finish(result, "an abandoned prerequisite blocks").await;
}

/// A set admits the series it follows up before the ones it waits on, each
/// against the heads committed when its statement runs. Achieved is
/// terminal, so the follow-up still holds at the later read, and both hold
/// at that one read (`Proxiima.Goals.followDeclarable`,
/// `Proxiima.Goals.prerequisiteDeclarable`). A set following up an open `p`
/// and waiting on an abandoned `c` is refused by its follow-up; once `p` is
/// achieved, by its prerequisite; waiting on the open `d` instead, it is
/// admitted.
#[tokio::test]
async fn a_set_admits_its_follow_up_before_its_prerequisites() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        let p = s.set("t10-p", &[]).await?;
        let c = s.set("t10-c", &[]).await?;
        let d = s.set("t10-d", &[]).await?;
        s.transition(
            c.goal_id,
            GoalTransitionKind::Abandon { note: None },
            "t10-c-abandon",
        )
        .await?;
        refused(
            s.set_following("t10-early", p.goal_handle, &[c.goal_handle])
                .await,
            proxiima_core::verbs::goal_write::FOLLOWS_NOT_DECLARABLE,
        );
        s.achieve(p.goal_id, "t10-p-achieve").await?;
        refused(
            s.set_following("t10-late", p.goal_handle, &[c.goal_handle])
                .await,
            NOT_DECLARABLE,
        );
        let admitted = s
            .set_following("t10-admitted", p.goal_handle, &[d.goal_handle])
            .await?;
        assert_eq!(s.stored(admitted.goal_id).await?, uuids(&[d.goal_handle]));
        Ok(())
    }
    .await;
    s.finish(
        result,
        "a set admits its follow-up before its prerequisites",
    )
    .await;
}

/// A declaration names an open or Achieved series of the same owner by its
/// series handle, never its own series. Gone, foreign and version ids are
/// refused alike, and the refusal names none of them.
#[tokio::test]
async fn a_declaration_names_series_of_the_owner_by_handle() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        let a = s.set("t3-a", &[]).await?;
        refused(
            s.modify(a.goal_id, "t3-a-self", Some(&[a.goal_handle]))
                .await,
            OWN_SERIES,
        );

        let stranger = Writer::new(&s.pg).await?;
        let foreign = s.set_by(&stranger, "t3-foreign", &[]).await?;
        let edited = s.modify(a.goal_id, "t3-a-edit", None).await?;
        assert_ne!(edited.goal_id.into_inner(), a.goal_handle.into_inner());
        let mut messages = Vec::new();
        for (request, handle) in [
            ("t3-gone", Uuid::now_v7()),
            ("t3-foreign-ref", foreign.goal_handle.into_inner()),
            ("t3-version", edited.goal_id.into_inner()),
        ] {
            let message = refused(
                s.set(request, &[GoalHandle::new(handle)]).await,
                NOT_DECLARABLE,
            );
            assert!(!message.contains(&handle.to_string()), "names nothing");
            messages.push(message);
        }
        messages.dedup();
        assert_eq!(messages.len(), 1, "gone, foreign and version read alike");

        let achieved = s.achieve(edited.goal_id, "t3-a-achieve").await?;
        let b = s.set("t3-b", &[achieved.goal_handle]).await?;
        assert_eq!(s.read(b.goal_id).await?.readiness, GoalReadiness::Ready);
        Ok(())
    }
    .await;
    s.finish(result, "a declaration names series of the owner")
        .await;
}

/// The walk follows prerequisites and decomposition. A series cannot wait,
/// directly or through others, on a series that waits on it, and a Goal
/// cannot wait on its ancestor, which waits on it through its children. Nor
/// can it wait on its own descendant, a child or a deeper one, though
/// decomposition already orders that one first. Siblings, a parent's sibling
/// and unrelated Goals may wait on each other, and no refusal writes a
/// version.
#[tokio::test]
async fn a_declaration_closes_no_cycle_and_names_no_descendant() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        let a = s.set("t4-a", &[]).await?;
        let b = s.set("t4-b", &[a.goal_handle]).await?;
        refused(
            s.modify(a.goal_id, "t4-a-direct", Some(&[b.goal_handle]))
                .await,
            CYCLE,
        );
        let c = s.set("t4-c", &[b.goal_handle]).await?;
        refused(
            s.modify(a.goal_id, "t4-a-transitive", Some(&[c.goal_handle]))
                .await,
            CYCLE,
        );

        let p = s.set("t4-p", &[]).await?;
        let children = s
            .decompose(p.goal_id, &[("t4-x", &[]), ("t4-y", &[]), ("t4-w", &[])])
            .await?;
        let (x, y, w) = (&children[0], &children[1], &children[2]);
        let g = &s.decompose(x.goal_id, &[("t4-g", &[])]).await?[0];
        let q = s.set("t4-q", &[]).await?;

        // An ancestor, the parent or one above it, reaches its descendant.
        refused(
            s.modify(x.goal_id, "t4-x-parent", Some(&[p.goal_handle]))
                .await,
            CYCLE,
        );
        refused(
            s.modify(g.goal_id, "t4-g-grandparent", Some(&[p.goal_handle]))
                .await,
            CYCLE,
        );
        refused(
            s.decompose(p.goal_id, &[("t4-z", &[p.goal_handle])]).await,
            CYCLE,
        );
        // A descendant, a child or a grandchild, alone or beside a valid one.
        refused(
            s.modify(p.goal_id, "t4-p-child", Some(&[x.goal_handle]))
                .await,
            DESCENDANT,
        );
        refused(
            s.modify(p.goal_id, "t4-p-grandchild", Some(&[g.goal_handle]))
                .await,
            DESCENDANT,
        );
        refused(
            s.modify(x.goal_id, "t4-x-child", Some(&[g.goal_handle]))
                .await,
            DESCENDANT,
        );
        refused(
            s.modify(
                p.goal_id,
                "t4-p-mixed",
                Some(&[q.goal_handle, g.goal_handle]),
            )
            .await,
            DESCENDANT,
        );
        for (series, versions) in [(p.goal_handle, 1), (x.goal_handle, 1), (g.goal_handle, 1)] {
            assert_eq!(s.versions(series).await?, versions, "a refusal writes none");
        }

        // A cycle through the parent's children: x waits on q, so q cannot
        // wait on x's parent.
        let x1 = s
            .modify(x.goal_id, "t4-x-q", Some(&[q.goal_handle]))
            .await?;
        refused(
            s.modify(q.goal_id, "t4-q-p", Some(&[p.goal_handle])).await,
            CYCLE,
        );
        // Siblings and a parent's sibling may wait; a cycle through a
        // sibling's prerequisites may not close: y waits on x, which reaches
        // its child g, so g cannot wait on y.
        let y1 = s
            .modify(y.goal_id, "t4-y-x", Some(&[x.goal_handle]))
            .await?;
        let g1 = s
            .modify(g.goal_id, "t4-g-w", Some(&[w.goal_handle]))
            .await?;
        refused(
            s.modify(g1.goal_id, "t4-g-y", Some(&[y.goal_handle])).await,
            CYCLE,
        );
        refused(
            s.modify(q.goal_id, "t4-q-y", Some(&[y.goal_handle])).await,
            CYCLE,
        );
        refused(
            s.modify(x1.goal_id, "t4-x-y", Some(&[q.goal_handle, y.goal_handle]))
                .await,
            CYCLE,
        );
        assert_eq!(
            s.stored(y1.goal_id).await?,
            vec![x.goal_handle.into_inner()]
        );
        // An unrelated Goal may be waited on by the parent.
        let p1 = s
            .modify(p.goal_id, "t4-p-q", Some(&[q.goal_handle]))
            .await?;
        assert_eq!(
            s.stored(p1.goal_id).await?,
            vec![q.goal_handle.into_inner()]
        );
        Ok(())
    }
    .await;
    s.finish(
        result,
        "a declaration closes no cycle and names no descendant",
    )
    .await;
}

/// A Goal cannot depend on its own descendant through other Goals either,
/// whichever edge comes last: its own declaration, one a Goal it waits on
/// makes, or a child that Goal's decomposition creates or edits. Siblings
/// that wait on each other, a Goal waiting on a parent whose children wait
/// on each other, and unrelated Goals stay admitted.
#[tokio::test]
async fn a_goal_depends_on_no_descendant_through_other_goals() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        // A waits on B, then B on C under A.
        let a = s.set("t10-a", &[]).await?;
        let c = &s.decompose(a.goal_id, &[("t10-c", &[])]).await?[0];
        let b = s.set("t10-b", &[]).await?;
        let a1 = s
            .modify(a.goal_id, "t10-a-b", Some(&[b.goal_handle]))
            .await?;
        refused(
            s.modify(b.goal_id, "t10-b-c", Some(&[c.goal_handle])).await,
            DESCENDANT,
        );
        // Through a further Goal: B waits on D, then D on C.
        let d = s.set("t10-d", &[]).await?;
        let b1 = s
            .modify(b.goal_id, "t10-b-d", Some(&[d.goal_handle]))
            .await?;
        refused(
            s.modify(d.goal_id, "t10-d-c", Some(&[c.goal_handle])).await,
            DESCENDANT,
        );
        // A child of B, existing or new, waiting on C.
        let b2 = &s.decompose(b1.goal_id, &[("t10-b2", &[])]).await?[0];
        refused(
            s.modify(b2.goal_id, "t10-b2-c", Some(&[c.goal_handle]))
                .await,
            DESCENDANT,
        );
        refused(
            s.decompose(b1.goal_id, &[("t10-b3", &[c.goal_handle])])
                .await,
            DESCENDANT,
        );
        for (series, versions) in [(b.goal_handle, 2), (d.goal_handle, 1), (b2.goal_handle, 1)] {
            assert_eq!(s.versions(series).await?, versions, "a refusal writes none");
        }

        // The other order: E waits on F, which waits on G under E.
        let e = s.set("t10-e", &[]).await?;
        let g = &s.decompose(e.goal_id, &[("t10-g", &[])]).await?[0];
        let f = s.set("t10-f", &[g.goal_handle]).await?;
        refused(
            s.modify(e.goal_id, "t10-e-f", Some(&[f.goal_handle])).await,
            DESCENDANT,
        );

        // Admitted: siblings wait on each other while an outside Goal waits
        // on their parent, and B's own children may wait on each other.
        let p = s.set("t10-p", &[]).await?;
        let kids = s
            .decompose(p.goal_id, &[("t10-k1", &[]), ("t10-k2", &[])])
            .await?;
        let outside = s.set("t10-outside", &[p.goal_handle]).await?;
        s.modify(kids[0].goal_id, "t10-k1-k2", Some(&[kids[1].goal_handle]))
            .await?;
        let b4 = &s
            .decompose(b1.goal_id, &[("t10-b4", &[b2.goal_handle])])
            .await?[0];
        // A waits on B and on an unrelated Goal; C waits on an unrelated one.
        let u = s.set("t10-u", &[]).await?;
        s.modify(
            a1.goal_id,
            "t10-a-bu",
            Some(&[b.goal_handle, u.goal_handle]),
        )
        .await?;
        s.modify(c.goal_id, "t10-c-u", Some(&[u.goal_handle]))
            .await?;
        assert_eq!(
            s.stored(b4.goal_id).await?,
            vec![b2.goal_handle.into_inner()]
        );
        assert_eq!(s.versions(outside.goal_handle).await?, 1);
        Ok(())
    }
    .await;
    s.finish(
        result,
        "a goal depends on no descendant through other goals",
    )
    .await;
}

/// Two opposing declarations that race commit at most one: the second walks
/// the first's committed edge under the owner's relation lock.
#[tokio::test]
async fn opposing_declarations_that_race_commit_one() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        for round in 0..8 {
            let a = s.set(&format!("t5-a-{round}"), &[]).await?;
            let b = s.set(&format!("t5-b-{round}"), &[]).await?;
            let left_key = format!("t5-a-b-{round}");
            let right_key = format!("t5-b-a-{round}");
            let left_on = [b.goal_handle];
            let right_on = [a.goal_handle];
            let (left, right) = tokio::join!(
                s.modify(a.goal_id, &left_key, Some(&left_on)),
                s.modify(b.goal_id, &right_key, Some(&right_on)),
            );
            match (left, right) {
                (Ok(_), refusal @ Err(_)) | (refusal @ Err(_), Ok(_)) => {
                    refused(refusal, CYCLE);
                }
                other => panic!("exactly one of two opposing edges commits: {other:?}"),
            }
        }
        Ok(())
    }
    .await;
    s.finish(result, "opposing declarations race").await;
}

/// Decomposition declares prerequisites per child; each child's start waits
/// on its own list.
#[tokio::test]
async fn decomposed_children_wait_on_their_own_prerequisites() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        let a = s.set("t6-a", &[]).await?;
        let p = s.set("t6-p", &[]).await?;
        let children = s
            .decompose(p.goal_id, &[("t6-x", &[a.goal_handle]), ("t6-y", &[])])
            .await?;
        let (x, y) = (&children[0], &children[1]);
        assert_eq!(s.stored(x.goal_id).await?, vec![a.goal_handle.into_inner()]);
        assert!(s.stored(y.goal_id).await?.is_empty());
        assert!(
            s.stored(p.goal_id).await?.is_empty(),
            "the parent keeps its own list"
        );
        refused(
            s.start(x.goal_id, "t6-x-start").await,
            "goal prerequisites are not achieved: Waiting",
        );
        s.start(y.goal_id, "t6-y-start").await?;
        s.achieve(a.goal_id, "t6-a-achieve").await?;
        s.start(x.goal_id, "t6-x-start-after").await?;
        Ok(())
    }
    .await;
    s.finish(
        result,
        "decomposed children wait on their own prerequisites",
    )
    .await;
}

/// What the owner's Goal writes have left: Goal versions, series heads,
/// replay declarations and memories, each counted.
async fn written(s: &Space) -> TestResult<(i64, i64, i64, i64)> {
    written_by(s, s.me.owner).await
}

async fn written_by(s: &Space, owner: OwnerId) -> TestResult<(i64, i64, i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT (SELECT count(*) FROM proxiima_core.goal WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.goal_head WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.goal_replay_declaration WHERE owner_id = $1),
                (SELECT count(*) FROM proxiima_core.memory_including_forgotten
                  WHERE owner_id = $1)",
    )
    .bind(owner.into_inner())
    .fetch_one(s.pg.pool_for_tests())
    .await?)
}

/// A decomposition's shared topology names no prerequisite and no follow-up:
/// each child declares its own prerequisites, and a decomposed child follows
/// up none. The storage port refuses either, with a child that declares no
/// prerequisite of its own, before any Goal, head, replay declaration or
/// lifecycle memory is written; the same child under the same key then
/// decomposes as a fresh write, waits on its own list and replays.
#[tokio::test]
async fn a_decomposition_shares_no_prerequisite_or_follow_up() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        let unmet = s.set("t8-unmet", &[]).await?;
        let done = s.set("t8-done", &[]).await?;
        s.achieve(done.goal_id, "t8-done-achieve").await?;
        let p = s.set("t8-p", &[]).await?;
        let before = written(&s).await?;
        refused(
            s.decompose_sharing(
                p.goal_id,
                s.shared()
                    .with_prerequisites(prerequisites(&[unmet.goal_handle])),
                &[("t8-x", &[])],
            )
            .await,
            proxiima_core::verbs::goal_write::DECOMPOSE_PREREQUISITES_PER_CHILD,
        );
        refused(
            s.decompose_sharing(
                p.goal_id,
                s.shared().with_follows(Some(done.goal_handle)),
                &[("t8-x", &[])],
            )
            .await,
            "follows applies to a set, not to a decomposition's children",
        );
        assert_eq!(written(&s).await?, before, "nothing is written");

        let [x] = &s
            .decompose(p.goal_id, &[("t8-x", &[unmet.goal_handle])])
            .await?[..]
        else {
            return Err("one child".into());
        };
        assert!(!x.idempotent_replay, "the refusals recorded no replay");
        assert_eq!(s.stored(x.goal_id).await?, uuids(&[unmet.goal_handle]));
        let [again] = &s
            .decompose(p.goal_id, &[("t8-x", &[unmet.goal_handle])])
            .await?[..]
        else {
            return Err("one child".into());
        };
        assert!(again.idempotent_replay);
        assert_eq!(again.goal_id, x.goal_id);
        Ok(())
    }
    .await;
    s.finish(
        result,
        "a decomposition shares no prerequisite or follow-up",
    )
    .await;
}

/// The same key with the same prerequisites replays the first write; a
/// changed list under that key is a conflict, and an omitted list differs
/// from an empty one.
#[tokio::test]
async fn a_replay_holds_its_prerequisites() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        let a = s.set("t7-a", &[]).await?;
        let b = s.set("t7-b", &[a.goal_handle]).await?;
        let again = s.set("t7-b", &[a.goal_handle]).await?;
        assert!(again.idempotent_replay);
        assert_eq!(again.goal_id, b.goal_id);
        assert!(
            s.set("t7-b", &[]).await.is_err(),
            "a changed list conflicts"
        );

        let cleared = s.modify(b.goal_id, "t7-b-clear", Some(&[])).await?;
        let replayed = s.modify(b.goal_id, "t7-b-clear", Some(&[])).await?;
        assert!(replayed.idempotent_replay);
        assert_eq!(replayed.goal_id, cleared.goal_id);
        assert!(
            s.modify(b.goal_id, "t7-b-clear", None).await.is_err(),
            "an omitted list is not the empty one it replays"
        );

        let p = s.set("t7-p", &[]).await?;
        let first = s
            .decompose(p.goal_id, &[("t7-x", &[a.goal_handle])])
            .await?;
        let second = s
            .decompose(p.goal_id, &[("t7-x", &[a.goal_handle])])
            .await?;
        assert_eq!(first[0].goal_id, second[0].goal_id);
        assert!(second[0].idempotent_replay);
        assert!(
            s.decompose(p.goal_id, &[("t7-x", &[])]).await.is_err(),
            "a child's changed list conflicts"
        );
        Ok(())
    }
    .await;
    s.finish(result, "a replay holds its prerequisites").await;
}

/// A Goal's link rows name the series whose current head waits on it; a
/// revision that drops the edge drops the dependent, while the older version
/// still reads what it declared. Another owner's session sees none.
#[tokio::test]
async fn link_rows_name_the_current_dependents() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        let a = s.set("t8-a", &[]).await?;
        let b = s.set("t8-b", &[a.goal_handle]).await?;
        let c = s.set("t8-c", &[a.goal_handle]).await?;
        let scope = owner_scope_for_tests(&[s.me.owner]);
        let links =
            s.pg.goal_link_rows(Some(&scope), a.goal_handle.into_inner())
                .await?;
        let mut expected = uuids(&[b.goal_handle, c.goal_handle]);
        expected.sort_unstable();
        assert_eq!(links.dependents, expected);
        assert!(links.children.is_empty(), "a dependent is no child");
        assert!(s.read(a.goal_id).await?.prerequisites.is_empty());

        s.modify(b.goal_id, "t8-b-clear", Some(&[])).await?;
        let links =
            s.pg.goal_link_rows(Some(&scope), a.goal_handle.into_inner())
                .await?;
        assert_eq!(links.dependents, vec![c.goal_handle.into_inner()]);
        assert_eq!(
            s.read(b.goal_id).await?.prerequisites,
            vec![a.goal_handle],
            "the older version reads what it declared"
        );

        let stranger = owner_scope_for_tests(&[OwnerId::from(UserId::new(Uuid::now_v7()))]);
        let hidden =
            s.pg.goal_link_rows(Some(&stranger), a.goal_handle.into_inner())
                .await?;
        assert!(hidden.dependents.is_empty());
        Ok(())
    }
    .await;
    s.finish(result, "link rows name the current dependents")
        .await;
}

async fn backend(tx: &mut sqlx::Transaction<'static, sqlx::Postgres>) -> TestResult<i32> {
    Ok(sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await?)
}

/// Wait until a session waits on a lock `holder` holds.
async fn blocked_by(pool: &sqlx::PgPool, holder: i32) -> TestResult {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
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
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok(())
}

/// A host's readiness read on a transaction it holds answers the current
/// head, its state and its readiness as the start guard reads them, across
/// an edit and a pause, and holds that head until the transaction commits or
/// rolls back: the change waits, then lands. Another owner's read, or a read
/// of the owner's series on another owner's transaction, answers none.
#[tokio::test]
async fn a_held_readiness_read_on_the_callers_transaction() {
    use proxiima_core::GoalHeadReadiness;
    use proxiima_storage_pg::{begin_owner_transaction, goal_readiness};

    let s = Space::new().await.expect("fixture");
    let result = async {
        let a = s.set("t9-a", &[]).await?;
        let c = s.set("t9-c", &[a.goal_handle]).await?;
        let pool = s.pg.pool_for_tests();
        // The runtime role's pool: the row policy applies to its transactions.
        let runtime = s.pg.clone_pool_for_backend();
        let scope = owner_scope_for_tests(&[s.me.owner]);

        // Held until commit: the edit waits, then lands.
        let mut tx = begin_owner_transaction(&runtime, &scope).await?;
        assert_eq!(
            goal_readiness(&mut tx, &s.me.owner, c.goal_handle).await?,
            Some(GoalHeadReadiness {
                head: c.goal_id,
                state: GoalState::Active,
                readiness: GoalReadiness::Waiting,
            })
        );
        let holder = backend(&mut tx).await?;
        let edit = s.modify(c.goal_id, "t9-c-edit", None);
        tokio::pin!(edit);
        tokio::select! {
            biased;
            done = &mut edit => panic!("the edit committed under the held head: {done:?}"),
            waited = blocked_by(pool, holder) => waited?,
        }
        tx.commit().await?;
        let edited = edit.await?;

        // After a pause the read answers the paused head; held until rollback.
        let paused = s.transition(edited.goal_id, pause(), "t9-c-pause").await?;
        let mut tx = begin_owner_transaction(&runtime, &scope).await?;
        assert_eq!(
            goal_readiness(&mut tx, &s.me.owner, c.goal_handle).await?,
            Some(GoalHeadReadiness {
                head: paused.goal_id,
                state: GoalState::Paused,
                readiness: GoalReadiness::Waiting,
            })
        );
        let holder = backend(&mut tx).await?;
        let resume = s.transition(paused.goal_id, GoalTransitionKind::Resume, "t9-c-resume");
        tokio::pin!(resume);
        tokio::select! {
            biased;
            done = &mut resume => panic!("the resume committed under the held head: {done:?}"),
            waited = blocked_by(pool, holder) => waited?,
        }
        tx.rollback().await?;
        let resumed = resume.await?;

        s.achieve(a.goal_id, "t9-a-achieve").await?;
        let mut tx = begin_owner_transaction(&runtime, &scope).await?;
        assert_eq!(
            goal_readiness(&mut tx, &s.me.owner, c.goal_handle).await?,
            Some(GoalHeadReadiness {
                head: resumed.goal_id,
                state: GoalState::Active,
                readiness: GoalReadiness::Ready,
            })
        );
        let stranger = OwnerId::from(UserId::new(Uuid::now_v7()));
        assert_eq!(
            goal_readiness(&mut tx, &stranger, c.goal_handle).await?,
            None,
            "the series is not the stranger's"
        );
        tx.rollback().await?;
        let mut tx = begin_owner_transaction(&runtime, &owner_scope_for_tests(&[stranger])).await?;
        assert_eq!(
            goal_readiness(&mut tx, &s.me.owner, c.goal_handle).await?,
            None,
            "the stranger's transaction does not show the owner's Goal"
        );
        tx.rollback().await?;
        Ok(())
    }
    .await;
    s.finish(result, "a held readiness read on the caller's transaction")
        .await;
}

/// Until `n` backends wait on a lock, polled on PostgreSQL's lock table.
async fn waiting(pool: &sqlx::PgPool, n: i64) -> TestResult {
    Ok(
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity
                  WHERE cardinality(pg_blocking_pids(pid)) > 0",
                )
                .fetch_one(pool)
                .await?;
                if waiting >= n {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await??,
    )
}

fn completed(erased: &Result<proxiima_core::owner_inverse::OwnerEraseOutcome, StorageError>) {
    assert!(
        matches!(
            erased,
            Ok(proxiima_core::owner_inverse::OwnerEraseOutcome::Completed { .. })
        ),
        "the group erase completes: {erased:?}"
    );
}

/// A whole-group erase waits for the group's fence when a set of the group
/// arrives that waits on the group's Goal `q`. The set waits behind the
/// erase, and once the erase commits it is refused: no Goal names the erased
/// series, and the set leaves no version, head, replay declaration or memory.
#[tokio::test]
async fn a_set_behind_a_waiting_group_erase_names_no_erased_goal() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        let group = Writer::group(&s.pg).await?;
        let q = s.set_by(&group, "e1-q", &[]).await?;
        let pool = s.pg.pool_for_tests();
        let mut hold = pool.begin().await?;
        proxiima_storage_pg::access::fences::lock_owner_fence_shared_tx(&mut hold, &group.owner)
            .await?;
        let holder = backend(&mut hold).await?;
        let erase = s.erase(&group);
        tokio::pin!(erase);
        tokio::select! {
            biased;
            done = &mut erase => return Err(format!("the erase passed a held fence: {done:?}").into()),
            waited = blocked_by(pool, holder) => waited?,
        }
        let waits_on = [q.goal_handle];
        let write = s.set_bare(&group, "e1-w", &waits_on);
        tokio::pin!(write);
        tokio::select! {
            biased;
            done = &mut write => {
                return Err(format!("the set answered beside the waiting erase: {done:?}").into());
            }
            waited = waiting(pool, 2) => waited?,
        }
        hold.commit().await?;
        let (erased, written) = tokio::join!(&mut erase, &mut write);
        completed(&erased);
        refused(written, NOT_DECLARABLE);
        assert_eq!(written_by(&s, group.owner).await?, (0, 0, 0, 0));
        Ok(())
    }
    .await;
    s.finish(result, "a set behind a waiting group erase").await;
}

/// A set of a group that admitted the group's Goal `q` holds the group's
/// fence until it commits: a whole-group erase waits for it, then erases the
/// set's Goal with `q`, so nothing is left naming an erased series.
#[tokio::test]
async fn a_group_erase_waits_for_an_admitted_set() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        let group = Writer::group(&s.pg).await?;
        let q = s.set_by(&group, "e2-q", &[]).await?;
        let pool = s.pg.pool_for_tests();
        let mut park = pool.begin().await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('proxiima-forget:' || $1::text, 0))",
        )
        .bind(group.fact.into_inner())
        .execute(&mut *park)
        .await?;
        let parker = backend(&mut park).await?;
        let waits_on = [q.goal_handle];
        let write = s.set_by(&group, "e2-w", &waits_on);
        tokio::pin!(write);
        tokio::select! {
            biased;
            done = &mut write => return Err(format!("the set passed its park: {done:?}").into()),
            waited = blocked_by(pool, parker) => waited?,
        }
        let erase = s.erase(&group);
        tokio::pin!(erase);
        tokio::select! {
            biased;
            done = &mut erase => {
                return Err(format!("the erase passed the admitted set: {done:?}").into());
            }
            waited = waiting(pool, 2) => waited?,
        }
        park.commit().await?;
        let (written, erased) = tokio::join!(&mut write, &mut erase);
        written?;
        completed(&erased);
        assert_eq!(written_by(&s, group.owner).await?, (0, 0, 0, 0));
        Ok(())
    }
    .await;
    s.finish(result, "a group erase waits for an admitted set")
        .await;
}

/// A set that arrives after a whole-group erase committed is refused for the
/// erased Goal it names and writes nothing.
#[tokio::test]
async fn a_set_after_a_group_erase_names_no_erased_goal() {
    let s = Space::new().await.expect("fixture");
    let result = async {
        let group = Writer::group(&s.pg).await?;
        let q = s.set_by(&group, "e3-q", &[]).await?;
        completed(&s.erase(&group).await);
        let group = Writer::of(&s.pg, group.owner).await?;
        let before = written_by(&s, group.owner).await?;
        refused(
            s.set_bare(&group, "e3-w", &[q.goal_handle]).await,
            NOT_DECLARABLE,
        );
        assert_eq!(written_by(&s, group.owner).await?, before);
        Ok(())
    }
    .await;
    s.finish(result, "a set after a group erase").await;
}
