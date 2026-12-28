//! Storage checks the live kind of local Goal evidence inside the write
//! transaction, and a read of a Goal version shows the evidence its series
//! keeps in force there (`Proxiima.Goals.evidenceDeclaration`).
#![allow(clippy::doc_markdown, clippy::too_many_lines)]

use std::sync::Arc;

use proxiima_core::storage_ports::FactIngestPort;
use proxiima_core::storage_ports::MemoryAuthoringPort;
use proxiima_core::storage_ports::MemoryReadPort;
use proxiima_core::storage_ports::{GoalWritePort, OwnerWritePermit};
use proxiima_core::test_fixtures::owner_scope_for_tests;
use proxiima_core::verbs::fact_ingest::FactWriteCommand;
use proxiima_core::verbs::goal_write::{
    AchieveGoalAtomicRequest, ChildGoalDraft, CreateGoalAtomicRequest, DecomposeGoalAtomicRequest,
    GoalAtomicContext, GoalAuthorship, GoalDraft, GoalEvidenceRef, GoalMotivationRef,
    GoalPayloadWrite, GoalState, GoalTopologyWrite, GoalTransitionKind, IdempotencyKey,
    ModifyGoalAtomicRequest, SystemOrigin, TransitionGoalAtomicRequest,
};
use proxiima_core::verbs::query::{QueryRequest, SupersessionStatus};
use proxiima_core::{DeclaredEvidence, GoalId, MemoryId};
use proxiima_core::{
    EdgeEndpoint, OwnerId, SchemaId, SchemaVersion, SpiiceRegistry, StorageError, UserId,
};
use proxiima_core::{GoalEditPermit, MemoryKind};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::create_core_db;
use proxiima_storage_pg::verbs::forget::MemoryColdStore;
use uuid::Uuid;

/// The evidence in force at one Goal version, as a read of that version
/// returns it.
async fn evidence_at(
    pg: &PgStorage,
    owner: OwnerId,
    goal: proxiima_core::GoalId,
) -> Result<Vec<proxiima_core::DeclaredEvidence>, StorageError> {
    let mut req = proxiima_core::verbs::query::QueryRequest::readable();
    req.entity_kind = Some(proxiima_core::EntityKind::Goal);
    req.goal_ids = vec![goal];
    req.limit = 1;
    let response = pg
        .query_memories(Some(&owner_scope_for_tests(&[owner])), &[owner], &req, &[])
        .await?;
    response
        .goals
        .into_iter()
        .next()
        .map(|row| row.evidence)
        .ok_or(StorageError::NotFound)
}

/// The handles of [`evidence_at`], in replay order.
async fn memories_at(
    pg: &PgStorage,
    owner: OwnerId,
    goal: proxiima_core::GoalId,
) -> Result<Vec<proxiima_core::MemoryId>, StorageError> {
    Ok(evidence_at(pg, owner, goal)
        .await?
        .into_iter()
        .map(|evidence| evidence.memory)
        .collect())
}

/// What one version's own row stores: its declared list and cleared mark.
async fn stored_row(
    pg: &PgStorage,
    goal: proxiima_core::GoalId,
) -> Result<(Vec<proxiima_core::MemoryId>, bool), Box<dyn std::error::Error>> {
    let (list, cleared): (Vec<Uuid>, bool) =
        sqlx::query_as("SELECT evidence_t, evidence_cleared FROM proxiima_core.goal WHERE t = $1")
            .bind(goal.into_inner())
            .fetch_one(pg.pool_for_tests())
            .await?;
    Ok((
        list.into_iter().map(proxiima_core::MemoryId::new).collect(),
        cleared,
    ))
}

fn draft(kind: MemoryKind) -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new(format!("d7/{}", kind.entity_kind().as_str())),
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

#[tokio::test]
async fn perspective_evidence_is_rejected_in_tx() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(e) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {e}");
    }
    let url = db_url(&db_name);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let pg = PgStorage::connect_for_tests(url.clone())
            .await?
            .with_cold(Arc::new(MemoryColdStore));
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let owner_scope = owner_scope_for_tests(&[owner]);
        let permit = OwnerWritePermit::admin_for_tests(owner);
        let fact = pg.ingest_fact_atomic(&permit, &draft(MemoryKind::Fact), None).await?;
        let mut abs = draft(MemoryKind::Abstraction);
        abs.additional_references = vec![EdgeEndpoint::memory(proxiima_core::MemoryKind::Fact, fact.memory_id)];
        let abs = pg.ingest_fact_atomic(&permit, &abs, None).await?;
        let mut perspective = draft(MemoryKind::Perspective);
        perspective.additional_references =
            vec![EdgeEndpoint::memory(proxiima_core::MemoryKind::Abstraction, abs.memory_id)];
        let perspective = pg.ingest_fact_atomic(&permit, &perspective, None).await?;
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let topology = GoalTopologyWrite::new(
            vec![GoalMotivationRef::perspective(perspective.memory_id)],
            Vec::new(),
            vec![GoalEvidenceRef::new(perspective.memory_id)],
        )?;
        let err = pg
            .create_goal_atomic(
                &CreateGoalAtomicRequest {
                    draft: GoalDraft {
                        owner,
                        schema_id: SchemaId::new("core/simple-text-v1".into()),
                        schema_version: SchemaVersion::new(1),
                        title: "d7".into(),
                        text: "d7".into(),
                        payload: Vec::new(),
                        sidecar_payload: None,
                        state: GoalState::Active,
                        topology,
                        supersedes_goal_id: None,
                        authorship: GoalAuthorship::User,
                        request_id: IdempotencyKey::new("d7-evidence")?,
                    },
                    context: GoalAtomicContext {
                        registry: &registry,
                        author_self_perspective_id: None,
                        publication: None,
                    },
                    write_act_t: None,
                }, &proxiima_core::WriteSpaces::declined(),
                &permit)
            .await
            .expect_err("Perspective evidence must fail in-tx");
        match err {
            StorageError::ConstraintViolation(msg) => {
                assert!(
                    msg.contains("Fact or Abstraction"),
                    "storage kind TOCTOU, got {msg}"
                );
            }
            other => panic!("expected ConstraintViolation, got {other:?}"),
        }

        let topology = GoalTopologyWrite::new(
            vec![GoalMotivationRef::perspective(perspective.memory_id)],
            Vec::new(),
            vec![GoalEvidenceRef::new(fact.memory_id)],
        )?;
        let valid = pg
            .create_goal_atomic(
                &CreateGoalAtomicRequest {
                    draft: GoalDraft {
                        owner,
                        schema_id: SchemaId::new("core/simple-text-v1".into()),
                        schema_version: SchemaVersion::new(1),
                        title: "d7-valid".into(),
                        text: "d7-valid".into(),
                        payload: Vec::new(),
                        sidecar_payload: None,
                        state: GoalState::Active,
                        topology,
                        supersedes_goal_id: None,
                        authorship: GoalAuthorship::User,
                        request_id: IdempotencyKey::new("d7-valid")?,
                    },
                    context: GoalAtomicContext {
                        registry: &registry,
                        author_self_perspective_id: None,
                        publication: None,
                    },
                    write_act_t: None,
                }, &proxiima_core::WriteSpaces::declined(),
                &permit)
            .await?;
        assert_eq!(
            memories_at(&pg, owner, valid.goal_id).await?,
            vec![fact.memory_id],
            "Goal read must return its exact stored evidence vector"
        );
        let foreign = OwnerId::from(UserId::new(Uuid::now_v7()));
        assert!(
            matches!(
                memories_at(&pg, foreign, valid.goal_id).await,
                Err(StorageError::NotFound)
            ),
            "another owner reads no version, and so no evidence"
        );

        let orphan = pg
            .ingest_fact_atomic(&permit, &draft(MemoryKind::Fact), None)
            .await?;
        let stale_goal = pg
            .create_goal_atomic(
                &CreateGoalAtomicRequest {
                    draft: GoalDraft {
                        owner,
                        schema_id: SchemaId::new("core/simple-text-v1".into()),
                        schema_version: SchemaVersion::new(1),
                        title: "d7-stale-evidence".into(),
                        text: "d7-stale-evidence".into(),
                        payload: Vec::new(),
                        sidecar_payload: None,
                        state: GoalState::Active,
                        topology: GoalTopologyWrite::new(
                            vec![GoalMotivationRef::perspective(perspective.memory_id)],
                            Vec::new(),
                            vec![
                                GoalEvidenceRef::new(fact.memory_id),
                                GoalEvidenceRef::new(orphan.memory_id),
                            ],
                        )?,
                        supersedes_goal_id: None,
                        authorship: GoalAuthorship::User,
                        request_id: IdempotencyKey::new("d7-stale-evidence")?,
                    },
                    context: GoalAtomicContext {
                        registry: &registry,
                        author_self_perspective_id: None,
                        publication: None,
                    },
                    write_act_t: None,
                }, &proxiima_core::WriteSpaces::declined(),
                &permit)
            .await?;
        assert_eq!(
            memories_at(&pg, owner, stale_goal.goal_id).await?,
            vec![fact.memory_id, orphan.memory_id],
            "the declared vector must retain cooled or missing positions"
        );
        MemoryAuthoringPort::forget_memory(&pg, &permit, orphan.memory_id).await?;
        // A modify that omits evidence states nothing: it neither reads nor
        // rechecks the evidence in force, so a forgotten handle there does not
        // refuse it, and the replay still lists the handle as a pointer.
        let kept = pg
            .modify_goal_atomic(
                &ModifyGoalAtomicRequest {
                    prerequisites: None,
                    motivated_by: None,
                    owner,
                    prior_goal_id: stale_goal.goal_id,
                    replacement: GoalPayloadWrite {
                        schema_id: SchemaId::new("core/simple-text-v1".into()),
                        schema_version: SchemaVersion::new(1),
                        title: "d7-stale-evidence-next".into(),
                        text: "d7-stale-evidence-next".into(),
                        payload: Vec::new(),
                        sidecar_payload: None,
                    },
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new("d7-stale-evidence-next")?,
                    context: GoalAtomicContext {
                        registry: &registry,
                        author_self_perspective_id: None,
                        publication: None,
                    },
                    evidence: None,
                }, &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&permit))
            .await?;
        assert_eq!(stored_row(&pg, kept.goal_id).await?, (Vec::new(), false));
        assert_eq!(kept.edge_count, 1, "the modify pins its motivation only");
        assert_eq!(
            memories_at(&pg, owner, kept.goal_id).await?,
            vec![fact.memory_id, orphan.memory_id],
            "the evidence in force stays, a forgotten handle as a pointer"
        );
        let _ = owner_scope;

        pg.achieve_goal_atomic(
            &AchieveGoalAtomicRequest {
                note: None,
                owner,
                prior_goal_id: valid.goal_id,
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new("d7-achieve-fact")?,
                context: GoalAtomicContext {
                    registry: &registry,
                    author_self_perspective_id: None,
                    publication: None,
                },
                evidence: vec![GoalEvidenceRef::new(fact.memory_id)],
            }, &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&permit))
        .await
        .expect("host mark-achieved must accept Fact evidence");

        let operator = GoalAuthorship::System(SystemOrigin::Operator);
        let operator_fact_topology = GoalTopologyWrite::new(
            vec![GoalMotivationRef::perspective(perspective.memory_id)],
            Vec::new(),
            vec![GoalEvidenceRef::new(fact.memory_id)],
        )?;
        let operator_fact = pg
            .create_goal_atomic(
                &CreateGoalAtomicRequest {
                    draft: GoalDraft {
                        owner,
                        schema_id: SchemaId::new("core/simple-text-v1".into()),
                        schema_version: SchemaVersion::new(1),
                        title: "d7-operator-fact".into(),
                        text: "d7-operator-fact".into(),
                        payload: Vec::new(),
                        sidecar_payload: None,
                        state: GoalState::Active,
                        topology: operator_fact_topology,
                        supersedes_goal_id: None,
                        authorship: operator.clone(),
                        request_id: IdempotencyKey::new("d7-operator-fact")?,
                    },
                    context: GoalAtomicContext {
                        registry: &registry,
                        author_self_perspective_id: None,
                        publication: None,
                    },
                    write_act_t: None,
                }, &proxiima_core::WriteSpaces::declined(),
                &permit)
            .await?;
        assert_eq!(
            memories_at(&pg, owner, operator_fact.goal_id).await?,
            vec![fact.memory_id],
            "operator-authored Goal must admit and persist Fact evidence (#513)"
        );

        let operator_abstraction_topology = GoalTopologyWrite::new(
            vec![GoalMotivationRef::perspective(perspective.memory_id)],
            Vec::new(),
            vec![GoalEvidenceRef::new(abs.memory_id)],
        )?;
        let operator_goal = pg
            .create_goal_atomic(
                &CreateGoalAtomicRequest {
                    draft: GoalDraft {
                        owner,
                        schema_id: SchemaId::new("core/simple-text-v1".into()),
                        schema_version: SchemaVersion::new(1),
                        title: "d7-operator-abstraction".into(),
                        text: "d7-operator-abstraction".into(),
                        payload: Vec::new(),
                        sidecar_payload: None,
                        state: GoalState::Active,
                        topology: operator_abstraction_topology,
                        supersedes_goal_id: None,
                        authorship: operator,
                        request_id: IdempotencyKey::new("d7-operator-abstraction")?,
                    },
                    context: GoalAtomicContext {
                        registry: &registry,
                        author_self_perspective_id: None,
                        publication: None,
                    },
                    write_act_t: None,
                }, &proxiima_core::WriteSpaces::declined(),
                &permit)
            .await?;
        assert_eq!(
            memories_at(&pg, owner, operator_goal.goal_id).await?,
            vec![abs.memory_id],
            "operator A evidence must be admitted and persisted"
        );

        pg.achieve_goal_atomic(
            &AchieveGoalAtomicRequest {
                note: None,
                owner,
                prior_goal_id: operator_goal.goal_id,
                authorship: GoalAuthorship::User,
                request_id: IdempotencyKey::new("d7-achieve-abstraction")?,
                context: GoalAtomicContext {
                    registry: &registry,
                    author_self_perspective_id: None,
                    publication: None,
                },
                evidence: vec![GoalEvidenceRef::new(abs.memory_id)],
            }, &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&permit))
        .await
        .expect("host mark-achieved must accept Abstraction evidence");

        let empty_goal = pg
            .create_goal_atomic(
                &CreateGoalAtomicRequest {
                    draft: GoalDraft {
                        owner,
                        schema_id: SchemaId::new("core/simple-text-v1".into()),
                        schema_version: SchemaVersion::new(1),
                        title: "d7-perspective-close".into(),
                        text: "d7-perspective-close".into(),
                        payload: Vec::new(),
                        sidecar_payload: None,
                        state: GoalState::Active,
                        topology: GoalTopologyWrite::new(
                            vec![GoalMotivationRef::perspective(perspective.memory_id)],
                            Vec::new(),
                            Vec::new(),
                        )?,
                        supersedes_goal_id: None,
                        authorship: GoalAuthorship::User,
                        request_id: IdempotencyKey::new("d7-perspective-close")?,
                    },
                    context: GoalAtomicContext {
                        registry: &registry,
                        author_self_perspective_id: None,
                        publication: None,
                    },
                    write_act_t: None,
                }, &proxiima_core::WriteSpaces::declined(),
                &permit)
            .await?;
        let err = pg
            .achieve_goal_atomic(
                &AchieveGoalAtomicRequest {
                    note: None,
                    owner,
                    prior_goal_id: empty_goal.goal_id,
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new("d7-achieve-perspective")?,
                    context: GoalAtomicContext {
                        registry: &registry,
                        author_self_perspective_id: None,
                        publication: None,
                    },
                    evidence: vec![GoalEvidenceRef::new(perspective.memory_id)],
                }, &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&permit))
            .await
            .expect_err("mark-achieved must reject Perspective evidence");
        assert!(
            matches!(err, StorageError::ConstraintViolation(ref message) if message.contains("Fact or Abstraction")),
            "got {err:?}"
        );

        let parent = pg
            .create_goal_atomic(
                &CreateGoalAtomicRequest {
                    draft: GoalDraft {
                        owner,
                        schema_id: SchemaId::new("core/simple-text-v1".into()),
                        schema_version: SchemaVersion::new(1),
                        title: "d7-decompose-parent".into(),
                        text: "d7-decompose-parent".into(),
                        payload: Vec::new(),
                        sidecar_payload: None,
                        state: GoalState::Active,
                        topology: GoalTopologyWrite::new(
                            vec![GoalMotivationRef::perspective(perspective.memory_id)],
                            Vec::new(),
                            vec![GoalEvidenceRef::new(fact.memory_id)],
                        )?,
                        supersedes_goal_id: None,
                        authorship: GoalAuthorship::User,
                        request_id: IdempotencyKey::new("d7-decompose-parent")?,
                    },
                    context: GoalAtomicContext {
                        registry: &registry,
                        author_self_perspective_id: None,
                        publication: None,
                    },
                    write_act_t: None,
                }, &proxiima_core::WriteSpaces::declined(),
                &permit)
            .await?;
        let decompose_err = pg
            .decompose_goal_atomic(
                &DecomposeGoalAtomicRequest {
                    owner,
                    parent_goal_id: parent.goal_id,
                    authorship: GoalAuthorship::User,
                    context: GoalAtomicContext {
                        registry: &registry,
                        author_self_perspective_id: None,
                        publication: None,
                    },
                    topology: GoalTopologyWrite::new(
                        vec![GoalMotivationRef::perspective(perspective.memory_id)],
                        Vec::new(),
                        Vec::new(),
                    )?,
                    children: proxiima_core::verbs::goal_write::ChildGoalDrafts::new(vec![
                        ChildGoalDraft {
                            prerequisites: proxiima_core::GoalPrerequisites::default(),
                            payload: GoalPayloadWrite {
                                schema_id: SchemaId::new("core/simple-text-v1".into()),
                                schema_version: SchemaVersion::new(1),
                                title: "d7-child-valid".into(),
                                text: "d7-child-valid".into(),
                                payload: Vec::new(),
                                sidecar_payload: None,
                            },
                            evidence: vec![GoalEvidenceRef::new(abs.memory_id)],
                            request_id: IdempotencyKey::new("d7-child-valid")?,
                        },
                        ChildGoalDraft {
                            prerequisites: proxiima_core::GoalPrerequisites::default(),
                            payload: GoalPayloadWrite {
                                schema_id: SchemaId::new("core/simple-text-v1".into()),
                                schema_version: SchemaVersion::new(1),
                                title: "d7-child-invalid".into(),
                                text: "d7-child-invalid".into(),
                                payload: Vec::new(),
                                sidecar_payload: None,
                            },
                            evidence: vec![GoalEvidenceRef::new(perspective.memory_id)],
                            request_id: IdempotencyKey::new("d7-child-invalid")?,
                        },
                    ]).expect("admitted children"),
                }, &proxiima_core::WriteSpaces::declined(),
                &permit)
            .await
            .expect_err("one invalid child must roll back every child insert");
        assert!(
            matches!(decompose_err, StorageError::ConstraintViolation(ref message) if message.contains("Fact or Abstraction")),
            "got {decompose_err:?}"
        );
        for request_id in ["d7-child-valid", "d7-child-invalid"] {
            let inserted: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM proxiima_core.goal WHERE request_id = $1",
            )
            .bind(request_id)
            .fetch_one(pg.pool_for_tests())
            .await?;
            assert_eq!(inserted, 0, "failed decomposition must leave no child: {request_id}");
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("evidence kind TOCTOU failed");
}

struct Fixture {
    db_name: String,
    pg: PgStorage,
    owner: OwnerId,
    permit: OwnerWritePermit,
    fact: proxiima_core::MemoryId,
    abs: proxiima_core::MemoryId,
    perspective: proxiima_core::MemoryId,
}

async fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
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
        .ingest_fact_atomic(&permit, &draft(MemoryKind::Fact), None)
        .await?;
    let mut abs = draft(MemoryKind::Abstraction);
    abs.additional_references = vec![EdgeEndpoint::memory(
        proxiima_core::MemoryKind::Fact,
        fact.memory_id,
    )];
    let abs = pg.ingest_fact_atomic(&permit, &abs, None).await?;
    let mut perspective = draft(MemoryKind::Perspective);
    perspective.additional_references = vec![EdgeEndpoint::memory(
        proxiima_core::MemoryKind::Abstraction,
        abs.memory_id,
    )];
    let perspective = pg.ingest_fact_atomic(&permit, &perspective, None).await?;
    Ok(Fixture {
        db_name,
        pg,
        owner,
        permit,
        fact: fact.memory_id,
        abs: abs.memory_id,
        perspective: perspective.memory_id,
    })
}

fn operator_authorship() -> GoalAuthorship {
    GoalAuthorship::System(SystemOrigin::Operator)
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

fn context(registry: &proxiima_core::SpiiceRegistryFrozen) -> GoalAtomicContext<'_> {
    GoalAtomicContext {
        registry,
        author_self_perspective_id: None,
        publication: None,
    }
}

impl Fixture {
    async fn create(
        &self,
        registry: &proxiima_core::SpiiceRegistryFrozen,
        key: &str,
        authorship: GoalAuthorship,
        evidence: &[proxiima_core::MemoryId],
    ) -> Result<proxiima_core::verbs::goal_write::GoalWriteOutcome, StorageError> {
        let topology = GoalTopologyWrite::new(
            vec![GoalMotivationRef::perspective(self.perspective)],
            Vec::new(),
            evidence.iter().copied().map(GoalEvidenceRef::new).collect(),
        )
        .map_err(|e| StorageError::Internal(e.to_string()))?;
        self.pg
            .create_goal_atomic(
                &CreateGoalAtomicRequest {
                    draft: GoalDraft {
                        owner: self.owner,
                        schema_id: SchemaId::new("core/simple-text-v1".into()),
                        schema_version: SchemaVersion::new(1),
                        title: key.into(),
                        text: key.into(),
                        payload: Vec::new(),
                        sidecar_payload: None,
                        state: GoalState::Active,
                        topology,
                        supersedes_goal_id: None,
                        authorship,
                        request_id: proxiima_core::verbs::goal_write::IdempotencyKey::new(key)
                            .expect("a valid key"),
                    },
                    context: context(registry),
                    write_act_t: None,
                },
                &proxiima_core::WriteSpaces::declined(),
                &self.permit,
            )
            .await
    }

    async fn modify(
        &self,
        registry: &proxiima_core::SpiiceRegistryFrozen,
        key: &str,
        prior: proxiima_core::GoalId,
        authorship: GoalAuthorship,
        evidence: Option<&[proxiima_core::MemoryId]>,
    ) -> Result<proxiima_core::verbs::goal_write::GoalWriteOutcome, StorageError> {
        self.pg
            .modify_goal_atomic(
                &ModifyGoalAtomicRequest {
                    prerequisites: None,
                    motivated_by: None,
                    owner: self.owner,
                    prior_goal_id: prior,
                    replacement: payload(key),
                    authorship,
                    request_id: IdempotencyKey::new(key)
                        .map_err(|e| StorageError::Internal(e.clone()))?,
                    context: context(registry),
                    evidence: evidence
                        .map(|ids| ids.iter().copied().map(GoalEvidenceRef::new).collect()),
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.permit),
            )
            .await
    }

    async fn evidence_of(
        &self,
        goal: proxiima_core::GoalId,
    ) -> Result<Vec<proxiima_core::MemoryId>, StorageError> {
        memories_at(&self.pg, self.owner, goal).await
    }

    async fn transition(
        &self,
        registry: &proxiima_core::SpiiceRegistryFrozen,
        key: &str,
        prior: GoalId,
        transition: GoalTransitionKind,
    ) -> Result<proxiima_core::verbs::goal_write::GoalWriteOutcome, Box<dyn std::error::Error>>
    {
        Ok(self
            .pg
            .transition_goal_atomic(
                &TransitionGoalAtomicRequest {
                    owner: self.owner,
                    prior_goal_id: prior,
                    transition,
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new(key)?,
                    context: context(registry),
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.permit),
            )
            .await?)
    }

    async fn achieve(
        &self,
        registry: &proxiima_core::SpiiceRegistryFrozen,
        key: &str,
        prior: GoalId,
        evidence: &[MemoryId],
    ) -> Result<proxiima_core::verbs::goal_write::GoalWriteOutcome, Box<dyn std::error::Error>>
    {
        Ok(self
            .pg
            .achieve_goal_atomic(
                &AchieveGoalAtomicRequest {
                    note: None,
                    owner: self.owner,
                    prior_goal_id: prior,
                    authorship: GoalAuthorship::User,
                    request_id: IdempotencyKey::new(key)?,
                    context: context(registry),
                    evidence: evidence.iter().copied().map(GoalEvidenceRef::new).collect(),
                },
                &proxiima_core::WriteSpaces::declined(),
                GoalEditPermit::Owner(&self.permit),
            )
            .await?)
    }

    async fn fact(&self) -> Result<MemoryId, StorageError> {
        Ok(self
            .pg
            .ingest_fact_atomic(&self.permit, &draft(MemoryKind::Fact), None)
            .await?
            .memory_id)
    }

    /// The current version of every series the filter keeps, read as the
    /// Goal listing reads heads.
    async fn heads(
        &self,
        filter: impl FnOnce(&mut QueryRequest),
    ) -> Result<Vec<GoalId>, StorageError> {
        let mut req = QueryRequest::readable();
        req.entity_kind = Some(proxiima_core::EntityKind::Goal);
        filter(&mut req);
        Ok(self
            .pg
            .query_memories(
                Some(&owner_scope_for_tests(&[self.owner])),
                &[self.owner],
                &req,
                &[],
            )
            .await?
            .goals
            .into_iter()
            .map(|row| row.id)
            .collect())
    }
}

fn declared(pairs: &[(MemoryId, GoalId)]) -> Vec<DeclaredEvidence> {
    pairs
        .iter()
        .map(|(memory, declared_by)| DeclaredEvidence {
            memory: *memory,
            declared_by: *declared_by,
        })
        .collect()
}

/// #513 F2: operator modify (explicit, and omitted over Fact evidence in
/// force) and operator decompose admit Fact evidence, alone or mixed with an
/// Abstraction.
#[tokio::test]
async fn operator_modify_and_decompose_accept_fact_evidence() {
    let fx = fixture().await.expect("fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let (fact, abs) = (fx.fact, fx.abs);

        // (a) explicit replacement [fact] over an operator head with [abs].
        let head = fx
            .create(&registry, "f2-op-abs", operator_authorship(), &[abs])
            .await?;
        let modified = fx
            .modify(
                &registry,
                "f2-op-mod-fact",
                head.goal_id,
                operator_authorship(),
                Some(&[fact]),
            )
            .await?;
        assert_eq!(
            fx.evidence_of(modified.goal_id).await?,
            vec![fact],
            "explicit"
        );

        // (b) kept: operator modify with evidence omitted over a
        // user-authored head citing [fact] stores nothing and keeps it in force.
        let user_head = fx
            .create(&registry, "f2-user-fact", GoalAuthorship::User, &[fact])
            .await?;
        let kept = fx
            .modify(
                &registry,
                "f2-op-mod-carried",
                user_head.goal_id,
                operator_authorship(),
                None,
            )
            .await?;
        assert_eq!(fx.evidence_of(kept.goal_id).await?, vec![fact], "kept");
        assert_eq!(stored_row(&fx.pg, kept.goal_id).await?, (Vec::new(), false));
        let cleared = fx
            .modify(
                &registry,
                "op-mod-clear-evidence",
                kept.goal_id,
                operator_authorship(),
                Some(&[]),
            )
            .await?;
        assert_eq!(fx.evidence_of(cleared.goal_id).await?, Vec::new());
        assert_eq!(
            stored_row(&fx.pg, cleared.goal_id).await?,
            (Vec::new(), true)
        );

        // (c) operator decompose with children [fact] and [fact, abs].
        let parent = fx
            .create(&registry, "f2-parent", GoalAuthorship::User, &[fact])
            .await?;
        let child = |key: &str,
                     evidence: Vec<proxiima_core::MemoryId>|
         -> Result<ChildGoalDraft, Box<dyn std::error::Error>> {
            Ok(ChildGoalDraft {
                prerequisites: proxiima_core::GoalPrerequisites::default(),
                payload: payload(key),
                evidence: evidence.into_iter().map(GoalEvidenceRef::new).collect(),
                request_id: IdempotencyKey::new(key)?,
            })
        };
        let outcome = fx
            .pg
            .decompose_goal_atomic(
                &DecomposeGoalAtomicRequest {
                    owner: fx.owner,
                    parent_goal_id: parent.goal_id,
                    authorship: operator_authorship(),
                    context: context(&registry),
                    topology: GoalTopologyWrite::new(
                        vec![GoalMotivationRef::perspective(fx.perspective)],
                        Vec::new(),
                        Vec::new(),
                    )?,
                    children: proxiima_core::verbs::goal_write::ChildGoalDrafts::new(vec![
                        child("f2-child-fact", vec![fact])?,
                        child("f2-child-mixed", vec![fact, abs])?,
                    ])
                    .expect("admitted children"),
                },
                &proxiima_core::WriteSpaces::declined(),
                &fx.permit,
            )
            .await?;
        let children: Vec<_> = outcome.children.iter().map(|c| c.outcome.goal_id).collect();
        assert_eq!(children.len(), 2, "two children");
        assert_eq!(
            fx.evidence_of(children[0]).await?,
            vec![fact],
            "child [fact]"
        );
        assert_eq!(
            fx.evidence_of(children[1]).await?,
            vec![fact, abs],
            "child [fact, abs]"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&fx.db_name).await;
    result.expect("operator Fact evidence on modify and decompose");
}

/// Supplied evidence still follows the in-transaction kind rule when omitted
/// and empty evidence are allowed (#524).
#[tokio::test]
async fn operator_perspective_evidence_is_refused() {
    let fx = fixture().await.expect("fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let constraint = |result: Result<_, StorageError>, what: &str| -> String {
            match result {
                Err(StorageError::ConstraintViolation(message)) => message,
                Err(other) => panic!("{what}: expected ConstraintViolation, got {other:?}"),
                Ok(_) => panic!("{what}: accepted"),
            }
        };
        let head = fx
            .create(&registry, "f7-op-abs", operator_authorship(), &[fx.abs])
            .await?;
        let message = constraint(
            fx.modify(
                &registry,
                "f7-op-mod-persp",
                head.goal_id,
                operator_authorship(),
                Some(&[fx.perspective]),
            )
            .await,
            "operator modify with a Perspective",
        );
        assert_eq!(message, "evidence must be Fact or Abstraction");

        Ok(())
    }
    .await;
    let _ = drop_db(&fx.db_name).await;
    result.expect("operator Perspective evidence refused");
}

/// #524: absent assignment and empty evidence remain valid through later
/// writes, including the prior-goal reload and the decomposition parent check.
// `Proxiima.Goals.mayDeclareEvidence`.
#[tokio::test]
async fn unassigned_operator_goals_allow_empty_evidence_through_successors() {
    let fx = fixture().await.expect("fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let create = CreateGoalAtomicRequest {
            draft: GoalDraft::active_from_payload_write(
                fx.owner,
                payload("unassigned goal"),
                GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())?,
                operator_authorship(),
                IdempotencyKey::new("unassigned-create")?,
            ),
            context: context(&registry),
            write_act_t: None,
        };
        let created = fx
            .pg
            .create_goal_atomic(&create, &proxiima_core::WriteSpaces::declined(), &fx.permit)
            .await?;
        assert_eq!(created.edge_count, 0);
        let mut versions = vec![created.goal_id];
        let modified = fx
            .modify(
                &registry,
                "unassigned-modify",
                created.goal_id,
                operator_authorship(),
                None,
            )
            .await?;
        assert_eq!(modified.edge_count, 0);
        versions.push(modified.goal_id);
        let decomposed = fx
            .pg
            .decompose_goal_atomic(
                &DecomposeGoalAtomicRequest {
                    owner: fx.owner,
                    parent_goal_id: modified.goal_id,
                    authorship: operator_authorship(),
                    context: context(&registry),
                    topology: GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new())?,
                    children: proxiima_core::verbs::goal_write::ChildGoalDrafts::new(vec![
                        ChildGoalDraft {
                            prerequisites: proxiima_core::GoalPrerequisites::default(),
                            payload: payload("unassigned child"),
                            evidence: Vec::new(),
                            request_id: IdempotencyKey::new("unassigned-child")?,
                        },
                    ])
                    .expect("admitted children"),
                },
                &proxiima_core::WriteSpaces::declined(),
                &fx.permit,
            )
            .await?;
        assert_eq!(decomposed.children.len(), 1);
        let child = &decomposed.children[0].outcome;
        assert_eq!(child.edge_count, 1, "the child names its parent dependency");
        versions.push(child.goal_id);
        for (index, prior) in [child.goal_id, modified.goal_id].into_iter().enumerate() {
            let achieved = fx
                .pg
                .achieve_goal_atomic(
                    &AchieveGoalAtomicRequest {
                        note: None,
                        owner: fx.owner,
                        prior_goal_id: prior,
                        authorship: operator_authorship(),
                        request_id: IdempotencyKey::new(format!("unassigned-achieve-{index}"))?,
                        context: context(&registry),
                        evidence: Vec::new(),
                    },
                    &proxiima_core::WriteSpaces::declined(),
                    GoalEditPermit::Owner(&fx.permit),
                )
                .await?;
            versions.push(achieved.goal_id);
        }
        let ids: Vec<_> = versions.iter().map(|id| id.into_inner()).collect();
        let valid_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.goal
              WHERE t = ANY($1) AND assignment_t IS NULL AND evidence_t = '{}'::uuid[]",
        )
        .bind(&ids)
        .fetch_one(fx.pg.pool_for_tests())
        .await?;
        assert_eq!(usize::try_from(valid_count)?, versions.len());
        let replay = fx
            .pg
            .create_goal_atomic(&create, &proxiima_core::WriteSpaces::declined(), &fx.permit)
            .await?;
        assert_eq!(replay.goal_id, created.goal_id);
        assert_eq!(replay.edge_count, 0);
        assert!(replay.idempotent_replay);
        Ok(())
    }
    .await;
    let _ = drop_db(&fx.db_name).await;
    result.expect("unassigned goals allow optional evidence throughout their lifecycle");
}

/// #526: only a read of another store's memory, witnessed by the other-stores
/// service, lets a Goal name it; a bare foreign id is a memory this store does
/// not hold, as for any unknown id.
#[tokio::test]
async fn evidence_of_another_store_without_a_read_is_refused() {
    let fx = fixture().await.expect("fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let foreign = proxiima_core::MemoryId::new(proxiima_core::new_memory_uuid(7));
        let refused = fx
            .create(&registry, "g526-foreign", operator_authorship(), &[foreign])
            .await;
        match refused {
            Err(StorageError::ConstraintViolation(message)) => assert_eq!(
                message,
                proxiima_core::verbs::goal_write::EVIDENCE_DOES_NOT_EXIST
            ),
            other => panic!("expected ConstraintViolation, got {other:?}"),
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&fx.db_name).await;
    result.expect("foreign evidence without a read refused");
}

/// C1 (`Causa.lifecycle_change_neither_drops_nor_copies_evidence`): a started
/// Goal's head reads both handles its set declared, each declared by the set,
/// while the start row itself stores none.
#[tokio::test]
async fn a_started_goal_reads_the_evidence_its_set_declared() {
    let fx = fixture().await.expect("fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let set = fx
            .create(
                &registry,
                "c1-set",
                GoalAuthorship::User,
                &[fx.fact, fx.abs],
            )
            .await?;
        let started = fx
            .transition(
                &registry,
                "c1-start",
                set.goal_id,
                GoalTransitionKind::Start,
            )
            .await?;
        assert_eq!(fx.heads(|_| {}).await?, vec![started.goal_id]);
        assert_eq!(
            evidence_at(&fx.pg, fx.owner, started.goal_id).await?,
            declared(&[(fx.fact, set.goal_id), (fx.abs, set.goal_id)]),
            "the head keeps the evidence its set declared"
        );
        assert_eq!(
            stored_row(&fx.pg, started.goal_id).await?,
            (Vec::new(), false),
            "the start row copies nothing"
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&fx.db_name).await;
    result.expect("C1");
}

/// C2: the Goal evidence filters, heads only, find an InProgress head from a
/// handle only its first version declared.
#[tokio::test]
async fn the_evidence_filters_find_a_head_from_its_first_version() {
    let fx = fixture().await.expect("fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let set = fx
            .create(&registry, "c2-set", GoalAuthorship::User, &[fx.fact])
            .await?;
        let started = fx
            .transition(
                &registry,
                "c2-start",
                set.goal_id,
                GoalTransitionKind::Start,
            )
            .await?;
        let other = fx
            .create(&registry, "c2-other", GoalAuthorship::User, &[fx.abs])
            .await?;
        assert_eq!(
            fx.heads(|req| req.evidence_contains = Some(fx.fact))
                .await?,
            vec![started.goal_id],
            "evidence_contains"
        );
        assert_eq!(
            fx.heads(|req| req.goal_memory_pins = vec![fx.fact]).await?,
            vec![started.goal_id],
            "goal_memory_pins"
        );
        assert_eq!(
            fx.heads(|req| req.evidence_contains = Some(fx.abs)).await?,
            vec![other.goal_id]
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&fx.db_name).await;
    result.expect("C2");
}

/// R1: a modify that supplies a list revises the evidence; one that omits it
/// keeps the evidence in force; one that supplies `[]` clears it, and a later
/// achieve appends to the empty list.
#[tokio::test]
async fn modify_revises_keeps_or_clears_and_achieve_appends() {
    let fx = fixture().await.expect("fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let completion = fx.fact().await?;
        let set = fx
            .create(&registry, "r1-set", GoalAuthorship::User, &[fx.fact])
            .await?;
        let revised = fx
            .modify(
                &registry,
                "r1-revise",
                set.goal_id,
                GoalAuthorship::User,
                Some(&[fx.abs]),
            )
            .await?;
        assert_eq!(
            evidence_at(&fx.pg, fx.owner, revised.goal_id).await?,
            declared(&[(fx.abs, revised.goal_id)])
        );
        let kept = fx
            .modify(
                &registry,
                "r1-keep",
                revised.goal_id,
                GoalAuthorship::User,
                None,
            )
            .await?;
        assert_eq!(
            evidence_at(&fx.pg, fx.owner, kept.goal_id).await?,
            declared(&[(fx.abs, revised.goal_id)]),
            "an omitted list keeps the evidence in force, declared by the revision"
        );
        assert_eq!(stored_row(&fx.pg, kept.goal_id).await?, (Vec::new(), false));
        let cleared = fx
            .modify(
                &registry,
                "r1-clear",
                kept.goal_id,
                GoalAuthorship::User,
                Some(&[]),
            )
            .await?;
        assert_eq!(
            evidence_at(&fx.pg, fx.owner, cleared.goal_id).await?,
            Vec::new()
        );
        assert_eq!(
            stored_row(&fx.pg, cleared.goal_id).await?,
            (Vec::new(), true)
        );
        let achieved = fx
            .achieve(&registry, "r1-achieve", cleared.goal_id, &[completion])
            .await?;
        assert_eq!(
            evidence_at(&fx.pg, fx.owner, achieved.goal_id).await?,
            declared(&[(completion, achieved.goal_id)])
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&fx.db_name).await;
    result.expect("R1");
}

/// R2: a read of version N shows the replay of its series up to N, for every
/// N of a six-version series.
#[tokio::test]
async fn each_version_reads_the_replay_up_to_it() {
    let fx = fixture().await.expect("fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let (a, b) = (fx.fact, fx.abs);
        let c = fx.fact().await?;
        let set = fx
            .create(&registry, "r2-set", GoalAuthorship::User, &[a, b])
            .await?;
        let started = fx
            .transition(
                &registry,
                "r2-start",
                set.goal_id,
                GoalTransitionKind::Start,
            )
            .await?;
        let modified = fx
            .modify(
                &registry,
                "r2-modify",
                started.goal_id,
                GoalAuthorship::User,
                Some(&[c]),
            )
            .await?;
        let paused = fx
            .transition(
                &registry,
                "r2-pause",
                modified.goal_id,
                GoalTransitionKind::Pause {
                    pending: proxiima_core::PendingWork::Keep,
                    reason: proxiima_core::PauseReason::new("waiting")?,
                },
            )
            .await?;
        let resumed = fx
            .transition(
                &registry,
                "r2-resume",
                paused.goal_id,
                GoalTransitionKind::Resume,
            )
            .await?;
        let achieved = fx
            .achieve(&registry, "r2-achieve", resumed.goal_id, &[a])
            .await?;
        let expected = [
            (set.goal_id, declared(&[(a, set.goal_id), (b, set.goal_id)])),
            (
                started.goal_id,
                declared(&[(a, set.goal_id), (b, set.goal_id)]),
            ),
            (modified.goal_id, declared(&[(c, modified.goal_id)])),
            (paused.goal_id, declared(&[(c, modified.goal_id)])),
            (resumed.goal_id, declared(&[(c, modified.goal_id)])),
            (
                achieved.goal_id,
                declared(&[(c, modified.goal_id), (a, achieved.goal_id)]),
            ),
        ];
        let mut req = QueryRequest::readable();
        req.entity_kind = Some(proxiima_core::EntityKind::Goal);
        req.goal_ids = expected.iter().map(|(id, _)| *id).collect();
        req.supersession = SupersessionStatus::IncludeSuperseded;
        let rows = fx
            .pg
            .query_memories(
                Some(&owner_scope_for_tests(&[fx.owner])),
                &[fx.owner],
                &req,
                &[],
            )
            .await?
            .goals;
        assert_eq!(rows.len(), expected.len());
        for (id, evidence) in expected {
            let row = rows.iter().find(|row| row.id == id).ok_or("version read")?;
            assert_eq!(row.evidence, evidence, "version {id:?}");
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&fx.db_name).await;
    result.expect("R2");
}

/// Write one raw Goal version through the low-level writer, as a store
/// before the replay wrote it.
async fn write_raw(
    fx: &Fixture,
    handle: Option<Uuid>,
    key: &str,
    state: GoalState,
    evidence: &[MemoryId],
    cleared: bool,
) -> Result<proxiima_storage_pg::verbs::goal_timeseries::GoalWriteOutcome, Box<dyn std::error::Error>>
{
    let close_fact_t = if matches!(state, GoalState::Achieved | GoalState::Abandoned) {
        Some(fx.fact().await?.into_inner())
    } else {
        None
    };
    let mut tx = fx.pg.pool_for_tests().begin().await?;
    let outcome = proxiima_storage_pg::verbs::goal_timeseries::write_goal(
        &mut tx,
        &fx.owner,
        proxiima_storage_pg::test_fixtures::writer(),
        &proxiima_storage_pg::verbs::goal_timeseries::GoalWriteCommand {
            prerequisite_handles: Vec::new(),
            handle,
            schema_id: "core/task-v1".into(),
            title: key.into(),
            text: None,
            state,
            request_id: proxiima_storage_pg::test_fixtures::goal_request_key(key),
            close_fact_t,
            motivated_by: Vec::new(),
            dependency_t: Vec::new(),
            evidence_t: evidence.iter().map(|id| id.into_inner()).collect(),
            evidence_cleared: cleared,
            mint_write_act: false,
            write_act_t: None,
            parent_handle: None,
        },
        fx.pg.store_number(),
    )
    .await;
    match outcome {
        Ok(outcome) => {
            tx.commit().await?;
            Ok(outcome)
        }
        Err(err) => Err(err.into()),
    }
}

/// R3, rows as the store wrote them before the replay: set `[a, b]`, start
/// `{}`, a modify that omitted evidence after it (which copied the empty
/// start row) `{}`, achieve `[c]`. The replay restores `[a, b, c]` with no
/// row rewritten. And the table refuses a cleared mark beside a list.
#[tokio::test]
async fn rows_written_before_the_replay_read_their_evidence_back() {
    let fx = fixture().await.expect("fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let (a, b) = (fx.fact, fx.abs);
        let c = fx.fact().await?;
        let set = write_raw(&fx, None, "r3-set", GoalState::Active, &[a, b], false).await?;
        let handle = Some(set.handle);
        write_raw(&fx, handle, "r3-start", GoalState::InProgress, &[], false).await?;
        write_raw(&fx, handle, "r3-modify", GoalState::InProgress, &[], false).await?;
        let achieved =
            write_raw(&fx, handle, "r3-achieve", GoalState::Achieved, &[c], false).await?;
        let set_id = GoalId::new(set.t);
        let achieved_id = GoalId::new(achieved.t);
        assert_eq!(fx.heads(|_| {}).await?, vec![achieved_id]);
        assert_eq!(
            evidence_at(&fx.pg, fx.owner, achieved_id).await?,
            declared(&[(a, set_id), (b, set_id), (c, achieved_id)]),
        );

        let other = write_raw(&fx, None, "r3-other", GoalState::Active, &[], false).await?;
        let refused = write_raw(
            &fx,
            Some(other.handle),
            "r3-cleared-with-list",
            GoalState::Active,
            &[a],
            true,
        )
        .await;
        assert!(
            refused.is_err(),
            "the table refuses a cleared mark beside a list"
        );
        let versions: i64 =
            sqlx::query_scalar("SELECT count(*) FROM proxiima_core.goal WHERE handle = $1")
                .bind(other.handle)
                .fetch_one(fx.pg.pool_for_tests())
                .await?;
        assert_eq!(versions, 1);
        Ok(())
    }
    .await;
    let _ = drop_db(&fx.db_name).await;
    result.expect("R3");
}

/// One version of a ledger-generated series: its state, the row its change
/// stores, and the replay a read of it shows with the index of the version
/// that declared each handle.
#[derive(serde::Deserialize)]
struct LedgerVersion(String, Vec<u8>, bool, Vec<u8>, Vec<usize>);

#[derive(serde::Deserialize)]
struct LedgerSeries {
    series: Vec<Vec<LedgerVersion>>,
}

/// R3 from the ledger: every series `lean/scripts/EvidenceReplaySeries.lean`
/// generates from `Causa.replayEvidence`, `Causa.storedRow` and
/// `Proxiima.Goals.lifecycle` is written as rows, and
/// `proxiima_core.goal_evidence_in_force` must give, at every version, the
/// ledger's replay with the declaring versions. A head-only read, which shows
/// a version's own row as `main` did before the replay, must not.
#[tokio::test]
async fn ledger_series_replay_through_the_evidence_fold() {
    let fx = fixture().await.expect("fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let ledger: LedgerSeries =
            serde_json::from_str(include_str!("../golden/evidence_replay_series.json"))?;
        let memories = [fx.fact().await?, fx.fact().await?, fx.fact().await?];
        let memory = |handle: u8| memories[usize::from(handle) - 1].into_inner();
        let (mut heads, mut handles, mut ts, mut states, mut lists, mut cleared, mut closes) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut expected = Vec::new();
        for series in &ledger.series {
            let handle = proxiima_core::new_memory_uuid(fx.pg.store_number());
            let mut versions = Vec::new();
            for version in series {
                // The process-wide generator mints in order, as a series' versions are.
                let t = proxiima_core::new_memory_uuid(fx.pg.store_number());
                versions.push(t);
                let LedgerVersion(state, list, mark, replay, declared_by) = version;
                handles.push(handle);
                ts.push(t);
                states.push(state.clone());
                lists.push(serde_json::to_string(
                    &list.iter().map(|id| memory(*id)).collect::<Vec<_>>(),
                )?);
                cleared.push(*mark);
                closes.push(if matches!(state.as_str(), "Achieved" | "Abandoned") {
                    Some(fx.fact().await?.into_inner())
                } else {
                    None
                });
                expected.push((
                    t,
                    replay.iter().map(|id| memory(*id)).collect::<Vec<_>>(),
                    declared_by.iter().map(|index| versions[*index]).collect::<Vec<_>>(),
                    list.iter().map(|id| memory(*id)).collect::<Vec<_>>(),
                ));
            }
            heads.push((handle, versions[0]));
        }
        let pool = fx.pg.pool_for_tests();
        let mut tx = pool.begin().await?;
        // Raw INSERT on purpose: thousands of generated rows, each the row a
        // change stores, where the writer would mint one version at a time.
        sqlx::query(
            "INSERT INTO proxiima_core.goal_head (handle, schema_id, owner_id, t)
             SELECT h, 'core/task-v1', $3, t FROM unnest($1::uuid[], $2::uuid[]) AS x(h, t)",
        )
        .bind(heads.iter().map(|(handle, _)| *handle).collect::<Vec<_>>())
        .bind(heads.iter().map(|(_, t)| *t).collect::<Vec<_>>())
        .bind(fx.owner.into_inner())
        .execute(tx.as_mut())
        .await?;
        sqlx::query(
            "INSERT INTO proxiima_core.goal
                 (handle, t, owner_id, schema_id, title, state, request_id, close_fact_t,
                  evidence_t, evidence_cleared, \"by\")
             SELECT x.h, x.t, $7, 'core/task-v1', 'ledger series', x.state::proxiima_core.goal_state,
                    x.t::text, x.close,
                    ARRAY(SELECT jsonb_array_elements_text(x.list::jsonb)::uuid), x.cleared,
                    '00000000-0000-0000-0000-000000000509'::uuid
               FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::text[], $5::boolean[], $6::uuid[])
                    WITH ORDINALITY AS x(h, t, state, list, cleared, close, n)
              ORDER BY x.n",
        )
        .bind(&handles)
        .bind(&ts)
        .bind(&states)
        .bind(&lists)
        .bind(&cleared)
        .bind(&closes)
        .bind(fx.owner.into_inner())
        .execute(tx.as_mut())
        .await?;
        let read: Vec<(Uuid, Vec<Uuid>, Vec<Uuid>)> = sqlx::query_as(
            "SELECT g.t,
                    COALESCE((SELECT array_agg(e.memory_t ORDER BY e.ordinal)
                                FROM proxiima_core.goal_evidence_in_force(g.handle, g.t) e), '{}'),
                    COALESCE((SELECT array_agg(e.declared_by ORDER BY e.ordinal)
                                FROM proxiima_core.goal_evidence_in_force(g.handle, g.t) e), '{}')
               FROM proxiima_core.goal g WHERE g.owner_id = $1",
        )
        .bind(fx.owner.into_inner())
        .fetch_all(tx.as_mut())
        .await?;
        tx.rollback().await?;
        let read: std::collections::HashMap<_, _> = read
            .into_iter()
            .map(|(t, memories, declared_by)| (t, (memories, declared_by)))
            .collect();
        assert_eq!(read.len(), expected.len());
        let (mut fold_misses, mut head_only_misses) = (0, 0);
        for (t, replay, declared_by, own_row) in &expected {
            let (memories, declarers) = &read[t];
            if (memories, declarers) != (replay, declared_by) {
                fold_misses += 1;
            }
            // The control: a read of the version's own row.
            if own_row != replay {
                head_only_misses += 1;
            }
        }
        assert_eq!(
            (ledger.series.len(), expected.len()),
            (1578, 6180),
            "the generated series"
        );
        assert_eq!(fold_misses, 0, "the fold leaves the ledger's replay");
        assert!(
            head_only_misses > 0,
            "the head-only control must miss the ledger's replay"
        );
        eprintln!("ledger replay: {} versions, fold 0 misses, head-only {head_only_misses} misses", expected.len());
        Ok(())
    }
    .await;
    let _ = drop_db(&fx.db_name).await;
    result.expect("ledger series replay");
}

/// The most loops any scan of `goal` ran in an `EXPLAIN (ANALYZE, FORMAT JSON)` plan.
fn goal_scan_loops(plan: &serde_json::Value) -> i64 {
    match plan {
        serde_json::Value::Array(nodes) => nodes.iter().map(goal_scan_loops).max().unwrap_or(0),
        serde_json::Value::Object(node) => {
            let own = if node
                .get("Relation Name")
                .and_then(serde_json::Value::as_str)
                == Some("goal")
            {
                node.get("Actual Loops")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0)
            } else {
                0
            };
            node.values()
                .map(goal_scan_loops)
                .max()
                .unwrap_or(0)
                .max(own)
        }
        _ => 0,
    }
}

/// R5: the evidence filters replay only the series one of whose rows
/// declared the handle. Those candidates are materialized before any row is
/// replayed, so over many heads the fold runs for the candidate alone; with
/// the replay pushed onto every head, scans of `goal` would loop once per head.
#[tokio::test]
async fn the_evidence_filters_replay_only_their_candidates() {
    const HEADS: usize = 120;
    let fx = fixture().await.expect("fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        for index in 0..HEADS {
            write_raw(
                &fx,
                None,
                &format!("r5-other-{index}"),
                GoalState::Active,
                &[fx.abs],
                false,
            )
            .await?;
        }
        let set = fx
            .create(&registry, "r5-set", GoalAuthorship::User, &[fx.fact])
            .await?;
        let started = fx
            .transition(
                &registry,
                "r5-start",
                set.goal_id,
                GoalTransitionKind::Start,
            )
            .await?;
        sqlx::query("ANALYZE proxiima_core.goal, proxiima_core.goal_head")
            .execute(fx.pg.pool_for_tests())
            .await?;
        let mut by_evidence = QueryRequest::readable();
        by_evidence.entity_kind = Some(proxiima_core::EntityKind::Goal);
        by_evidence.evidence_contains = Some(fx.fact);
        let mut by_pins = QueryRequest::readable();
        by_pins.entity_kind = Some(proxiima_core::EntityKind::Goal);
        by_pins.goal_memory_pins = vec![fx.fact];
        for (label, req, pins) in [("evidence", by_evidence, false), ("pins", by_pins, true)] {
            let sql = proxiima_storage_pg::verbs::query::goal_page_sql_for_tests(&req);
            assert!(
                sql.as_str()
                    .starts_with("WITH evidence_candidates_2 AS MATERIALIZED ("),
                "{label}: {}",
                sql.as_str()
            );
            let mut explained = proxiima_core::SqlText::new("EXPLAIN (ANALYZE, FORMAT JSON) ");
            explained.push_text(&sql);
            let mut tx = proxiima_storage_pg::begin_owner_transaction(
                fx.pg.pool_for_tests(),
                &owner_scope_for_tests(&[fx.owner]),
            )
            .await?;
            let query = sqlx::query(explained).bind(vec![fx.owner.into_inner()]);
            let query = if pins {
                query.bind(vec![fx.fact.into_inner()])
            } else {
                query.bind(fx.fact.into_inner())
            };
            let row = query.fetch_one(tx.as_mut()).await?;
            tx.rollback().await?;
            let plan: serde_json::Value = sqlx::Row::try_get(&row, 0)?;
            let loops = goal_scan_loops(&plan);
            assert!(
                loops <= 3,
                "{label}: a scan of goal looped {loops} times over {HEADS} heads; plan: {plan}"
            );
            assert_eq!(
                fx.heads(|filter| *filter = req.clone()).await?,
                vec![started.goal_id],
                "{label}"
            );
        }
        Ok(())
    }
    .await;
    let _ = drop_db(&fx.db_name).await;
    result.expect("R5");
}

/// The rows an `EXPLAIN (ANALYZE, FORMAT JSON)` plan reports for its scan of
/// the materialized CTE `name`; `None` when the plan has no such scan.
fn cte_scan_rows(plan: &serde_json::Value, name: &str) -> Option<f64> {
    match plan {
        serde_json::Value::Array(nodes) => nodes.iter().find_map(|node| cte_scan_rows(node, name)),
        serde_json::Value::Object(node) => {
            if node.get("Node Type").and_then(serde_json::Value::as_str) == Some("CTE Scan")
                && node.get("CTE Name").and_then(serde_json::Value::as_str) == Some(name)
            {
                return node.get("Actual Rows").and_then(serde_json::Value::as_f64);
            }
            node.values().find_map(|child| cte_scan_rows(child, name))
        }
        _ => None,
    }
}

/// R5, surroundings: the Goal heads around a memory replay only the series
/// one of whose rows declared it. Those candidates are materialized before
/// the fold, so the plan scans the `evidence_candidates` CTE and that scan
/// yields the one declaring series, not the 120 heads.
///
/// The no-fence control: with the Memory branch of `goal_evidence_branch`
/// restored to the unfenced `(SELECT DISTINCT c.handle ...) cand` subquery,
/// the plan has no `evidence_candidates` scan and the test fails on
/// `cte_scan_rows`. The plan needs no join method disabled to show it: the
/// fence is the CTE node itself, which an unfenced plan cannot contain. (A
/// loop count of `goal` scans does not tell the two apart: the unfenced plan
/// reports one loop either way.)
#[tokio::test]
async fn memory_surroundings_replay_only_their_goal_candidates() {
    const HEADS: usize = 120;
    let fx = fixture().await.expect("fixture");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
        for index in 0..HEADS {
            write_raw(
                &fx,
                None,
                &format!("r5s-other-{index}"),
                GoalState::Active,
                &[fx.abs],
                false,
            )
            .await?;
        }
        let set = fx
            .create(&registry, "r5s-set", GoalAuthorship::User, &[fx.fact])
            .await?;
        let started = fx
            .transition(
                &registry,
                "r5s-start",
                set.goal_id,
                GoalTransitionKind::Start,
            )
            .await?;
        sqlx::query("ANALYZE proxiima_core.goal, proxiima_core.goal_head")
            .execute(fx.pg.pool_for_tests())
            .await?;
        let star = proxiima_core::verbs::query::PinStar::Version(proxiima_core::EntityRef::Memory(
            fx.fact,
        ));
        let sql = proxiima_storage_pg::verbs::query::surrounding_pins_sql_for_tests(star);
        let mut explained = proxiima_core::SqlText::new("EXPLAIN (ANALYZE, FORMAT JSON) ");
        explained.push_text(&sql);
        let mut tx = proxiima_storage_pg::begin_owner_transaction(
            fx.pg.pool_for_tests(),
            &owner_scope_for_tests(&[fx.owner]),
        )
        .await?;
        let row = sqlx::query(explained)
            .bind(fx.fact.into_inner())
            .bind(vec![fx.owner.into_inner()])
            .bind(0_i64)
            .bind(100_i64)
            .fetch_one(tx.as_mut())
            .await?;
        tx.rollback().await?;
        let plan: serde_json::Value = sqlx::Row::try_get(&row, 0)?;
        assert_eq!(
            cte_scan_rows(&plan, "evidence_candidates"),
            Some(1.0),
            "the fold must run over the one fenced candidate, not the {HEADS} heads; plan: {plan}"
        );
        let pins = fx
            .pg
            .surrounding_pins(
                Some(&owner_scope_for_tests(&[fx.owner])),
                &[fx.owner],
                star,
                0,
                100,
            )
            .await?;
        let evidence: Vec<_> = pins
            .iter()
            .filter(|pin| pin.field == "evidence_t")
            .collect();
        assert_eq!(evidence.len(), 1, "{pins:?}");
        assert_eq!(
            evidence[0].source,
            proxiima_core::EntityRef::Goal(started.goal_id)
        );
        Ok(())
    }
    .await;
    let _ = drop_db(&fx.db_name).await;
    result.expect("R5 surroundings");
}
