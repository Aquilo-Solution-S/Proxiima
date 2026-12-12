//! Prompt and timestamp projections exercised through the Goal write and read paths.

use std::collections::BTreeMap;
use std::sync::Arc;

use proxiima_core::owner_inverse::{
    EraseAuthorization, ExportAuthorization, OwnerEraseOutcome, OwnerEraseTarget,
    OwnerExportTarget, OwnerSurfaces,
};
use proxiima_core::storage_ports::{
    FactIngestPort, GoalWritePort, MemoryReadPort, OwnerInversePort, OwnerWritePermit,
};
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::verbs::goal_write::{
    AchieveGoalAtomicRequest, ChildGoalDraft, CreateGoalAtomicRequest, DecomposeGoalAtomicRequest,
    GoalAtomicContext, GoalAuthorship, GoalDraft, GoalEvidenceRef, GoalMotivationRef,
    GoalPayloadWrite, GoalReplayRequest, GoalState, GoalTopologyWrite, GoalTransitionKind,
    GoalWriteOutcome, IdempotencyKey, ModifyGoalAtomicRequest, TransitionGoalAtomicRequest,
};
use proxiima_core::verbs::query::{EntityKind, GoalRow, QueryRequest};
use proxiima_core::{
    EdgeEndpoint, GoalId, GoalPayload, MemoryId, OwnerId, PendingWork, SchemaId, SchemaVersion,
    SimpleTextGoalV1, SpiiceRegistry, SpiiceRegistryFrozen, StorageError, UserId,
};
use proxiima_core::{GoalEditPermit, MemoryKind};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::create_core_db;
use proxiima_storage_pg::verbs::forget::MemoryColdStore;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn memory_draft(kind: MemoryKind) -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new(format!("goal-text/{}", kind.entity_kind().as_str())),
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

async fn fresh_pg() -> (String, PgStorage) {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let pg = PgStorage::connect_for_tests(db_url(&db_name))
        .await
        .expect("connect")
        .with_cold(Arc::new(MemoryColdStore));
    (db_name, pg)
}

/// Decode the minted time independently of the SQL query under test.
fn minted_at(id: GoalId) -> time::OffsetDateTime {
    proxiima_core::MemoryId::new(id.into_inner()).created_at()
}

/// One owner with an assigned Perspective, and the verbs that write Goals.
struct Harness {
    pg: PgStorage,
    owner: OwnerId,
    permit: OwnerWritePermit,
    registry: SpiiceRegistryFrozen,
    assignment: MemoryId,
}

impl Harness {
    async fn new(pg: PgStorage) -> TestResult<Self> {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let permit = OwnerWritePermit::admin_for_tests(owner);
        let fact = pg
            .ingest_fact_atomic(&permit, &memory_draft(MemoryKind::Fact), None)
            .await?;
        let mut abstraction = memory_draft(MemoryKind::Abstraction);
        abstraction.additional_references = vec![EdgeEndpoint::memory(
            proxiima_core::MemoryKind::Fact,
            fact.memory_id,
        )];
        let abstraction = pg.ingest_fact_atomic(&permit, &abstraction, None).await?;
        let mut perspective = memory_draft(MemoryKind::Perspective);
        perspective.additional_references = vec![EdgeEndpoint::memory(
            proxiima_core::MemoryKind::Abstraction,
            abstraction.memory_id,
        )];
        let perspective = pg.ingest_fact_atomic(&permit, &perspective, None).await?;
        Ok(Self {
            pg,
            owner,
            permit,
            registry: SpiiceRegistry::new().freeze_or_panic_for_tests(),
            assignment: perspective.memory_id,
        })
    }

    fn context(&self) -> GoalAtomicContext<'_> {
        GoalAtomicContext {
            registry: &self.registry,
            author_self_perspective_id: None,
            publication: None,
        }
    }

    fn payload(title: &str, text: &str) -> GoalPayloadWrite {
        GoalPayloadWrite {
            schema_id: SchemaId::new(SimpleTextGoalV1::SCHEMA_ID.into()),
            schema_version: SchemaVersion::new(SimpleTextGoalV1::SCHEMA_VERSION),
            title: title.into(),
            text: text.into(),
            payload: Vec::new(),
            sidecar_payload: None,
        }
    }

    fn topology(&self) -> TestResult<GoalTopologyWrite> {
        Ok(GoalTopologyWrite::new(
            vec![GoalMotivationRef::perspective(self.assignment)],
            Vec::new(),
            Vec::new(),
        )?)
    }

    async fn create(
        &self,
        request_id: &str,
        title: &str,
        text: &str,
    ) -> TestResult<GoalWriteOutcome> {
        let draft = GoalDraft::active_from_payload_write(
            self.owner,
            Self::payload(title, text),
            self.topology()?,
            GoalAuthorship::User,
            IdempotencyKey::new(request_id)?,
        );
        Ok(self
            .pg
            .create_goal_atomic(
                &CreateGoalAtomicRequest {
                    draft,
                    context: self.context(),
                    write_act_t: None,
                },
                &self.permit,
            )
            .await?)
    }

    async fn transition(
        &self,
        prior: GoalId,
        next_state: GoalState,
        request_id: &str,
    ) -> TestResult<GoalWriteOutcome> {
        let transition = match next_state {
            GoalState::InProgress => GoalTransitionKind::Start,
            GoalState::Paused => GoalTransitionKind::Pause {
                pending: PendingWork::Keep,
            },
            GoalState::Active => GoalTransitionKind::Resume,
            GoalState::Abandoned => GoalTransitionKind::Abandon,
            GoalState::Achieved => return Err("achieve goes through achieve_goal_atomic".into()),
        };
        Ok(self
            .pg
            .transition_goal_atomic(
                &TransitionGoalAtomicRequest {
                    owner: self.owner,
                    prior_goal_id: prior,
                    transition,
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new(request_id)?,
                    context: self.context(),
                    carried_remote_evidence: Vec::new(),
                },
                GoalEditPermit::Owner(&self.permit),
            )
            .await?)
    }

    async fn modify(
        &self,
        prior: GoalId,
        request_id: &str,
        title: &str,
        text: &str,
    ) -> TestResult<GoalWriteOutcome> {
        Ok(self
            .pg
            .modify_goal_atomic(
                &ModifyGoalAtomicRequest {
                    carried_remote_evidence: Vec::new(),
                    motivated_by: None,
                    owner: self.owner,
                    prior_goal_id: prior,
                    replacement: Self::payload(title, text),
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new(request_id)?,
                    context: self.context(),
                    evidence: None,
                },
                GoalEditPermit::Owner(&self.permit),
            )
            .await?)
    }

    async fn evidence(&self) -> TestResult<MemoryId> {
        Ok(self
            .pg
            .ingest_fact_atomic(&self.permit, &memory_draft(MemoryKind::Fact), None)
            .await?
            .memory_id)
    }

    async fn achieve(&self, prior: GoalId, request_id: &str) -> TestResult<GoalWriteOutcome> {
        let evidence = self.evidence().await?;
        Ok(self
            .pg
            .achieve_goal_atomic(
                &AchieveGoalAtomicRequest {
                    owner: self.owner,
                    prior_goal_id: prior,
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new(request_id)?,
                    context: self.context(),
                    evidence: vec![GoalEvidenceRef::new(evidence)],
                    carried_remote_evidence: Vec::new(),
                },
                GoalEditPermit::Owner(&self.permit),
            )
            .await?)
    }

    /// The ids of the children, in the order given.
    async fn decompose(
        &self,
        parent: GoalId,
        prefix: &str,
        children: &[(&str, &str)],
    ) -> TestResult<Vec<GoalId>> {
        let children = children
            .iter()
            .enumerate()
            .map(|(index, (title, text))| {
                Ok(ChildGoalDraft {
                    payload: Self::payload(title, text),
                    evidence: Vec::new(),
                    request_id: IdempotencyKey::new(format!("{prefix}-{index}"))?,
                })
            })
            .collect::<TestResult<Vec<_>>>()?;
        let outcome = self
            .pg
            .decompose_goal_atomic(
                &DecomposeGoalAtomicRequest {
                    owner: self.owner,
                    parent_goal_id: parent,
                    authorship: GoalAuthorship::User,
                    context: self.context(),
                    topology: self.topology()?,
                    children: proxiima_core::verbs::goal_write::ChildGoalDrafts::new(children)
                        .expect("admitted children"),
                },
                &self.permit,
            )
            .await?;
        Ok(outcome
            .children
            .into_iter()
            .map(|child| child.outcome.goal_id)
            .collect())
    }

    /// One version, read by its id: the single read.
    async fn read(&self, id: GoalId) -> TestResult<GoalRow> {
        let mut req = QueryRequest::readable();
        req.entity_kind = Some(EntityKind::Goal);
        req.goal_ids = vec![id];
        req.limit = 1;
        let response = self
            .pg
            .query_memories(
                Some(&owner_scope_for_tests(&[self.owner])),
                &[self.owner],
                &req,
                &[],
            )
            .await?;
        response
            .goals
            .into_iter()
            .next()
            .ok_or_else(|| format!("goal {id:?} was not returned").into())
    }

    /// The current version of every series: the listing.
    async fn heads(&self) -> TestResult<Vec<GoalRow>> {
        let mut req = QueryRequest::readable();
        req.entity_kind = Some(EntityKind::Goal);
        let response = self
            .pg
            .query_memories(
                Some(&owner_scope_for_tests(&[self.owner])),
                &[self.owner],
                &req,
                &[],
            )
            .await?;
        Ok(response.goals)
    }

    fn user_id(&self) -> UserId {
        self.owner.as_user()
    }

    /// Insert a one-version Goal series the way a Goal written before v0.0.13
    /// sits in the table: no declaration, no text.
    async fn insert_declarationless(&self, request_id: &str, state: &str) -> TestResult<GoalId> {
        let pool = self.pg.pool_for_tests();
        let handle = Uuid::now_v7();
        let t = Uuid::now_v7();
        // Raw INSERT on purpose: a Goal row written before v0.0.13, with no declaration and no text, which the writer no longer produces
        sqlx::query(
            "INSERT INTO proxiima_core.goal_head (handle, schema_id, owner_id, t)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(handle)
        .bind(SimpleTextGoalV1::SCHEMA_ID)
        .bind(self.owner.into_inner())
        .bind(t)
        .execute(pool)
        .await?;
        // Raw INSERT on purpose: a Goal row written before v0.0.13, with no declaration and no text, which the writer no longer produces
        sqlx::query(
            "INSERT INTO proxiima_core.goal
                 (handle, t, owner_id, title, state, request_id, assignment_t, \"by\", via)
             VALUES ($1, $2, $3, 'written before v0.0.13', $4::proxiima_core.goal_state, $5, $6, '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
        )
        .bind(handle)
        .bind(t)
        .bind(self.owner.into_inner())
        .bind(state)
        .bind(request_id)
        .bind(self.assignment.into_inner())
        .execute(pool)
        .await?;
        Ok(GoalId::new(t))
    }

    /// Model another process's first version without moving this process's
    /// clock or generator. Its saturated counter makes a successor advance
    /// logical milliseconds as well as UUID order.
    async fn insert_future_goal(&self, request_id: &str, state: GoalState) -> TestResult<GoalId> {
        let handle = proxiima_core::new_memory_uuid(self.pg.store_number());
        let future_millis =
            u64::try_from(MemoryId::new(handle).created_at().unix_timestamp_nanos() / 1_000_000)?
                + 3_600_000;
        let mut bytes = handle.into_bytes();
        bytes[..6].copy_from_slice(&future_millis.to_be_bytes()[2..]);
        bytes[6..8].copy_from_slice(&0x8fff_u16.to_be_bytes());
        let t = Uuid::from_bytes(bytes);
        assert!(MemoryId::new(t).created_at() > time::OffsetDateTime::now_utc());
        let mut tx = self.pg.pool_for_tests().begin().await?;
        // Raw INSERT on purpose: a first version stamped in the future, as another process would write it, which the writer cannot mint here
        sqlx::query(
            "INSERT INTO proxiima_core.goal_head (handle, schema_id, owner_id, t)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(handle)
        .bind(SimpleTextGoalV1::SCHEMA_ID)
        .bind(self.owner.into_inner())
        .bind(t)
        .execute(tx.as_mut())
        .await?;
        // Raw INSERT on purpose: a first version stamped in the future, as another process would write it, which the writer cannot mint here
        sqlx::query(
            "INSERT INTO proxiima_core.goal
                 (handle, t, owner_id, title, text, state, request_id, assignment_t, \"by\", via)
             VALUES ($1, $2, $3, 'another writer', 'the original prompt', $4, $5, $6, '00000000-0000-0000-0000-000000000509'::uuid, NULL)",
        )
        .bind(handle)
        .bind(t)
        .bind(self.owner.into_inner())
        .bind(state)
        .bind(request_id)
        .bind(self.assignment.into_inner())
        .execute(tx.as_mut())
        .await?;
        tx.commit().await?;
        Ok(GoalId::new(t))
    }
}

macro_rules! goal_test {
    ($name:ident, |$h:ident| $body:expr) => {
        #[tokio::test]
        async fn $name() {
            let (db_name, pg) = fresh_pg().await;
            let result: TestResult = async {
                let $h = Harness::new(pg.clone()).await?;
                $body.await
            }
            .await;
            drop(pg);
            let _ = drop_db(&db_name).await;
            result.expect(stringify!($name));
        }
    };
}

// Earlier assignment belongs only to the historical version that declared it.
goal_test!(
    historical_assignment_stays_on_original_versions_only,
    |h| async {
        let original = h
            .insert_future_goal("historical-assignment", GoalState::Active)
            .await?;
        let before = h.read(original).await?;
        assert_eq!(before.historical_assignment, Some(h.assignment));
        assert!(
            before.motivated_by.is_empty(),
            "assignment is not motivation"
        );
        let paused = h
            .transition(original, GoalState::Paused, "historical-pause")
            .await?;
        let after = h.read(paused.goal_id).await?;
        assert_eq!(after.historical_assignment, None);
        assert!(
            after.motivated_by.is_empty(),
            "a successor does not reinterpret assignment"
        );
        assert_eq!(
            h.read(original).await?.historical_assignment,
            Some(h.assignment)
        );
        Ok(())
    }
);

// `Proxiima.Goals.promptRevision`.
goal_test!(
    create_then_read_returns_text_by_listing_and_by_id,
    |h| async {
        let created = h
            .create("create-read", "the title", "the prompt of this goal")
            .await?;

        let single = h.read(created.goal_id).await?;
        assert_eq!(single.text.as_deref(), Some("the prompt of this goal"));
        assert_eq!(
            single.set_at, single.changed_at,
            "a first version is both when the series was set and when it changed"
        );
        assert_eq!(single.set_at, minted_at(created.goal_id));

        let listing = h.heads().await?;
        assert_eq!(listing.len(), 1);
        assert_eq!(listing[0].id, created.goal_id);
        assert_eq!(
            listing[0].text.as_deref(),
            Some("the prompt of this goal"),
            "the listing returns the full text, not only the single read"
        );
        assert_eq!(listing[0].set_at, single.set_at);
        assert_eq!(listing[0].changed_at, single.changed_at);
        Ok(())
    }
);

// `Proxiima.Goals.promptRevision`.
goal_test!(
    pause_then_resume_keep_the_text_and_the_set_time,
    |h| async {
        let first = h.create("pause-1", "pausable", "keep going").await?;
        let paused = h
            .transition(first.goal_id, GoalState::Paused, "pause-2")
            .await?;
        let resumed = h
            .transition(paused.goal_id, GoalState::Active, "pause-3")
            .await?;

        let mut previous = None;
        for (id, state) in [
            (first.goal_id, GoalState::Active),
            (paused.goal_id, GoalState::Paused),
            (resumed.goal_id, GoalState::Active),
        ] {
            let row = h.read(id).await?;
            assert_eq!(row.state, state);
            assert_eq!(
                row.text.as_deref(),
                Some("keep going"),
                "every version keeps the text: {state:?}"
            );
            assert_eq!(
                row.set_at,
                minted_at(first.goal_id),
                "the series was set once, by its first version"
            );
            assert_eq!(
                row.changed_at,
                minted_at(id),
                "the change time is this version's own"
            );
            if let Some((previous_id, previous_change)) = previous {
                assert!(
                    id > previous_id,
                    "each version's id follows the one before it"
                );
                // Times have millisecond resolution, so two versions may share one.
                assert!(
                    row.changed_at >= previous_change,
                    "a later version never changed before the one before it"
                );
            }
            previous = Some((id, row.changed_at));
        }

        let listing = h.heads().await?;
        assert_eq!(listing.len(), 1, "one series, one head");
        assert_eq!(listing[0].id, resumed.goal_id);
        assert_eq!(listing[0].text.as_deref(), Some("keep going"));
        Ok(())
    }
);

// `Proxiima.Goals.promptRevision`.
goal_test!(
    modify_with_a_new_text_stores_it_and_keeps_the_set_time,
    |h| async {
        let first = h
            .create("modify-1", "first title", "the first text")
            .await?;
        let modified = h
            .modify(first.goal_id, "modify-2", "second title", "the second text")
            .await?;

        let before = h.read(first.goal_id).await?;
        let after = h.read(modified.goal_id).await?;
        assert_eq!(before.text.as_deref(), Some("the first text"));
        assert_eq!(after.text.as_deref(), Some("the second text"));
        assert_eq!(
            before.set_at, after.set_at,
            "modifying does not re-set a goal"
        );
        assert_eq!(after.set_at, minted_at(first.goal_id));
        assert!(modified.goal_id > first.goal_id);
        assert!(after.changed_at >= before.changed_at);
        assert_eq!(after.changed_at, minted_at(modified.goal_id));

        // A transition after the modify carries the NEW text, not the first one.
        let paused = h
            .transition(modified.goal_id, GoalState::Paused, "modify-3")
            .await?;
        assert_eq!(
            h.read(paused.goal_id).await?.text.as_deref(),
            Some("the second text")
        );
        Ok(())
    }
);

// `Proxiima.Goals.promptRevision`.
goal_test!(
    modify_and_resume_after_future_heads_keep_the_original_set_time,
    |h| async {
        for (state, request) in [
            (GoalState::Active, "future-modify"),
            (GoalState::Paused, "future-resume"),
        ] {
            let prior = h
                .insert_future_goal(&format!("{request}-first"), state)
                .await?;
            let before = h.read(prior).await?;
            assert_eq!(before.set_at, minted_at(prior));
            assert_eq!(before.changed_at, before.set_at);
            let successor = match state {
                GoalState::Active => {
                    h.modify(prior, request, "new title", "the updated prompt")
                        .await?
                }
                GoalState::Paused => h.transition(prior, GoalState::Active, request).await?,
                GoalState::InProgress | GoalState::Achieved | GoalState::Abandoned => {
                    unreachable!()
                }
            };
            assert!(successor.goal_id.into_inner() > prior.into_inner());
            assert_eq!(successor.goal_id.into_inner().get_version_num(), 8);
            assert_eq!(
                proxiima_core::memory_store_number(successor.goal_id.into_inner()),
                h.pg.store_number()
            );
            for row in [h.read(prior).await?, h.read(successor.goal_id).await?] {
                assert_eq!(row.set_at, before.set_at);
                assert_eq!(row.changed_at, minted_at(row.id));
            }
            let head = h
                .heads()
                .await?
                .into_iter()
                .find(|row| row.id == successor.goal_id)
                .expect("successor is the current head");
            assert_eq!(head.set_at, before.set_at);
            assert_eq!(head.changed_at, minted_at(successor.goal_id));
            assert!(head.changed_at > before.changed_at);
            assert_eq!(head.state, GoalState::Active);

            // A move the prior's own state admits, so only the superseded head refuses it.
            let stale_move = match state {
                GoalState::Active => GoalState::Paused,
                GoalState::Paused => GoalState::Active,
                GoalState::InProgress | GoalState::Achieved | GoalState::Abandoned => {
                    unreachable!()
                }
            };
            let stale = h
                .transition(prior, stale_move, &format!("{request}-stale"))
                .await
                .expect_err("a superseded prior cannot advance the head");
            assert!(matches!(
                stale.downcast_ref::<StorageError>(),
                Some(StorageError::Conflict(_))
            ));
            assert!(
                h.heads()
                    .await?
                    .iter()
                    .any(|row| row.id == successor.goal_id)
            );
        }
        Ok(())
    }
);

// `Proxiima.Goals.promptRevision`.
goal_test!(each_decomposed_child_carries_its_own_text, |h| async {
    let parent = h
        .create("decompose-parent", "parent", "the parent text")
        .await?;
    let children = h
        .decompose(
            parent.goal_id,
            "decompose-child",
            &[
                ("child one", "the first child text"),
                ("child two", "the second child text"),
            ],
        )
        .await?;
    assert_eq!(children.len(), 2);

    let first = h.read(children[0]).await?;
    let second = h.read(children[1]).await?;
    assert_eq!(first.text.as_deref(), Some("the first child text"));
    assert_eq!(second.text.as_deref(), Some("the second child text"));
    for child in [&first, &second] {
        assert_eq!(
            child.set_at, child.changed_at,
            "a child is the first version of its own series"
        );
    }
    let parent_row = h.read(parent.goal_id).await?;
    assert_eq!(
        parent_row.text.as_deref(),
        Some("the parent text"),
        "decomposing leaves the parent as it was"
    );
    assert!(
        first.id > parent_row.id && first.set_at >= parent_row.set_at,
        "a child is set after its parent"
    );
    Ok(())
});

// `Proxiima.Goals.promptRevision`.
goal_test!(achieve_and_abandon_keep_the_text, |h| async {
    let to_achieve = h.create("close-1", "achievable", "reach this").await?;
    let to_abandon = h.create("close-2", "abandonable", "drop this").await?;
    let achieved = h.achieve(to_achieve.goal_id, "close-1-achieve").await?;
    let abandoned = h
        .transition(to_abandon.goal_id, GoalState::Abandoned, "close-2-abandon")
        .await?;

    let achieved_row = h.read(achieved.goal_id).await?;
    assert_eq!(achieved_row.state, GoalState::Achieved);
    assert_eq!(achieved_row.text.as_deref(), Some("reach this"));
    assert_eq!(achieved_row.set_at, minted_at(to_achieve.goal_id));
    assert!(achieved_row.changed_at >= achieved_row.set_at);

    let abandoned_row = h.read(abandoned.goal_id).await?;
    assert_eq!(abandoned_row.state, GoalState::Abandoned);
    assert_eq!(abandoned_row.text.as_deref(), Some("drop this"));
    assert_eq!(abandoned_row.set_at, minted_at(to_abandon.goal_id));
    assert!(abandoned_row.changed_at >= abandoned_row.set_at);
    Ok(())
});

// `Proxiima.Goals.promptRevision`.
goal_test!(
    a_version_with_unknown_text_stays_unknown_when_it_moves_on,
    |h| async {
        // A Goal written before its declaration was recorded has no text anywhere.
        // Moving it on must not make one up, and must not store a blank.
        let old = h.insert_declarationless("old-1", "Active").await?;
        assert_eq!(h.read(old).await?.text, None);

        let paused = h.transition(old, GoalState::Paused, "old-2").await?;
        let resumed = h
            .transition(paused.goal_id, GoalState::Active, "old-3")
            .await?;
        for id in [paused.goal_id, resumed.goal_id] {
            let row = h.read(id).await?;
            assert_eq!(row.text, None, "unknown stays unknown");
            assert_eq!(row.set_at, minted_at(old));
        }

        // And a modify is the first version that can know its text.
        let modified = h
            .modify(resumed.goal_id, "old-4", "now known", "a text at last")
            .await?;
        assert_eq!(
            h.read(modified.goal_id).await?.text.as_deref(),
            Some("a text at last")
        );
        assert_eq!(h.read(old).await?.text, None, "history is not rewritten");
        Ok(())
    }
);

/// The Rust side of the migration's fixed place: this is the declaration
/// envelope the backfill reads (`replay.rs` `command_declaration`).
async fn declaration_of(pg: &PgStorage, id: GoalId) -> TestResult<serde_json::Value> {
    Ok(sqlx::query_scalar(
        "SELECT declaration FROM proxiima_core.goal_replay_declaration WHERE goal_t = $1",
    )
    .bind(id.into_inner())
    .fetch_one(pg.pool_for_tests())
    .await?)
}

async fn stored_text(pg: &PgStorage, id: GoalId) -> TestResult<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT text FROM proxiima_core.goal WHERE t = $1")
            .bind(id.into_inner())
            .fetch_one(pg.pool_for_tests())
            .await?,
    )
}

// `Proxiima.Goals.replayIdentity`.
goal_test!(
    a_transition_recorded_before_the_change_still_replays,
    |h| async {
        let source = h.create("replay-source", "replayable", "replay me").await?;

        // The declaration a transition and an achievement record names the
        // request, never the Goal's text. Transitions carry `transition`
        // (version 2) so commands sharing a destination state (`resume` and
        // `release`) never collide on replay. A pause also records `pending`.
        let transition = h
            .transition(source.goal_id, GoalState::Paused, "replay-live")
            .await?;
        assert_eq!(
            declaration_of(&h.pg, transition.goal_id).await?,
            serde_json::json!({
                "version": 2,
                "verb": "transition",
                "prior_goal_id": source.goal_id.into_inner(),
                "transition": "pause",
                "next_state": "Paused",
                "pending": "keep",
                "authorship": "user",
            }),
            "a pause declaration records its transition kind and pending disposition"
        );
        let live_retry = h
            .transition(source.goal_id, GoalState::Paused, "replay-live")
            .await?;
        assert!(
            live_retry.idempotent_replay,
            "a retry of a new write replays"
        );
        assert_eq!(live_retry.goal_id, transition.goal_id);
        let resumed = h
            .transition(transition.goal_id, GoalState::Active, "replay-live-resume")
            .await?;
        assert_eq!(
            declaration_of(&h.pg, resumed.goal_id).await?,
            serde_json::json!({
                "version": 2,
                "verb": "transition",
                "prior_goal_id": transition.goal_id.into_inner(),
                "transition": "resume",
                "next_state": "Active",
                "authorship": "user",
            }),
            "the resume declaration records its transition kind at version 2"
        );
        let achieved = h.achieve(resumed.goal_id, "replay-live-achieve").await?;
        let evidence: Vec<MemoryId> = sqlx::query_scalar::<_, Vec<Uuid>>(
            "SELECT evidence_t FROM proxiima_core.goal WHERE t = $1",
        )
        .bind(achieved.goal_id.into_inner())
        .fetch_one(h.pg.pool_for_tests())
        .await?
        .into_iter()
        .map(MemoryId::new)
        .collect();
        assert_eq!(
            declaration_of(&h.pg, achieved.goal_id).await?,
            serde_json::json!({
                "version": 1,
                "verb": "achieve",
                "prior_goal_id": resumed.goal_id.into_inner(),
                "authorship": "user",
                "evidence": evidence
                    .iter()
                    .map(|id| serde_json::json!({"memory_id": id.into_inner()}))
                    .collect::<Vec<_>>(),
            }),
            "the achieve declaration is the one v0.0.30 recorded"
        );

        // A transition recorded by that binary: a Goal row with no text column
        // (so NULL) and the declaration above, written as it wrote them.
        let pool = h.pg.pool_for_tests();
        let source_two = h
            .create("replay-source-two", "replayable two", "also me")
            .await?;
        let recorded = Uuid::now_v7();
        // The declaration sits under the caller's key, scoped to the edited
        // Goal's series, and the row under its own id, as this release stores
        // them; what an older binary wrote differently is the row's text and
        // the declaration's body.
        // Raw INSERT on purpose: a transition row and declaration as an older binary recorded them, which the writer no longer produces
        sqlx::query(
            "INSERT INTO proxiima_core.goal
             (handle, t, owner_id, title, state, edit_request, request_id, assignment_t, \"by\", via)
         SELECT handle, $1, owner_id, title, 'Active', true, $3, assignment_t, '00000000-0000-0000-0000-000000000509'::uuid, NULL
           FROM proxiima_core.goal WHERE t = $2",
        )
        .bind(recorded)
        .bind(source_two.goal_id.into_inner())
        .bind(recorded.to_string())
        .execute(pool)
        .await?;
        sqlx::query(
            "UPDATE proxiima_core.goal_head SET t = $1
          WHERE handle = (SELECT handle FROM proxiima_core.goal WHERE t = $2)",
        )
        .bind(recorded)
        .bind(source_two.goal_id.into_inner())
        .execute(pool)
        .await?;
        // Raw INSERT on purpose: a transition row and declaration as an older binary recorded them, which the writer no longer produces
        sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration
                 (goal_t, owner_id, edit_request, request_id, declaration, edge_count, prior_goal_t, prior_handle)
         VALUES ($1, $2, true, $4, $3, 1, $5, $6)",
        )
        .bind(recorded)
        .bind(h.owner.into_inner())
        .bind(serde_json::json!({
            "version": 2,
            "verb": "transition",
            "prior_goal_id": source_two.goal_id.into_inner(),
            "transition": "resume",
            "next_state": "Active",
            "authorship": "user",
        }))
        .bind("recorded-before")
        .bind(source_two.goal_id.into_inner())
        .bind(source_two.goal_handle.into_inner())
        .execute(pool)
        .await?;
        let before: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.goal")
            .fetch_one(pool)
            .await?;

        let retry = h
            .transition(source_two.goal_id, GoalState::Active, "recorded-before")
            .await?;
        assert!(
            retry.idempotent_replay,
            "the retry replays, it does not conflict"
        );
        assert_eq!(retry.goal_id, GoalId::new(recorded));
        assert_eq!(retry.edge_count, 1);
        let after: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.goal")
            .fetch_one(pool)
            .await?;
        assert_eq!(after, before, "a replay writes no second version");
        assert_eq!(
            stored_text(&h.pg, GoalId::new(recorded)).await?,
            None,
            "a replay rewrites nothing: the recorded version stays as recorded"
        );

        // The storage-level resolver the engine probes first agrees.
        let request = TransitionGoalAtomicRequest {
            owner: h.owner,
            prior_goal_id: source_two.goal_id,
            transition: GoalTransitionKind::Resume,
            authorship: GoalAuthorship::User,
            request_id: IdempotencyKey::new("recorded-before")?,
            context: h.context(),
            carried_remote_evidence: Vec::new(),
        };
        assert!(
            h.pg.resolve_goal_replay(
                GoalReplayRequest::Transition(&request),
                GoalEditPermit::Owner(&h.permit)
            )
            .await?
            .is_some()
        );

        // Identity still discriminates: another command under the same key is a
        // conflict, not a replay.
        let conflict = h
            .transition(source_two.goal_id, GoalState::Paused, "recorded-before")
            .await
            .expect_err("a different transition under a recorded key must conflict");
        assert!(
            conflict
                .downcast_ref::<StorageError>()
                .is_some_and(|error| matches!(error, StorageError::IdempotencyConflict { .. })),
            "{conflict}"
        );

        // A version-1 transition recorded by an earlier release cannot be
        // compared against a version-2 declaration (`Proxiima.Goals.requestReplay`),
        // so its retry is refused as an earlier release instead of replaying or
        // falsely conflicting.
        let legacy = Uuid::now_v7();
        // Raw INSERT on purpose: a transition row and declaration as an older binary recorded them, which the writer no longer produces
        sqlx::query(
            "INSERT INTO proxiima_core.goal
             (handle, t, owner_id, title, state, edit_request, request_id, assignment_t, \"by\", via)
         SELECT handle, $1, owner_id, title, 'Paused', true, $3, assignment_t, '00000000-0000-0000-0000-000000000509'::uuid, NULL
           FROM proxiima_core.goal WHERE t = $2",
        )
        .bind(legacy)
        .bind(source_two.goal_id.into_inner())
        .bind(legacy.to_string())
        .execute(pool)
        .await?;
        // Raw INSERT on purpose: a transition row and declaration as an older binary recorded them, which the writer no longer produces
        sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration
                 (goal_t, owner_id, edit_request, request_id, declaration, edge_count, prior_goal_t, prior_handle)
         VALUES ($1, $2, true, $4, $3, 1, $5, $6)",
        )
        .bind(legacy)
        .bind(h.owner.into_inner())
        .bind(serde_json::json!({
            "version": 1,
            "verb": "transition",
            "prior_goal_id": source_two.goal_id.into_inner(),
            "next_state": "Paused",
            "authorship": "user",
        }))
        .bind("recorded-pause")
        .bind(source_two.goal_id.into_inner())
        .bind(source_two.goal_handle.into_inner())
        .execute(pool)
        .await?;
        let legacy_pause = h
            .transition(source_two.goal_id, GoalState::Paused, "recorded-pause")
            .await
            .expect_err("an earlier-release v1 transition declaration must refuse");
        assert!(
            legacy_pause
                .downcast_ref::<StorageError>()
                .is_some_and(|error| matches!(
                    error,
                    StorageError::ReplayStoredByEarlierRelease { .. }
                )),
            "{legacy_pause}"
        );
        Ok(())
    }
);

// `Proxiima.Goals.requestReplay`: an edit's key has a key space of its own.
goal_test!(
    a_stored_create_key_equal_to_an_edit_key_meets_no_edit,
    |h| async {
        // An earlier release stored a create's key unvalidated, so an owner may
        // hold one of any length. A pause under that key neither replays nor
        // conflicts with that row.
        let source = h.create("raw-alias-source", "aliased", "alias me").await?;
        let pool = h.pg.pool_for_tests();
        let key = "p".repeat(proxiima_core::verbs::goal_write::IdempotencyKey::MAX_CHARS);
        let stored = Uuid::now_v7();
        // Raw INSERT on purpose: a create row an earlier binary recorded under
        // a key this release would not admit.
        sqlx::query(
            "INSERT INTO proxiima_core.goal
             (handle, t, owner_id, title, state, request_id, assignment_t, \"by\", via)
         SELECT handle, $1, owner_id, title, 'Paused', $3, assignment_t, '00000000-0000-0000-0000-000000000509'::uuid, NULL
           FROM proxiima_core.goal WHERE t = $2",
        )
        .bind(stored)
        .bind(source.goal_id.into_inner())
        .bind(&key)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.goal_replay_declaration (goal_t, owner_id, request_id, declaration, edge_count)
         VALUES ($1, $2, $3, $4, 0)",
        )
        .bind(stored)
        .bind(h.owner.into_inner())
        .bind(&key)
        .bind(serde_json::json!({
            "version": 1,
            "verb": "create",
            "draft": {},
        }))
        .execute(pool)
        .await?;

        let paused = h
            .transition(source.goal_id, GoalState::Paused, &key)
            .await?;
        assert!(
            !paused.idempotent_replay,
            "the stored create is not this edit"
        );
        assert_ne!(paused.goal_id, GoalId::new(stored));
        Ok(())
    }
);

async fn goal_count(pg: &PgStorage) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*)::bigint FROM proxiima_core.goal")
            .fetch_one(pg.pool_for_tests())
            .await?,
    )
}

goal_test!(the_database_refuses_a_blank_text, |h| async {
    // The verb stores the text it is given, so the CHECK is what refuses a
    // text of ASCII whitespace only, and the write leaves no row behind.
    let error = h
        .create("blank-create", "title", " \t\n")
        .await
        .expect_err("a blank text must be refused");
    assert!(
        matches!(
            error.downcast_ref::<StorageError>(),
            Some(StorageError::ConstraintViolation(message))
                if message.contains("goal_text_nonblank_chk")
        ),
        "{error}"
    );
    assert_eq!(goal_count(&h.pg).await?, 0, "nothing is written");
    Ok(())
});

goal_test!(
    export_carries_the_text_and_erase_takes_it_with_the_row,
    |h| async {
        let surfaces = OwnerSurfaces::for_registry(&h.registry);
        let known = h
            .create("export-1", "exported", "an exportable prompt")
            .await?;
        let paused = h
            .transition(known.goal_id, GoalState::Paused, "export-2")
            .await?;
        let unknown = h.insert_declarationless("export-old", "Active").await?;

        let auth = ExportAuthorization::new_for_tests(OwnerExportTarget::PersonalOwner {
            user_id: h.user_id(),
        });
        let bundle = proxiima_storage_pg::test_fixtures::export_owner_for_assertions(
            &h.pg, &auth, &surfaces,
        )
        .await?;
        let exported: BTreeMap<String, serde_json::Value> = bundle
            .table("proxiima_core.goal")
            .iter()
            .map(|row| {
                (
                    row["t"].as_str().unwrap_or_default().to_owned(),
                    row["text"].clone(),
                )
            })
            .collect();
        assert_eq!(
            exported,
            BTreeMap::from([
                (
                    known.goal_id.into_inner().to_string(),
                    serde_json::json!("an exportable prompt")
                ),
                (
                    paused.goal_id.into_inner().to_string(),
                    serde_json::json!("an exportable prompt")
                ),
                (unknown.into_inner().to_string(), serde_json::Value::Null),
            ]),
            "the bundle carries each version's text, null where it is unknown"
        );

        let erase = EraseAuthorization::new_for_tests(OwnerEraseTarget::PersonalOwner {
            user_id: h.user_id(),
            drop_event_id: "goal-text-erase".into(),
        });
        let outcome =
            h.pg.erase_personal_owner(&erase, h.user_id(), &surfaces)
                .await?;
        assert!(
            matches!(outcome, OwnerEraseOutcome::Completed { .. }),
            "{outcome:?}"
        );
        let left: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM proxiima_core.goal
          WHERE owner_id = $1 OR text = 'an exportable prompt'",
        )
        .bind(h.owner.into_inner())
        .fetch_one(h.pg.pool_for_tests())
        .await?;
        assert_eq!(left, 0, "the text is erased with its row");
        Ok(())
    }
);

// `Proxiima.Goals.evidenceRevision`, `Proxiima.Goals.motivationRevision` and
// `Proxiima.Goals.only_modify_replaces_goal_links`: lifecycle changes keep the
// stored evidence and motivations, and achieve adds its evidence after them.
goal_test!(
    lifecycle_changes_carry_evidence_and_motivations,
    |h| async {
        let declared = vec![h.evidence().await?, h.evidence().await?];
        let draft = GoalDraft::active_from_payload_write(
            h.owner,
            Harness::payload("carried", "keeps its evidence"),
            GoalTopologyWrite::new(
                vec![GoalMotivationRef::perspective(h.assignment)],
                Vec::new(),
                declared.iter().copied().map(GoalEvidenceRef::new).collect(),
            )?,
            GoalAuthorship::User,
            IdempotencyKey::new("carry-create")?,
        );
        let mut head =
            h.pg.create_goal_atomic(
                &CreateGoalAtomicRequest {
                    draft,
                    context: h.context(),
                    write_act_t: None,
                },
                &h.permit,
            )
            .await?
            .goal_id;
        for (index, transition) in [
            GoalTransitionKind::Start,
            GoalTransitionKind::Release,
            GoalTransitionKind::Start,
            GoalTransitionKind::Pause {
                pending: PendingWork::Keep,
            },
            GoalTransitionKind::Resume,
        ]
        .into_iter()
        .enumerate()
        {
            head =
                h.pg.transition_goal_atomic(
                    &TransitionGoalAtomicRequest {
                        owner: h.owner,
                        prior_goal_id: head,
                        transition,
                        authorship: GoalAuthorship::User,
                        request_id: IdempotencyKey::new(format!("carry-step-{index}"))?,
                        context: h.context(),
                        carried_remote_evidence: Vec::new(),
                    },
                    GoalEditPermit::Owner(&h.permit),
                )
                .await?
                .goal_id;
            let row = h.read(head).await?;
            assert_eq!(row.evidence, declared, "{transition:?} keeps the evidence");
            assert_eq!(
                row.motivated_by,
                vec![h.assignment],
                "{transition:?} keeps the motivations"
            );
        }
        let completion = h.evidence().await?;
        let achieved =
            h.pg.achieve_goal_atomic(
                &AchieveGoalAtomicRequest {
                    owner: h.owner,
                    prior_goal_id: head,
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new("carry-achieve")?,
                    context: h.context(),
                    evidence: vec![GoalEvidenceRef::new(completion)],
                    carried_remote_evidence: Vec::new(),
                },
                GoalEditPermit::Owner(&h.permit),
            )
            .await?;
        let row = h.read(achieved.goal_id).await?;
        let mut expected = declared.clone();
        expected.push(completion);
        assert_eq!(
            row.evidence, expected,
            "achieve adds after the kept evidence"
        );
        assert_eq!(row.motivated_by, vec![h.assignment]);
        Ok(())
    }
);
