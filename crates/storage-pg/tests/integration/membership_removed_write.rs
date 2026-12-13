//! A Group write commits under the caller's current role: a member removed
//! after authentication, the removal committed, forgets, restores, writes
//! and receives nothing more in that Group
//! (`Proxiima.OwnerAuthority.recheckedAtCommit`).

use std::sync::Arc;

use proxiima_core::access::EntityId;
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::{
    AgentNoteV1, AuthPath, AuthzContext, Engine, ErrorCode, FactWrite, GroupId, OwnerId,
    OwnerMembershipAdminPort, Relation, Role, SpiiceRegistry, UserId,
};
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::{TestMemory, fresh_pg};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn bearer(subject: UserId, group: GroupId, role: Role) -> AuthzContext {
    authenticated_context(AuthzContext::for_subject_with_role(
        subject,
        [(OwnerId::from(group), role)],
        AuthPath::HostBearer,
    ))
}

#[tokio::test]
async fn a_removed_member_forgets_and_restores_nothing_more_in_the_group() -> TestResult {
    let (pg, _db) = fresh_pg("membership_removed_write").await;
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(pg.clone()).storage_ports(),
    );
    let group = GroupId::new(Uuid::now_v7());
    let owner = OwnerId::from(group);
    let (admin, member) = (UserId::new(Uuid::now_v7()), UserId::new(Uuid::now_v7()));
    pg.bootstrap_group_admin(group, admin, admin.into_inner())
        .await?;
    let admin = bearer(admin, group, Role::admin());
    engine
        .add_member(&admin, group, OwnerId::from(member), Relation::Editor)
        .await?;
    let forgotten = TestMemory::fact().create(&pg, owner).await?.memory_id;
    let kept = TestMemory::fact().create(&pg, owner).await?.memory_id;

    // Authenticated while a member: the sealed scope holds the editor role.
    let member_authz = bearer(member, group, Role::editor());
    engine
        .forget_memory(&member_authz, owner, forgotten)
        .await?;

    engine
        .remove_member(&admin, group, OwnerId::from(member))
        .await?;

    let forget = engine.forget_memory(&member_authz, owner, kept).await;
    assert_eq!(
        forget.map_err(|error| error.code),
        Err(ErrorCode::Forbidden),
        "the forget checks the role the member holds when it commits"
    );
    let restore = engine.restore_memory(&member_authz, owner, forgotten).await;
    assert_eq!(
        restore.map_err(|error| error.code),
        Err(ErrorCode::Forbidden),
        "the restore checks the role the member holds when it commits"
    );
    // The admin, still a member, sees both rows where the refusals left them.
    assert!(engine.restore_memory(&admin, owner, forgotten).await?);
    engine.forget_memory(&admin, owner, kept).await?;
    Ok(())
}

fn note(title: &str) -> AgentNoteV1 {
    AgentNoteV1 {
        note_id: Uuid::now_v7(),
        title: title.to_owned(),
        body: "body".to_owned(),
        tags: Vec::new(),
        idempotency_key: None,
    }
}

/// The live memories of `owner`, read outside owner scope.
async fn live_memories(pg: &PgStorage, owner: OwnerId) -> TestResult<i64> {
    let mut tx = pg.platform_scope_for_host().begin().await?;
    let count =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.live_memory WHERE owner_id = $1")
            .bind(owner.into_inner())
            .fetch_one(&mut *tx)
            .await?;
    tx.rollback().await?;
    Ok(count)
}

#[tokio::test]
async fn a_member_removed_while_their_fact_write_runs_commits_nothing() -> TestResult {
    let (pg, _db) = fresh_pg("membership_removed_fact_write").await;
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(pg.clone()).storage_ports(),
    );
    let group = GroupId::new(Uuid::now_v7());
    let owner = OwnerId::from(group);
    let (admin, member) = (UserId::new(Uuid::now_v7()), UserId::new(Uuid::now_v7()));
    pg.bootstrap_group_admin(group, admin, admin.into_inner())
        .await?;
    let admin = bearer(admin, group, Role::admin());
    engine
        .add_member(&admin, group, OwnerId::from(member), Relation::Editor)
        .await?;
    let member_authz = bearer(member, group, Role::editor());

    // A member: the unit's Fact commits.
    let mut unit = engine.unit_of_work(&member_authz).await?;
    unit.ingest_fact(FactWrite::new(owner, "membership", &note("kept")))
        .await?;
    unit.commit().await?;
    assert_eq!(live_memories(&pg, owner).await?, 1);

    // Removed while the next unit runs, after its Fact was written.
    let mut unit = engine.unit_of_work(&member_authz).await?;
    unit.ingest_fact(FactWrite::new(owner, "membership", &note("refused")))
        .await?;
    engine
        .remove_member(&admin, group, OwnerId::from(member))
        .await?;
    assert_eq!(
        unit.commit().await.map_err(|error| error.code),
        Err(ErrorCode::Forbidden),
        "the unit checks the role the member holds when it commits"
    );

    assert_eq!(
        live_memories(&pg, owner).await?,
        1,
        "no refused Fact stored"
    );

    // The admin, still a member, writes on.
    engine
        .ingest_fact(&admin, FactWrite::new(owner, "membership", &note("admin")))
        .await?;
    assert_eq!(live_memories(&pg, owner).await?, 2);
    Ok(())
}

#[tokio::test]
async fn a_transfer_into_a_group_the_caller_left_moves_nothing() -> TestResult {
    let (pg, _db) = fresh_pg("membership_removed_transfer").await;
    let engine = Engine::new_or_panic_for_tests(
        SpiiceRegistry::new().freeze_or_panic_for_tests(),
        Arc::new(pg.clone()).storage_ports(),
    );
    let group = GroupId::new(Uuid::now_v7());
    let destination = OwnerId::from(group);
    let (admin, caller) = (UserId::new(Uuid::now_v7()), UserId::new(Uuid::now_v7()));
    pg.bootstrap_group_admin(group, admin, admin.into_inner())
        .await?;
    let admin = bearer(admin, group, Role::admin());
    engine
        .add_member(&admin, group, OwnerId::from(caller), Relation::Admin)
        .await?;
    let personal = OwnerId::from(caller);
    let moved = TestMemory::fact().create(&pg, personal).await?.memory_id;
    let kept = TestMemory::fact().create(&pg, personal).await?.memory_id;

    // Authenticated while a Group admin: the sealed scope gives receiving
    // consent on the Group.
    let caller_authz = bearer(caller, group, Role::admin());
    engine
        .transfer_to_owner(&caller_authz, EntityId::Memory(moved), destination)
        .await?;

    engine
        .remove_member(&admin, group, OwnerId::from(caller))
        .await?;

    let transfer = engine
        .transfer_to_owner(&caller_authz, EntityId::Memory(kept), destination)
        .await;
    assert_eq!(
        transfer.map_err(|error| error.code),
        Err(ErrorCode::Forbidden),
        "the transfer checks the destination role the caller holds when it commits"
    );
    assert_eq!(live_memories(&pg, personal).await?, 1, "the memory stays");
    assert_eq!(live_memories(&pg, destination).await?, 1);
    Ok(())
}
