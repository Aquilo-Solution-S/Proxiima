//! A Spiice schema's `NotTransferable` is refused where its `enforced_by`
//! says: by the engine, and by the storage transfer for a caller that skips
//! the engine. The sealed stamp shares the stamp sidecar, whose rows follow a
//! transfer, so only the schema's declaration keeps it with its owner.

use crate::example_engine;

use example_engine::{ExampleEngine, storage_over};
use proxiima::SpiiceBundle as _;
use proxiima::spiice::SpiiceRegistry;
use proxiima::{FactPayload, FactWrite};
use proxiima_core::error::ErrorCode;
use proxiima_core::owner_inverse::OwnerSurfaces;
use proxiima_core::storage_ports::{OwnerTransferPort, OwnerWritePermit};
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::{
    AuthPath, AuthzContext, EntityId, GroupId, MemoryId, MemoryKind, OwnerId, Role, StorageError,
    UserId,
};
use proxiima_example::{ExampleSpiice, SealedStampV1, StampV1};
use uuid::Uuid;

const MEMORY_OWNER_SQL: &str = "SELECT owner_id FROM proxiima_core.memory WHERE t = $1";
const HEAD_OWNER_SQL: &str = "SELECT owner_id FROM proxiima_core.memory_head WHERE t = $1";
const STAMP_OWNER_SQL: &str = "SELECT owner_id FROM proxiima_example.stamp_v1 WHERE t = $1";

/// A sealed stamp written by `author` under their own owner, and the group a
/// transfer would name.
struct Sealed {
    author: UserId,
    source: OwnerId,
    destination: OwnerId,
    memory_id: MemoryId,
}

async fn remember_sealed_as(
    harness: &ExampleEngine,
    write_authz: &AuthzContext,
    owner: OwnerId,
) -> MemoryId {
    let sealed = SealedStampV1 {
        mark: "sealed-mark".to_owned(),
    };
    harness
        .engine
        .ingest_fact(
            write_authz,
            FactWrite::new(owner, SealedStampV1::SCHEMA_ID, &sealed),
        )
        .await
        .expect("the sealed stamp is remembered")
        .memory_id
}

async fn remember_sealed(harness: &ExampleEngine) -> Sealed {
    let author = UserId::new(Uuid::now_v7());
    let source = OwnerId::from(author);
    let write_authz =
        authenticated_context(AuthzContext::for_subject(author, AuthPath::HostBearer));
    Sealed {
        author,
        source,
        destination: OwnerId::from(GroupId::new(Uuid::now_v7())),
        memory_id: remember_sealed_as(harness, &write_authz, source).await,
    }
}

/// The owner of every row a transfer would re-home: the memory, its head and
/// the shared stamp sidecar row.
async fn rehomed_row_owners(harness: &ExampleEngine, memory_id: MemoryId) -> [Uuid; 3] {
    let t = memory_id.into_inner();
    let mut owners = [Uuid::nil(); 3];
    for (owner, sql) in owners
        .iter_mut()
        .zip([MEMORY_OWNER_SQL, HEAD_OWNER_SQL, STAMP_OWNER_SQL])
    {
        *owner = sqlx::query_scalar(sql)
            .bind(t)
            .fetch_one(&harness.pool)
            .await
            .unwrap_or_else(|err| panic!("{sql}: {err}"));
    }
    owners
}

async fn assert_stays_with_source(harness: &ExampleEngine, sealed: &Sealed) {
    assert_eq!(
        rehomed_row_owners(harness, sealed.memory_id).await,
        [sealed.source.into_inner(); 3]
    );
}

#[tokio::test]
async fn the_engine_refuses_a_sealed_stamp_with_the_schemas_reason() {
    let harness = ExampleEngine::new("proxiima_not_transferable_engine", |_| {}).await;
    let sealed = remember_sealed(&harness).await;
    let transfer_authz = authenticated_context(AuthzContext::for_subject_with_role(
        sealed.author,
        [(sealed.destination, Role::admin())],
        AuthPath::HostBearer,
    ));

    let err = harness
        .engine
        .transfer_to_owner(
            &transfer_authz,
            EntityId::Memory(sealed.memory_id),
            sealed.destination,
        )
        .await
        .expect_err("a NotTransferable schema's memory does not transfer");

    // Storage would refuse too, as `Internal`; the engine's own typed
    // refusal is what answers first.
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(
        err.message.contains("proxiima-example/sealed-stamp-v1")
            && err.message.contains("a sealed stamp cannot change owner"),
        "the refusal names the schema and its declared reason: {}",
        err.message
    );
    assert_stays_with_source(&harness, &sealed).await;
}

#[tokio::test]
async fn the_storage_transfer_refuses_a_sealed_stamp_without_the_engine() {
    let harness = ExampleEngine::new("proxiima_not_transferable_storage", |_| {}).await;
    let sealed = remember_sealed(&harness).await;
    let mut registry = SpiiceRegistry::new();
    ExampleSpiice::register(&mut registry).expect("the example spiice registers");
    let registry = registry.freeze_or_panic_for_tests();
    let pg = storage_over(
        harness.db.runtime_url(),
        harness.db.platform_url(),
        &registry,
    )
    .await;
    let permit =
        OwnerWritePermit::transfer_for_tests(sealed.source, MemoryKind::Fact, sealed.destination);

    let err = pg
        .transfer_to_owner(
            &permit,
            EntityId::Memory(sealed.memory_id),
            sealed.destination,
            &OwnerSurfaces::for_registry(&registry),
            &proxiima_core::WriteSpaces::declined(),
        )
        .await
        .expect_err("the backstop refuses a caller that skips the engine");

    assert!(
        matches!(&err, StorageError::ConstraintViolation(message)
            if message.contains("proxiima-example/sealed-stamp-v1")
                && message.contains("a sealed stamp cannot change owner")),
        "the backstop refuses with the schema's declared reason: {err:?}"
    );
    assert_stays_with_source(&harness, &sealed).await;
}

#[tokio::test]
async fn a_caller_who_may_not_manage_the_destination_is_not_told_the_schema() {
    let harness = ExampleEngine::new("proxiima_not_transferable_forbidden", |_| {}).await;
    let sealed = remember_sealed(&harness).await;
    let no_destination_role = authenticated_context(AuthzContext::for_subject(
        sealed.author,
        AuthPath::HostBearer,
    ));

    let err = harness
        .engine
        .transfer_to_owner(
            &no_destination_role,
            EntityId::Memory(sealed.memory_id),
            sealed.destination,
        )
        .await
        .expect_err("the destination did not consent");

    assert_eq!(err.code, ErrorCode::Forbidden);
    assert!(
        !err.message.contains("sealed-stamp"),
        "the refusal names no schema: {}",
        err.message
    );
}

#[tokio::test]
async fn a_caller_who_may_not_manage_the_source_is_not_told_the_schema() {
    let harness = ExampleEngine::new("proxiima_not_transferable_viewer", |_| {}).await;
    let writer = UserId::new(Uuid::now_v7());
    let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let destination = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let write_authz = authenticated_context(AuthzContext::for_subject_with_role(
        writer,
        [(group, Role::admin())],
        AuthPath::HostBearer,
    ));
    // The writer's admin role is stored membership, re-read at commit.
    proxiima::testkit::store_sealed_memberships(&harness.pool, &write_authz)
        .await
        .expect("the writer is stored as the group's admin");
    let memory_id = remember_sealed_as(&harness, &write_authz, group).await;
    // Reads the group's facts, manages nothing: the most a refusal that
    // names the schema could leak to.
    let viewer = authenticated_context(AuthzContext::for_subject_with_role(
        UserId::new(Uuid::now_v7()),
        [(group, Role::viewer()), (destination, Role::admin())],
        AuthPath::HostBearer,
    ));

    let err = harness
        .engine
        .transfer_to_owner(&viewer, EntityId::Memory(memory_id), destination)
        .await
        .expect_err("a viewer does not manage the source");

    assert_eq!(err.code, ErrorCode::Forbidden);
    assert!(
        !err.message.contains("sealed-stamp"),
        "the refusal names no schema: {}",
        err.message
    );
}

/// A group move leaves a sealed stamp in its group and counts it, beside the
/// plain stamp it moves with the sidecar row the two share.
/// `Proxiima.OwnerAuthority.transferAdmitted`.
#[tokio::test]
async fn a_group_move_leaves_a_sealed_stamp_in_the_group_and_counts_it() {
    let harness = ExampleEngine::new("proxiima_not_transferable_group_move", |_| {}).await;
    let caller = UserId::new(Uuid::now_v7());
    let group = GroupId::new(Uuid::now_v7());
    let group_owner = OwnerId::from(group);
    let manager = authenticated_context(AuthzContext::for_subject_with_role(
        caller,
        [(group_owner, Role::admin())],
        AuthPath::HostBearer,
    ));
    // The manager's admin role is stored membership, re-read at commit.
    proxiima_storage_pg::test_fixtures::add_member(
        &harness.pool,
        group,
        caller,
        proxiima_core::Relation::Admin,
    )
    .await
    .expect("the caller is stored as the group's admin");
    let sealed = remember_sealed_as(&harness, &manager, group_owner).await;
    let plain = StampV1 {
        mark: "plain-mark".to_owned(),
    };
    let plain = harness
        .engine
        .ingest_fact(
            &manager,
            FactWrite::new(group_owner, StampV1::SCHEMA_ID, &plain),
        )
        .await
        .expect("the plain stamp is remembered")
        .memory_id;

    let counts = harness
        .engine
        .move_group_to_personal(&manager, group)
        .await
        .expect("the group's manager moves its memories");

    assert_eq!(
        counts,
        proxiima::GroupMoveCounts {
            moved: 1,
            not_transferable: 1,
            linked_to_goal: 0,
            goals: 0,
        }
    );
    assert_eq!(
        rehomed_row_owners(&harness, plain).await,
        [caller.into_inner(); 3],
        "the plain stamp is the caller's, its sidecar row with it"
    );
    assert_eq!(
        rehomed_row_owners(&harness, sealed).await,
        [group.into_inner(); 3],
        "the sealed stamp stays in the group"
    );
}
