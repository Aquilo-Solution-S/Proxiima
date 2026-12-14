use super::{Naming, fact_draft, goal_create_payload};
use crate::engine::goal_write::GoalCreatePayloadWriteRequest;
use crate::verbs::fact_ingest::FactWriteCommand;
use crate::verbs::goal_write::{
    GoalAuthorship, GoalDependencyRef, GoalMotivationRef, GoalPayloadWrite, GoalTopologyWrite,
    IdempotencyKey,
};
use crate::{GoalId, MemoryId, OwnerId, SchemaId, SchemaVersion, UserId};

fn memory() -> MemoryId {
    MemoryId::new(crate::new_memory_uuid(0))
}

fn fact() -> FactWriteCommand {
    FactWriteCommand {
        schema_id: SchemaId::new("test/naming-fact".to_string()),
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
        kind: crate::MemoryKind::Fact,
        request: None,
    }
}

fn goal(topology: GoalTopologyWrite) -> GoalCreatePayloadWriteRequest {
    GoalCreatePayloadWriteRequest {
        owner: OwnerId::from(UserId::new(uuid::Uuid::now_v7())),
        topology,
        payload: GoalPayloadWrite {
            schema_id: SchemaId::new("test/naming-goal".to_string()),
            schema_version: SchemaVersion::new(1),
            title: "Goal".into(),
            text: "Goal".into(),
            payload: Vec::new(),
            sidecar_payload: None,
        },
        request_id: IdempotencyKey::new("naming").expect("key"),
        authorship: GoalAuthorship::User,
        author_self_perspective_id: None,
    }
}

fn topology(
    motivated_by: Vec<GoalMotivationRef>,
    dependencies: Vec<GoalDependencyRef>,
) -> GoalTopologyWrite {
    GoalTopologyWrite::new(motivated_by, dependencies, Vec::new()).expect("topology")
}

/// `Proxiima.Authentication.SystemPower`'s `cite`: a Fact draft that only
/// creates its entry names nothing committed, and each field that picks an
/// existing series or names a committed object does.
#[test]
fn a_fact_draft_names_committed_state_by_its_series_and_pins() {
    assert_eq!(fact_draft(&fact(), false), Naming::NewEntries);
    assert_eq!(
        fact_draft(&fact(), true),
        Naming::Committed,
        "a natural key"
    );
    let named = [
        (
            "a handle",
            FactWriteCommand {
                handle: Some(uuid::Uuid::now_v7()),
                ..fact()
            },
        ),
        (
            "a pin",
            FactWriteCommand {
                refs: vec![uuid::Uuid::now_v7()],
                ..fact()
            },
        ),
        (
            "a blob",
            FactWriteCommand {
                blob_id: Some(uuid::Uuid::now_v7()),
                ..fact()
            },
        ),
    ];
    for (field, draft) in named {
        assert_eq!(fact_draft(&draft, false), Naming::Committed, "{field}");
    }
}

/// A Goal create names committed state by what it rests on, save what the
/// same unit wrote.
#[test]
fn a_goal_create_names_what_its_unit_did_not_write() {
    let perspective = memory();
    let motivated = goal(topology(
        vec![GoalMotivationRef::perspective(perspective)],
        Vec::new(),
    ));
    assert_eq!(
        goal_create_payload(&goal(topology(Vec::new(), Vec::new())), &[]),
        Naming::NewEntries
    );
    assert_eq!(goal_create_payload(&motivated, &[]), Naming::Committed);
    assert_eq!(
        goal_create_payload(&motivated, &[perspective]),
        Naming::NewEntries
    );
    let dependent = goal(topology(
        vec![GoalMotivationRef::perspective(perspective)],
        vec![GoalDependencyRef::new(GoalId::new(uuid::Uuid::now_v7()))],
    ));
    assert_eq!(
        goal_create_payload(&dependent, &[perspective]),
        Naming::Committed,
        "a dependency"
    );
    let authored = GoalCreatePayloadWriteRequest {
        author_self_perspective_id: Some(memory()),
        ..goal(topology(Vec::new(), Vec::new()))
    };
    assert_eq!(
        goal_create_payload(&authored, &[]),
        Naming::Committed,
        "an author Perspective"
    );
}
