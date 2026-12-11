//! A Group memory lifecycle write commits under the caller's current role:
//! a member removed after authentication, the removal committed, forgets
//! and restores nothing more in that Group.

use std::sync::Arc;

use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::{
    AuthPath, AuthzContext, Engine, ErrorCode, GroupId, OwnerId, OwnerMembershipAdminPort,
    Relation, Role, SpiiceRegistry, UserId,
};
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
