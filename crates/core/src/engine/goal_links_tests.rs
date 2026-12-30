//! A Goal's links hold at the heads the caller's read returns.

use std::sync::Arc;

use crate::engine::storage_port_tests::ReadOnlyFake;
use crate::verbs::query::{GoalLink, GoalLinkRows, GoalRow};
use crate::{GoalHandle, OwnerId};

/// The head `id` of series `handle`, owned by `owner`.
fn head(owner: OwnerId, handle: u128, id: u128) -> GoalRow {
    GoalRow {
        handle: uuid::Uuid::from_u128(handle),
        id: crate::GoalId::new(uuid::Uuid::from_u128(id)),
        schema_id: crate::SchemaId::new("core/goal-v1".into()),
        owner,
        writer: crate::WriterAttribution {
            by: owner.into_inner(),
            via: None,
        },
        title: "goal".into(),
        text: None,
        state: crate::verbs::goal_write::GoalState::Active,
        dependency_goal_ids: Vec::new(),
        historical_assignment: None,
        motivated_by: Vec::new(),
        evidence: Vec::new(),
        parent_handle: None,
        prerequisites: Vec::new(),
        readiness: crate::GoalReadiness::Ready,
        follows: None,
        change: crate::GoalRevisionChange::Unrecorded,
        completion: crate::GoalCompletion::undecided(),
        set_at: time::OffsetDateTime::UNIX_EPOCH,
        changed_at: time::OffsetDateTime::UNIX_EPOCH,
    }
}

/// Storage named every candidate while it linked the Goal; by the time the
/// caller's read returns the heads, one dependent was edited to wait on
/// another Goal, one follow-up and one child were rewritten without the link,
/// and one candidate is unseen. Each link the answer names holds at the head
/// it returns, and an unseen series stays out.
#[tokio::test]
async fn a_link_is_named_only_at_a_head_that_still_holds_it() {
    let owner = OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
    let goal = uuid::Uuid::from_u128(1);
    let named = GoalHandle::new(goal);
    let other = GoalHandle::new(uuid::Uuid::from_u128(2));
    let with = |mut row: GoalRow, edit: &dyn Fn(&mut GoalRow)| {
        edit(&mut row);
        row
    };
    let heads = vec![
        with(head(owner, 10, 110), &|row| {
            row.prerequisites = vec![other, named];
        }),
        with(head(owner, 11, 111), &|row| row.prerequisites = vec![other]),
        with(head(owner, 20, 120), &|row| row.follows = Some(named)),
        with(head(owner, 21, 121), &|row| row.follows = Some(other)),
        with(head(owner, 30, 130), &|row| row.parent_handle = Some(goal)),
        with(head(owner, 31, 131), &|row| {
            row.parent_handle = Some(other.into_inner());
        }),
    ];
    let unseen = uuid::Uuid::from_u128(12);
    // Storage named every candidate while it still linked the Goal; the
    // reads return the heads written since, as under a concurrent edit.
    let read = Arc::new(ReadOnlyFake {
        goal_links: GoalLinkRows {
            children: vec![uuid::Uuid::from_u128(30), uuid::Uuid::from_u128(31)],
            work: Vec::new(),
            dependents: vec![uuid::Uuid::from_u128(10), uuid::Uuid::from_u128(11), unseen],
            follow_ups: vec![uuid::Uuid::from_u128(20), uuid::Uuid::from_u128(21)],
        },
        goals: heads,
        ..ReadOnlyFake::default()
    });
    let engine = crate::Engine::new_or_panic_for_tests(
        crate::SpiiceRegistry::new().freeze_or_panic_for_tests(),
        crate::StoragePorts::rejecting_with_memory_read(read),
    );
    let authz = crate::AuthzContext::for_subject_with_role(
        owner.as_user(),
        [],
        crate::AuthPath::HostBearer,
    );
    let links = engine
        .row_reader(&authz)
        .await
        .expect("reader")
        .goal_links(goal)
        .await
        .expect("links");
    let link = |handle, head| GoalLink {
        kind: crate::EntityKind::Goal,
        handle: uuid::Uuid::from_u128(handle),
        head: uuid::Uuid::from_u128(head),
    };
    assert_eq!(links.dependents, [link(10, 110)]);
    assert_eq!(links.follow_ups, [link(20, 120)]);
    assert_eq!(links.children, [link(30, 130)]);
}
