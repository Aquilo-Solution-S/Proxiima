use super::*;
use proxiima_core::GoalTopologyWrite;
use proxiima_core::verbs::goal_write::GoalState;
use serde_json::{Value, json};

fn topology() -> GoalTopologyWrite {
    GoalTopologyWrite::new(Vec::new(), Vec::new(), Vec::new()).expect("empty topology")
}

fn payload() -> ReplayPayload {
    ReplayPayload {
        schema_id: "test/schema-v1".to_owned(),
        schema_version: 1,
        title: "title".to_owned(),
        text: "text".to_owned(),
        payload: vec![1, 2, 3],
        sidecar: None,
    }
}

fn serialized<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("replay declaration serializes")
}

fn replacement() -> GoalPayloadWrite {
    GoalPayloadWrite::from_payload(
        "replacement title",
        "replacement text",
        proxiima_core::TaskGoalV1 {
            due_at: Some(time::OffsetDateTime::UNIX_EPOCH),
            priority: Some(proxiima_core::TaskPriority::High),
        },
    )
    .expect("replacement payload")
}

fn rewrite_identity(raw: Value) -> Value {
    rewrite_goal_replay(
        raw,
        Some(&replacement()),
        &|id| Ok(id),
        &|id| Ok(id),
        &|id| Ok(id),
    )
    .expect("rewrite")
}

#[test]
fn rewrite_roundtrips_all_goal_replay_verbs_and_replaces_payload_slots() {
    let id = uuid::Uuid::from_u128(1);
    let declarations = [
        serialized(&ReplayDeclaration {
            version: 1,
            command: ReplayCommand::Create(CreateBody {
                draft: ReplayDraft {
                    schema_id: "old/schema".into(),
                    schema_version: 1,
                    title: "old".into(),
                    text: "old".into(),
                    payload: vec![0],
                    sidecar: None,
                    state: ReplayGoalState(GoalState::Active),
                    topology: ReplayTopology {
                        motivated_by: vec![ReplayMotivationRef { perspective_id: id }],
                        dependencies: vec![ReplayDependencyRef { goal_id: id }],
                        evidence: vec![ReplayEvidenceRef { memory_id: id }],
                        prerequisites: vec![id],
                        follows: Some(id),
                    },
                    supersedes_goal_id: Some(id),
                    authorship: "user",
                },
            }),
        }),
        serialized(&ReplayDeclaration {
            version: 3,
            command: ReplayCommand::Transition(TransitionBody {
                prior_goal_id: id,
                transition: ReplayTransitionKind(GoalTransitionKind::Pause {
                    pending: proxiima_core::PendingWork::Keep,
                    reason: proxiima_core::PauseReason::new("blocked").expect("valid reason"),
                }),
                next_state: ReplayGoalState(GoalState::Paused),
                authorship: "user",
                pending: Some(ReplayPendingWork(proxiima_core::PendingWork::Keep)),
                reason: Some(proxiima_core::PauseReason::new("blocked").expect("valid reason")),
                note: None,
            }),
        }),
        serialized(&ReplayDeclaration {
            version: 1,
            command: ReplayCommand::Achieve(PriorAuthorshipBody {
                prior_goal_id: id,
                authorship: "user",
                evidence: Some(vec![ReplayEvidenceRef { memory_id: id }]),
                note: Some(proxiima_core::GoalNote::new("shipped").expect("valid note")),
            }),
        }),
        serialized(&ReplayDeclaration {
            version: 2,
            command: ReplayCommand::Modify(ModifyBody {
                prior_goal_id: id,
                replacement: payload(),
                authorship: "user",
                evidence: Some(vec![ReplayEvidenceRef { memory_id: id }]),
                motivated_by: Some(vec![ReplayMotivationRef { perspective_id: id }]),
                prerequisites: Some(vec![id]),
            }),
        }),
        serialized(&ReplayDeclaration {
            version: 2,
            command: ReplayCommand::DecomposeChild(DecomposeChildBody {
                parent_goal_id: id,
                authorship: "user",
                topology: (&topology()).into(),
                child_index: 0,
                batch: vec!["child".to_owned()],
                payload: payload(),
                evidence: vec![ReplayEvidenceRef { memory_id: id }],
                prerequisites: vec![id],
            }),
        }),
    ];
    for raw in declarations {
        let rewritten = rewrite_identity(raw.clone());
        let reparsed: StoredReplayDeclaration =
            serde_json::from_value(rewritten.clone()).expect("rewritten v1 declaration");
        assert_eq!(
            u64::from(reparsed.version),
            raw["version"].as_u64().expect("version")
        );
        assert_eq!(rewritten["version"], raw["version"]);
        assert_eq!(rewritten["verb"], raw["verb"]);
        if raw["verb"] == "transition" || raw["verb"] == "achieve" {
            assert_eq!(rewritten, raw);
        }
    }
}

/// A declared prerequisite follows its series to where the evolution moves
/// it, and only through the series map: a memory or version map leaves it.
/// Two series merged into one stay once, in the first one's place, as the
/// rewritten row stores them.
#[test]
fn rewrite_moves_declared_prerequisites_with_their_series() {
    let id = uuid::Uuid::from_u128(1);
    let moved = uuid::Uuid::from_u128(2);
    let between = uuid::Uuid::from_u128(3);
    let merged = uuid::Uuid::from_u128(4);
    let declared = vec![id, between, merged];
    let mut create = topology();
    create = create.with_prerequisites(
        proxiima_core::GoalPrerequisites::new(
            declared
                .iter()
                .copied()
                .map(proxiima_core::GoalHandle::new)
                .collect(),
        )
        .expect("three prerequisites"),
    );
    let declarations = [
        (
            serialized(&ReplayDeclaration {
                version: 1,
                command: ReplayCommand::Create(CreateBody {
                    draft: ReplayDraft {
                        schema_id: "old/schema".into(),
                        schema_version: 1,
                        title: "old".into(),
                        text: "old".into(),
                        payload: vec![0],
                        sidecar: None,
                        state: ReplayGoalState(GoalState::Active),
                        topology: (&create).into(),
                        supersedes_goal_id: None,
                        authorship: "user",
                    },
                }),
            }),
            "/draft/topology/prerequisites",
        ),
        (
            serialized(&ReplayDeclaration {
                version: 2,
                command: ReplayCommand::Modify(ModifyBody {
                    prior_goal_id: id,
                    replacement: payload(),
                    authorship: "user",
                    evidence: None,
                    motivated_by: None,
                    prerequisites: Some(declared.clone()),
                }),
            }),
            "/prerequisites",
        ),
        (
            serialized(&ReplayDeclaration {
                version: 2,
                command: ReplayCommand::DecomposeChild(DecomposeChildBody {
                    parent_goal_id: id,
                    authorship: "user",
                    topology: (&topology()).into(),
                    child_index: 0,
                    batch: vec!["child".to_owned()],
                    payload: payload(),
                    evidence: Vec::new(),
                    prerequisites: declared.clone(),
                }),
            }),
            "/prerequisites",
        ),
    ];
    for (raw, at) in declarations {
        let rewritten =
            rewrite_goal_replay(raw.clone(), None, &|id| Ok(id), &|id| Ok(id), &|series| {
                Ok(if series == id || series == merged {
                    moved
                } else {
                    series
                })
            })
            .expect("rewrite");
        assert_eq!(
            rewritten.pointer(at),
            Some(&json!([moved, between])),
            "{raw}"
        );
        let kept = rewrite_goal_replay(raw, None, &|_| Ok(moved), &|_| Ok(moved), &|id| Ok(id))
            .expect("rewrite");
        assert_eq!(kept.pointer(at), Some(&json!(declared)));
    }
}

#[test]
fn rewrite_refuses_unknown_version_and_closed_values() {
    let base = json!({
        "version": 3,
        "verb": "transition",
        "prior_goal_id": uuid::Uuid::from_u128(1),
        "transition": "resume",
        "next_state": "Active",
        "authorship": "user"
    });
    for (field, value) in [
        ("version", json!(4)),
        ("transition", json!("unknown")),
        ("next_state", json!("Unknown")),
        ("authorship", json!("robot")),
        ("pending", json!("later")),
        ("reason", json!("   ")),
        ("unexpected", json!(true)),
    ] {
        let mut raw = base.clone();
        raw[field] = value;
        assert!(
            rewrite_goal_replay(
                raw,
                Some(&replacement()),
                &|id| Ok(id),
                &|id| Ok(id),
                &|id| Ok(id)
            )
            .is_err(),
            "{field}"
        );
    }
}

#[test]
fn rewrite_keeps_an_earlier_release_declaration_as_stored() {
    let raw = json!({
        "version": 1,
        "verb": "decompose_child",
        "parent_goal_id": uuid::Uuid::from_u128(1),
        "child_index": 0
    });
    let failing = |_| Err(internal("an earlier release's ids are not mapped"));
    assert_eq!(
        rewrite_goal_replay(
            raw.clone(),
            Some(&replacement()),
            &failing,
            &failing,
            &failing
        )
        .expect("kept"),
        raw
    );
}

#[test]
fn rewrite_refuses_unknown_sidecar_kind() {
    let raw = json!({
        "version": 2,
        "verb": "modify",
        "prior_goal_id": uuid::Uuid::from_u128(1),
        "replacement": {
            "schema_id": "old/schema", "schema_version": 1,
            "title": "old", "text": "old", "payload": [0],
            "sidecar": {
                "kind": "Unknown", "schema_id": "old/schema",
                "schema_version": 1, "payload": {}
            }
        },
        "authorship": "user", "evidence": null, "motivated_by": null
    });
    assert!(
        rewrite_goal_replay(
            raw,
            Some(&replacement()),
            &|id| Ok(id),
            &|id| Ok(id),
            &|id| Ok(id)
        )
        .is_err()
    );
}

#[test]
fn rewrite_propagates_mapping_refusal() {
    let id = uuid::Uuid::from_u128(1);
    let raw = serialized(&ReplayDeclaration {
        version: 3,
        command: ReplayCommand::Transition(TransitionBody {
            prior_goal_id: id,
            transition: ReplayTransitionKind(GoalTransitionKind::Resume),
            next_state: ReplayGoalState(GoalState::Active),
            authorship: "user",
            pending: None,
            reason: None,
            note: None,
        }),
    });
    let result = rewrite_goal_replay(
        raw,
        Some(&replacement()),
        &|_| Err(internal("memory map refused")),
        &|_| Err(internal("goal map refused")),
        &|_| Err(internal("series map refused")),
    );
    assert!(result.is_err());
}

#[test]
fn typed_draft_projection_preserves_nested_v1_declarations() {
    use proxiima_core::{GoalDependencyRef, GoalEvidenceRef, GoalMotivationRef, MemoryId};

    let id = uuid::Uuid::from_u128(1);
    let payload = proxiima_core::TaskGoalV1 {
        due_at: Some(time::OffsetDateTime::UNIX_EPOCH),
        priority: Some(proxiima_core::TaskPriority::High),
    };
    let encoded = GoalPayloadWrite::from_payload("title", "text", payload.clone()).unwrap();
    let topology = GoalTopologyWrite::new(
        vec![GoalMotivationRef::perspective(MemoryId::new(id))],
        vec![GoalDependencyRef::new(GoalId::new(id))],
        vec![GoalEvidenceRef::new(MemoryId::new(id))],
    )
    .unwrap();
    let draft = GoalDraft::active_from_payload_write(
        OwnerId::new(id),
        encoded,
        topology,
        GoalAuthorship::User,
        IdempotencyKey::new("replay-projection").unwrap(),
    );
    let legacy = json!({
        "schema_id": draft.schema_id.as_str(),
        "schema_version": draft.schema_version.into_inner(),
        "title": draft.title,
        "text": draft.text,
        "payload": draft.payload,
        "sidecar": {
            "kind": "Goal",
            "schema_id": draft.schema_id.as_str(),
            "schema_version": draft.schema_version.into_inner(),
            "payload": payload,
        },
        "state": draft.state,
        "topology": draft.topology,
        "supersedes_goal_id": null,
        "authorship": "user",
    });
    assert_eq!(serialized(&draft_declaration(&draft).unwrap()), legacy);
}

#[test]
fn create_declaration_preserves_the_versioned_wire_shape() {
    let create = ReplayDeclaration {
        version: 1,
        command: ReplayCommand::Create(CreateBody {
            draft: ReplayDraft {
                schema_id: "test/schema-v1".to_owned(),
                schema_version: 1,
                title: "title".to_owned(),
                text: "text".to_owned(),
                payload: vec![1, 2, 3],
                sidecar: None,
                state: ReplayGoalState(GoalState::Active),
                topology: (&topology()).into(),
                supersedes_goal_id: None,
                authorship: "user",
            },
        }),
    };
    assert_eq!(
        serialized(&create),
        json!({
            "version": 1,
            "verb": "create",
            "draft": {
                "schema_id": "test/schema-v1",
                "schema_version": 1,
                "title": "title",
                "text": "text",
                "payload": [1, 2, 3],
                "sidecar": null,
                "state": "Active",
                "topology": {"motivated_by": [], "dependencies": [], "evidence": []},
                "supersedes_goal_id": null,
                "authorship": "user"
            }
        })
    );
}

#[test]
fn transition_declaration_preserves_the_versioned_wire_shape() {
    let id = uuid::Uuid::from_u128(1);
    let reason = proxiima_core::PauseReason::new("waiting on upstream").expect("valid reason");
    let pause = ReplayDeclaration {
        version: 3,
        command: ReplayCommand::Transition(TransitionBody {
            prior_goal_id: id,
            transition: ReplayTransitionKind(GoalTransitionKind::Pause {
                pending: proxiima_core::PendingWork::Keep,
                reason: reason.clone(),
            }),
            next_state: ReplayGoalState(GoalState::Paused),
            authorship: "system_tool",
            pending: Some(ReplayPendingWork(proxiima_core::PendingWork::Keep)),
            reason: Some(reason),
            note: None,
        }),
    };
    assert_eq!(
        serialized(&pause),
        json!({
            "version": 3,
            "verb": "transition",
            "prior_goal_id": id,
            "transition": "pause",
            "next_state": "Paused",
            "authorship": "system_tool",
            "pending": "keep",
            "reason": "waiting on upstream"
        })
    );

    let resume = ReplayDeclaration {
        version: 3,
        command: ReplayCommand::Transition(TransitionBody {
            prior_goal_id: id,
            transition: ReplayTransitionKind(GoalTransitionKind::Resume),
            next_state: ReplayGoalState(GoalState::Active),
            authorship: "external",
            pending: None,
            reason: None,
            note: None,
        }),
    };
    assert_eq!(
        serialized(&resume),
        json!({
            "version": 3,
            "verb": "transition",
            "prior_goal_id": id,
            "transition": "resume",
            "next_state": "Active",
            "authorship": "external"
        })
    );

    let start = ReplayDeclaration {
        version: 3,
        command: ReplayCommand::Transition(TransitionBody {
            prior_goal_id: id,
            transition: ReplayTransitionKind(GoalTransitionKind::Start),
            next_state: ReplayGoalState(GoalState::InProgress),
            authorship: "user",
            pending: None,
            reason: None,
            note: None,
        }),
    };
    assert_eq!(
        serialized(&start),
        json!({
            "version": 3,
            "verb": "transition",
            "prior_goal_id": id,
            "transition": "start",
            "next_state": "InProgress",
            "authorship": "user"
        })
    );

    let release = ReplayDeclaration {
        version: 3,
        command: ReplayCommand::Transition(TransitionBody {
            prior_goal_id: id,
            transition: ReplayTransitionKind(GoalTransitionKind::Release),
            next_state: ReplayGoalState(GoalState::Active),
            authorship: "external",
            pending: None,
            reason: None,
            note: None,
        }),
    };
    assert_ne!(
        serialized(&resume),
        serialized(&release),
        "resume and release share Active as next_state and must not collide on replay"
    );
}

#[test]
fn achieve_declaration_preserves_the_versioned_wire_shape() {
    let id = uuid::Uuid::from_u128(1);
    let achieve = ReplayDeclaration {
        version: 1,
        command: ReplayCommand::Achieve(PriorAuthorshipBody {
            prior_goal_id: id,
            authorship: "user",
            evidence: Some(Vec::new()),
            note: None,
        }),
    };
    assert_eq!(
        serialized(&achieve),
        json!({
            "version": 1,
            "verb": "achieve",
            "prior_goal_id": id,
            "authorship": "user",
            "evidence": []
        })
    );
    // A note is declared beside the evidence, never in it, and only when
    // given: a declaration without one keeps the bytes above.
    let noted = ReplayDeclaration {
        version: 1,
        command: ReplayCommand::Achieve(PriorAuthorshipBody {
            prior_goal_id: id,
            authorship: "user",
            evidence: Some(Vec::new()),
            note: Some(proxiima_core::GoalNote::new(" shipped ").expect("valid note")),
        }),
    };
    assert_eq!(serialized(&noted)["note"], json!("shipped"));
    assert_eq!(serialized(&noted)["evidence"], json!([]));
}

/// A followed series follows its series to where the evolution moves it,
/// through the series map alone, as the row's `follows_handle` does.
#[test]
fn rewrite_moves_a_followed_series_with_its_series() {
    let id = uuid::Uuid::from_u128(1);
    let moved = uuid::Uuid::from_u128(2);
    let create = topology().with_follows(Some(proxiima_core::GoalHandle::new(id)));
    let raw = serialized(&ReplayDeclaration {
        version: 1,
        command: ReplayCommand::Create(CreateBody {
            draft: ReplayDraft {
                schema_id: "old/schema".into(),
                schema_version: 1,
                title: "old".into(),
                text: "old".into(),
                payload: vec![0],
                sidecar: None,
                state: ReplayGoalState(GoalState::Active),
                topology: (&create).into(),
                supersedes_goal_id: None,
                authorship: "user",
            },
        }),
    });
    assert_eq!(raw.pointer("/draft/topology/follows"), Some(&json!(id)));
    let rewritten = rewrite_goal_replay(raw.clone(), None, &|id| Ok(id), &|id| Ok(id), &|series| {
        Ok(if series == id { moved } else { series })
    })
    .expect("rewrite");
    assert_eq!(
        rewritten.pointer("/draft/topology/follows"),
        Some(&json!(moved))
    );
    let kept = rewrite_goal_replay(raw, None, &|_| Ok(moved), &|_| Ok(moved), &|id| Ok(id))
        .expect("rewrite");
    assert_eq!(kept.pointer("/draft/topology/follows"), Some(&json!(id)));
    // A set that follows none declares no `follows`, as an earlier release's did.
    let plain = serialized(&ReplayTopology::from(&topology()));
    assert!(plain.get("follows").is_none());
}

#[test]
fn modify_declaration_preserves_the_versioned_wire_shape() {
    let id = uuid::Uuid::from_u128(1);
    let modify = ReplayDeclaration {
        version: 2,
        command: ReplayCommand::Modify(ModifyBody {
            prior_goal_id: id,
            replacement: payload(),
            authorship: "user",
            evidence: None,
            motivated_by: None,
            prerequisites: None,
        }),
    };
    assert_eq!(
        serialized(&modify),
        json!({
            "version": 2,
            "verb": "modify",
            "prior_goal_id": id,
            "replacement": {
                "schema_id": "test/schema-v1",
                "schema_version": 1,
                "title": "title",
                "text": "text",
                "payload": [1, 2, 3],
                "sidecar": null
            },
            "authorship": "user",
            "evidence": null,
            "motivated_by": null
        })
    );
}

#[test]
fn decompose_child_declaration_preserves_the_versioned_wire_shape() {
    let id = uuid::Uuid::from_u128(1);
    let child = ReplayDeclaration {
        version: 2,
        command: ReplayCommand::DecomposeChild(DecomposeChildBody {
            parent_goal_id: id,
            authorship: "user",
            topology: (&topology()).into(),
            child_index: 0,
            batch: vec!["child".to_owned()],
            payload: payload(),
            evidence: Vec::new(),
            prerequisites: Vec::new(),
        }),
    };
    assert_eq!(
        serialized(&child),
        json!({
            "version": 2,
            "verb": "decompose_child",
            "parent_goal_id": id,
            "authorship": "user",
            "topology": {"motivated_by": [], "dependencies": [], "evidence": []},
            "child_index": 0,
            "batch": ["child"],
            "payload": {
                "schema_id": "test/schema-v1",
                "schema_version": 1,
                "title": "title",
                "text": "text",
                "payload": [1, 2, 3],
                "sidecar": null
            },
            "evidence": []
        })
    );
}

/// A host sidecar whose durable object lists the same fields in either order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OrderedGoal {
    first: u8,
    second: u8,
    #[serde(skip)]
    reversed: bool,
}

impl proxiima_core::GoalPayload for OrderedGoal {
    const SCHEMA_ID: &'static str = "test/ordered-goal-v1";
    const SCHEMA_VERSION: u32 = 1;

    fn goal_key(&self) -> Vec<u8> {
        proxiima_core::PayloadKeyBuilder::new(Self::SCHEMA_ID, Self::SCHEMA_VERSION).finish()
    }
}

impl proxiima_core::PayloadProjection for OrderedGoal {
    const KEY_FIELDS: &'static [proxiima_core::KeyField<Self>] = &[];

    fn display(&self) -> proxiima_core::PayloadDisplay {
        proxiima_core::PayloadDisplay::default()
    }

    fn durable(&self) -> Result<proxiima_core::DurablePayload, String> {
        let mut builder = proxiima_core::DurablePayloadBuilder::new();
        if self.reversed {
            builder.field("second", &self.second)?;
            builder.field("first", &self.first)?;
        } else {
            builder.field("first", &self.first)?;
            builder.field("second", &self.second)?;
        }
        Ok(builder.finish())
    }
}

/// `Proxiima.Goals.decomposeReplay`: a retry whose sidecar objects list their
/// fields in another order declares the same batch, as PostgreSQL compares it.
#[test]
fn a_batch_declaration_holds_across_sidecar_field_order() {
    let registry = proxiima_core::SpiiceRegistry::new().freeze_or_panic_for_tests();
    let request = |reversed: bool| DecomposeGoalAtomicRequest {
        owner: OwnerId::new(uuid::Uuid::from_u128(1)),
        parent_goal_id: GoalId::new(uuid::Uuid::from_u128(2)),
        authorship: GoalAuthorship::User,
        context: proxiima_core::verbs::goal_write::GoalAtomicContext {
            registry: &registry,
            author_self_perspective_id: None,
            publication: None,
        },
        topology: topology(),
        children: proxiima_core::verbs::goal_write::ChildGoalDrafts::new(
            ["one", "two"]
                .into_iter()
                .map(|key| ChildGoalDraft {
                    prerequisites: proxiima_core::GoalPrerequisites::default(),
                    payload: GoalPayloadWrite::from_payload(
                        key,
                        "text",
                        OrderedGoal {
                            first: 1,
                            second: 2,
                            reversed,
                        },
                    )
                    .expect("child payload"),
                    evidence: Vec::new(),
                    request_id: IdempotencyKey::new(key).expect("child key"),
                })
                .collect(),
        )
        .expect("admitted children"),
    };
    let declare = |reversed| {
        decompose_replay_declarations(&request(reversed))
            .expect("declarations")
            .iter()
            .map(|declaration| serde_json::to_string(declaration).expect("serialize"))
            .collect::<Vec<_>>()
    };
    let (straight, reversed) = (declare(false), declare(true));
    assert_ne!(
        straight, reversed,
        "the two retries spell their objects differently"
    );
    for (straight, reversed) in straight.iter().zip(&reversed) {
        assert_eq!(
            serde_json::from_str::<Value>(straight).expect("json"),
            serde_json::from_str::<Value>(reversed).expect("json"),
            "an object's field order is no part of the identity"
        );
    }
}
