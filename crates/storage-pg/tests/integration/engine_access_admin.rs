//! The Engine's membership and transfer authority over Postgres: which
//! context may add and remove members, move an entity between owners, and
//! where the destination's consent comes from.

use std::sync::{Arc, Mutex};

use proxiima_core::authz::{
    AuthorizationHook, AuthzInput, AuthzOperation, AuthzOutcome, MembershipChange,
};
use proxiima_core::test_fixtures::{authenticated_context, owner_scope_for_tests};
use proxiima_core::{
    AccessCeiling, AuthPath, AuthzContext, Engine, EntityId, ErrorCode, GoalAccess, GroupId,
    MemoryId, OwnerId, Relation, Role, SpiiceRegistry, UserId,
};
use proxiima_pg_testkit::DbGuard;
use proxiima_storage_pg::PgStorage;
use proxiima_storage_pg::test_fixtures::{
    TestGoal, TestMemory, add_member, create_group, create_user, fresh_pg, memory_owner,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Records every membership change the engine asks hooks about.
#[derive(Debug, Default)]
struct MembershipChanges(Mutex<Vec<(MembershipChange, AuthzOutcome)>>);

impl AuthorizationHook for MembershipChanges {
    fn observe(&self, input: &AuthzInput<'_>, outcome: AuthzOutcome) {
        if let AuthzOperation::Membership { change, .. } = &input.operation {
            self.0
                .lock()
                .expect("changes lock")
                .push((*change, outcome));
        }
    }
}

struct World {
    pg: PgStorage,
    engine: Engine,
    _db: DbGuard,
}

impl World {
    async fn new(prefix: &str) -> Self {
        Self::with_hooks(prefix, Vec::new()).await
    }

    async fn with_hooks(prefix: &str, hooks: Vec<Arc<dyn AuthorizationHook>>) -> Self {
        let (pg, db) = fresh_pg(prefix).await;
        let mut registry = SpiiceRegistry::new();
        for hook in hooks {
            registry.add_authorization_hook(hook);
        }
        let engine = Engine::new_or_panic_for_tests(
            registry.freeze_or_panic_for_tests(),
            Arc::new(pg.clone()).storage_ports(),
        );
        Self {
            pg,
            engine,
            _db: db,
        }
    }

    /// A group registered the way a host creates one.
    async fn group(&self) -> TestResult<GroupId> {
        let group = GroupId::new(Uuid::now_v7());
        create_group(self.pg.pool_for_tests(), group).await?;
        Ok(group)
    }

    async fn memory_of(&self, owner: OwnerId) -> TestResult<MemoryId> {
        Ok(TestMemory::fact().create(&self.pg, owner).await?.memory_id)
    }

    async fn owner_of(&self, memory: MemoryId) -> TestResult<OwnerId> {
        Ok(memory_owner(self.pg.pool_for_tests(), memory).await?)
    }
}

fn holding(subject: UserId, roles: impl IntoIterator<Item = (OwnerId, Role)>) -> AuthzContext {
    authenticated_context(AuthzContext::for_subject_with_role(
        subject,
        roles,
        AuthPath::HostBearer,
    ))
}

/// Writes, but does not manage: it administers without the manage bit.
fn write_only() -> Role {
    Role::new(AccessCeiling::Perspective, AccessCeiling::Perspective)
        .expect("write == read is a valid role")
        .with_goals(GoalAccess::Works)
        .administering()
}

fn user() -> UserId {
    UserId::new(Uuid::now_v7())
}

#[tokio::test]
async fn access_admin_membership_hook_records_add_and_remove_direction() -> TestResult {
    let changes = Arc::new(MembershipChanges::default());
    let w = World::with_hooks("engine_access_hook", vec![changes.clone()]).await;
    let (group, admin, member) = (w.group().await?, user(), user());
    create_user(w.pg.pool_for_tests(), member).await?;
    let authz = holding(admin, [(OwnerId::from(group), Role::admin())]);

    w.engine
        .add_member(&authz, group, member.into(), Relation::Viewer)
        .await?;
    w.engine.remove_member(&authz, group, member.into()).await?;

    assert_eq!(
        *changes.0.lock().expect("changes lock"),
        vec![
            (MembershipChange::Add, AuthzOutcome::Allowed),
            (MembershipChange::Remove, AuthzOutcome::Allowed),
        ]
    );
    Ok(())
}

/// The destination gate has two paths and they must never merge.
///
/// When the request context already carries a resolved role for the
/// destination, that role is the answer, including when the answer is no.
/// Falling through to the membership re-read on a refusal would let a stored
/// Admin row overrule a host that deliberately handed out a narrowed role.
///
/// The control is what gives the refusals meaning: the same destination, with
/// the same stored Admin row all along, takes the transfer when the context is
/// silent about it.
#[tokio::test]
async fn a_carried_role_that_cannot_manage_never_falls_through_to_the_membership_row() -> TestResult
{
    let w = World::new("engine_access_carried").await;
    let subject = user();
    let owner = OwnerId::from(subject);
    let destination = w.group().await?;
    add_member(w.pg.pool_for_tests(), destination, subject, Relation::Admin).await?;

    let silent = authenticated_context(AuthzContext::for_subject(subject, AuthPath::HostBearer));
    let control = w.memory_of(owner).await?;
    w.engine
        .transfer_to_owner(&silent, EntityId::Memory(control), destination.into())
        .await?;
    assert_eq!(w.owner_of(control).await?, destination.into());

    // Present but insufficient. `Role::personal()` is the sharp one: it may
    // write Goals, so only `manages()` separates it from Admin.
    for role in [
        Role::viewer(),
        Role::ingest(),
        Role::editor(),
        Role::personal(),
    ] {
        let carried = holding(subject, [(destination.into(), role)]);
        let memory = w.memory_of(owner).await?;
        let err = w
            .engine
            .transfer_to_owner(&carried, EntityId::Memory(memory), destination.into())
            .await
            .expect_err("a carried role that cannot manage must refuse");
        assert_eq!(err.code, ErrorCode::Forbidden, "carried role {role:?}");
        assert_eq!(w.owner_of(memory).await?, owner, "carried role {role:?}");
    }
    Ok(())
}

#[tokio::test]
async fn access_admin_transfer_collapses_missing_and_foreign_to_not_found() -> TestResult {
    let w = World::new("engine_access_collapse").await;
    let caller = user();
    let authz = authenticated_context(AuthzContext::for_subject(caller, AuthPath::HostBearer));
    let destination = OwnerId::from(w.group().await?);
    let foreign = w.memory_of(OwnerId::from(user())).await?;

    let missing = w
        .engine
        .transfer_to_owner(
            &authz,
            EntityId::Memory(MemoryId::new(Uuid::now_v7())),
            destination,
        )
        .await
        .expect_err("an absent entity must not be transferable");
    let foreign_err = w
        .engine
        .transfer_to_owner(&authz, EntityId::Memory(foreign), destination)
        .await
        .expect_err("a foreign entity must be indistinguishable from absent");

    assert_eq!(missing.code, ErrorCode::NotFound);
    assert_eq!(foreign_err.code, ErrorCode::NotFound);
    assert_eq!(missing.message, foreign_err.message);
    assert_ne!(w.owner_of(foreign).await?, destination);
    Ok(())
}

#[tokio::test]
async fn access_admin_membership_and_transfer_require_manage_not_just_write() -> TestResult {
    let w = World::new("engine_access_manage").await;
    let (caller, member) = (user(), user());
    create_user(w.pg.pool_for_tests(), member).await?;
    let group = w.group().await?;
    let destination = w.group().await?;
    let entity = w.memory_of(group.into()).await?;
    let (group_owner, destination_owner) = (OwnerId::from(group), OwnerId::from(destination));
    let write_only_authz = holding(caller, [(group_owner, write_only())]);

    let denied = w
        .engine
        .add_member(&write_only_authz, group, member.into(), Relation::Viewer)
        .await
        .expect_err("write-without-manage must not add members");
    assert_eq!(denied.code, ErrorCode::Forbidden);

    add_member(w.pg.pool_for_tests(), group, member, Relation::Viewer).await?;
    let denied = w
        .engine
        .remove_member(&write_only_authz, group, member.into())
        .await
        .expect_err("write-without-manage must not remove members");
    assert_eq!(denied.code, ErrorCode::Forbidden);

    // Transfer OUT of a group-owned entity: the same manage gate on the
    // source side.
    let denied = w
        .engine
        .transfer_to_owner(
            &write_only_authz,
            EntityId::Memory(entity),
            destination_owner,
        )
        .await
        .expect_err("write-without-manage must not transfer a group entity");
    assert_eq!(denied.code, ErrorCode::Forbidden);

    // Admin on the source but nothing on the destination: the receiving side
    // refuses. The caller holds no stored membership either, so neither path
    // consents.
    let source_only = holding(caller, [(group_owner, Role::admin())]);
    let denied = w
        .engine
        .transfer_to_owner(&source_only, EntityId::Memory(entity), destination_owner)
        .await
        .expect_err("no authority on the destination must refuse the transfer");
    assert_eq!(denied.code, ErrorCode::Forbidden);

    // Admin on the SOURCE, write-without-manage on the DESTINATION: only the
    // destination's `require_group_manage` stands between this caller and a
    // transfer into a group that never consented.
    let write_only_destination = holding(
        caller,
        [
            (group_owner, Role::admin()),
            (destination_owner, write_only()),
        ],
    );
    let denied = w
        .engine
        .transfer_to_owner(
            &write_only_destination,
            EntityId::Memory(entity),
            destination_owner,
        )
        .await
        .expect_err("write-without-manage on the destination is not receiving-side consent");
    assert_eq!(denied.code, ErrorCode::Forbidden, "{}", denied.message);
    assert!(
        denied.message.contains("requires manage on this owner"),
        "refusal must name the manage bit: {}",
        denied.message
    );
    assert_eq!(w.owner_of(entity).await?, group_owner, "nothing moved");

    // manage == true (Role::admin) passes both gates and the writes land;
    // both roles are stored membership, re-read as the transfer commits.
    add_member(w.pg.pool_for_tests(), group, caller, Relation::Admin).await?;
    add_member(w.pg.pool_for_tests(), destination, caller, Relation::Admin).await?;
    let admin_authz = holding(
        caller,
        [
            (group_owner, Role::admin()),
            (destination_owner, Role::admin()),
        ],
    );
    w.engine
        .remove_member(&admin_authz, group, member.into())
        .await?;
    w.engine
        .add_member(&admin_authz, group, member.into(), Relation::Viewer)
        .await?;
    w.engine
        .transfer_to_owner(&admin_authz, EntityId::Memory(entity), destination_owner)
        .await?;
    assert_eq!(w.owner_of(entity).await?, destination_owner);
    Ok(())
}

/// The served surface narrows every request to ONE owner, so a transfer's
/// context can never name both sides. This is that context: `Role::admin()` on
/// the source group and literally nothing on the destination. The
/// destination's consent comes from the membership rows instead, so an Admin
/// row for this caller on the destination group opens the gate and a
/// non-manage row does not.
#[tokio::test]
async fn access_admin_transfer_resolves_a_narrowed_destination_out_of_band() -> TestResult {
    let w = World::new("engine_access_narrowed").await;
    let caller = user();
    let source = OwnerId::from(w.group().await?);
    add_member(
        w.pg.pool_for_tests(),
        GroupId::new(source.into_inner()),
        caller,
        Relation::Admin,
    )
    .await?;
    let narrowed = holding(caller, [(source, Role::admin())]);
    assert!(
        narrowed
            .role_for_owner(&OwnerId::from(w.group().await?))
            .is_none(),
        "a narrowed context must carry no role for the destination"
    );

    for (relation, consents) in [
        (Relation::Admin, true),
        (Relation::Editor, false),
        (Relation::Viewer, false),
        (Relation::Ingest, false),
    ] {
        let destination = w.group().await?;
        add_member(w.pg.pool_for_tests(), destination, caller, relation).await?;
        let entity = w.memory_of(source).await?;
        let moved = w
            .engine
            .transfer_to_owner(&narrowed, EntityId::Memory(entity), destination.into())
            .await;
        if consents {
            moved.expect("an Admin row on the destination is receiving-side consent");
            assert_eq!(w.owner_of(entity).await?, destination.into());
        } else {
            let denied = moved.expect_err("a non-manage row is not consent");
            assert_eq!(
                denied.code,
                ErrorCode::Forbidden,
                "{relation:?} on the destination: {}",
                denied.message
            );
            assert_eq!(w.owner_of(entity).await?, source, "{relation:?}");
        }
    }
    Ok(())
}

/// A delegated grant decodes `manage = false`, so it must not reach the
/// out-of-band lookup and borrow its own subject's Admin membership.
#[tokio::test]
async fn access_admin_transfer_refuses_a_delegated_context_before_the_membership_lookup()
-> TestResult {
    let w = World::new("engine_access_delegated").await;
    let caller = user();
    let source = OwnerId::from(w.group().await?);
    let destination = w.group().await?;
    // Admin on the destination in storage: the authority the grant must NOT be
    // able to borrow.
    add_member(w.pg.pool_for_tests(), destination, caller, Relation::Admin).await?;
    // The source role is stored membership, re-read as a transfer commits.
    add_member(
        w.pg.pool_for_tests(),
        GroupId::new(source.into_inner()),
        caller,
        Relation::Admin,
    )
    .await?;
    let narrowed = |path| {
        authenticated_context(AuthzContext::for_subject_with_role(
            caller,
            [(source, Role::admin())],
            path,
        ))
    };

    let control = w.memory_of(source).await?;
    w.engine
        .transfer_to_owner(
            &narrowed(AuthPath::HostBearer),
            EntityId::Memory(control),
            destination.into(),
        )
        .await?;
    assert_eq!(w.owner_of(control).await?, destination.into());

    let entity = w.memory_of(source).await?;
    let denied = w
        .engine
        .transfer_to_owner(
            &narrowed(AuthPath::Delegated),
            EntityId::Memory(entity),
            destination.into(),
        )
        .await
        .expect_err("a raw delegated context is not Engine authority");
    assert_eq!(denied.code, ErrorCode::Forbidden);
    assert_eq!(w.owner_of(entity).await?, source);
    Ok(())
}

/// Refuses every group move, and records what it was asked.
#[derive(Debug, Default)]
struct VetoGroupMoves(Mutex<Vec<AuthzOutcome>>);

impl AuthorizationHook for VetoGroupMoves {
    fn veto(&self, input: &AuthzInput<'_>) -> Result<(), proxiima_core::authz::AuthzVeto> {
        if input.operation == AuthzOperation::GroupMoveToPersonal {
            return Err(proxiima_core::authz::AuthzVeto(
                "this host keeps group memories".into(),
            ));
        }
        Ok(())
    }

    fn observe(&self, input: &AuthzInput<'_>, outcome: AuthzOutcome) {
        if input.operation == AuthzOperation::GroupMoveToPersonal {
            self.0.lock().expect("outcomes lock").push(outcome);
        }
    }
}

/// `Proxiima.OwnerAuthority.groupMoveOrder`: only management of the group
/// moves its memories, and only into the caller's own personal space. No
/// role, a member's role without manage, the caller's own personal space as
/// the source and a raw delegated context are each refused with nothing
/// moved; an Admin moves the group's memory to the caller.
#[tokio::test]
async fn a_group_move_needs_management_of_the_group() -> TestResult {
    let w = World::new("engine_group_move_manage").await;
    let caller = user();
    let group = w.group().await?;
    let group_owner = OwnerId::from(group);
    let memory = w.memory_of(group_owner).await?;
    let own_space = GroupId::new(caller.into_inner());
    let own_memory = w.memory_of(OwnerId::from(caller)).await?;
    let manager = |path| {
        authenticated_context(AuthzContext::for_subject_with_role(
            caller,
            [(group_owner, Role::admin())],
            path,
        ))
    };

    for (authz, source, why) in [
        (holding(caller, []), group, "no role"),
        (
            holding(caller, [(group_owner, Role::viewer())]),
            group,
            "a viewer",
        ),
        (
            holding(caller, [(group_owner, Role::editor())]),
            group,
            "an editor",
        ),
        (
            holding(caller, [(group_owner, write_only())]),
            group,
            "admin without manage",
        ),
        (
            manager(AuthPath::HostBearer),
            own_space,
            "the caller's own space",
        ),
        (
            manager(AuthPath::Delegated),
            group,
            "a raw delegated context",
        ),
    ] {
        let denied = w
            .engine
            .move_group_to_personal(&authz, source)
            .await
            .expect_err(why);
        assert_eq!(
            denied.code,
            ErrorCode::Forbidden,
            "{why}: {}",
            denied.message
        );
    }
    assert_eq!(w.owner_of(memory).await?, group_owner, "nothing moved");
    assert_eq!(w.owner_of(own_memory).await?, OwnerId::from(caller));

    add_member(w.pg.pool_for_tests(), group, caller, Relation::Admin).await?;
    let counts = w
        .engine
        .move_group_to_personal(&manager(AuthPath::HostBearer), group)
        .await?;
    assert_eq!(counts.moved, 1);
    assert_eq!(w.owner_of(memory).await?, OwnerId::from(caller));
    Ok(())
}

/// A host hook that vetoes transfers out of a group meets the group move as
/// its own operation, and its veto leaves every memory where it was.
#[tokio::test]
async fn a_host_hook_vetoes_a_group_move() -> TestResult {
    let hook = Arc::new(VetoGroupMoves::default());
    let w = World::with_hooks("engine_group_move_veto", vec![hook.clone()]).await;
    let caller = user();
    let group = w.group().await?;
    let memory = w.memory_of(group.into()).await?;

    let denied = w
        .engine
        .move_group_to_personal(&holding(caller, [(group.into(), Role::admin())]), group)
        .await
        .expect_err("the host vetoes group moves");
    assert_eq!(denied.code, ErrorCode::Forbidden);
    assert_eq!(w.owner_of(memory).await?, group.into());
    assert_eq!(
        *hook.0.lock().expect("outcomes lock"),
        [AuthzOutcome::DeniedVeto]
    );
    Ok(())
}

/// Refuses the transfer of one memory, and allows every other operation.
#[derive(Debug, Default)]
struct KeepsOneMemory(std::sync::OnceLock<MemoryId>);

impl AuthorizationHook for KeepsOneMemory {
    fn veto(&self, input: &AuthzInput<'_>) -> Result<(), proxiima_core::authz::AuthzVeto> {
        match input.operation {
            AuthzOperation::EntityTransfer {
                entity: EntityId::Memory(memory),
                ..
            } if self.0.get() == Some(&memory) => Err(proxiima_core::authz::AuthzVeto(
                "this memory stays with its group".into(),
            )),
            _ => Ok(()),
        }
    }
}

/// A hook that refuses one memory's transfer, and nothing else, meets the
/// group move in that memory's transfer, which the move asks under its
/// fences: the refusal keeps every memory of the group where it was.
#[tokio::test]
async fn a_veto_on_one_memorys_transfer_keeps_the_whole_group() -> TestResult {
    let hook = Arc::new(KeepsOneMemory::default());
    let w = World::with_hooks("engine_group_move_memory_veto", vec![hook.clone()]).await;
    let caller = user();
    let group = w.group().await?;
    let group_owner = OwnerId::from(group);
    let free = w.memory_of(group_owner).await?;
    let kept = w.memory_of(group_owner).await?;
    hook.0.set(kept).expect("the hook names one memory");

    let denied = w
        .engine
        .move_group_to_personal(&holding(caller, [(group_owner, Role::admin())]), group)
        .await
        .expect_err("the host keeps one memory");
    assert_eq!(denied.code, ErrorCode::Forbidden, "{}", denied.message);
    assert!(
        denied.message.contains("stays with its group"),
        "the refusal carries the hook's reason: {}",
        denied.message
    );
    for memory in [free, kept] {
        assert_eq!(w.owner_of(memory).await?, group_owner, "nothing moved");
    }
    Ok(())
}

#[tokio::test]
async fn a_complete_group_move_commits_or_rolls_back_with_host_membership_edits() -> TestResult {
    let w = World::new("complete_group_move").await;
    let group = w.group().await?;
    let group_owner = OwnerId::from(group);
    let caller = user();
    let authz = holding(caller, [(group_owner, Role::admin())]);
    add_member(w.pg.pool_for_tests(), group, caller, Relation::Admin).await?;
    let memory = w.memory_of(group_owner).await?;
    let movement = w.engine.prepare_group_move(&authz, group).await?;
    let platform = w.pg.platform_scope_for_host();

    let mut rolled_back = platform.begin_group_move(&movement).await?;
    assert_eq!(rolled_back.move_whole_group().await?, 1);
    proxiima_storage_pg::empty_group(rolled_back.transaction(), group).await?;
    rolled_back.rollback().await?;
    assert_eq!(w.owner_of(memory).await?, group_owner);

    let mut committed = platform.begin_group_move(&movement).await?;
    assert_eq!(committed.move_whole_group().await?, 1);
    proxiima_storage_pg::empty_group(committed.transaction(), group).await?;
    committed.commit_with_holder_caps().await?;
    assert_eq!(w.owner_of(memory).await?, OwnerId::from(caller));
    let holdings =
        proxiima_storage_pg::holder_holdings(&platform, &[OwnerId::from(caller)]).await?;
    assert_eq!(holdings[0].1.memories, 1);
    Ok(())
}

#[tokio::test]
async fn a_prepared_complete_group_move_refuses_a_former_admin() -> TestResult {
    let w = World::new("complete_group_move_role").await;
    let group = w.group().await?;
    let owner = OwnerId::from(group);
    let caller = user();
    let authz = holding(caller, [(owner, Role::admin())]);
    add_member(w.pg.pool_for_tests(), group, caller, Relation::Admin).await?;
    let memory = w.memory_of(owner).await?;
    let movement = w.engine.prepare_group_move(&authz, group).await?;
    let platform = w.pg.platform_scope_for_host();

    let mut removed = platform.begin().await?;
    proxiima_storage_pg::empty_group(&mut removed, group).await?;
    removed.commit().await?;

    let mut moving = platform.begin_group_move(&movement).await?;
    let result = moving.move_whole_group().await;
    assert!(
        matches!(result, Err(proxiima_core::StorageError::Forbidden(_))),
        "{result:?}"
    );
    moving.commit_with_holder_caps().await?;
    assert_eq!(w.owner_of(memory).await?, owner);
    Ok(())
}

#[tokio::test]
async fn a_complete_group_move_refuses_if_a_goal_must_stay() -> TestResult {
    let w = World::new("complete_group_move_goal").await;
    let group = w.group().await?;
    let owner = OwnerId::from(group);
    let caller = user();
    let authz = holding(caller, [(owner, Role::admin())]);
    add_member(w.pg.pool_for_tests(), group, caller, Relation::Admin).await?;
    let memory = w.memory_of(owner).await?;
    TestGoal::new("a group goal").create(&w.pg, owner).await?;
    let movement = w.engine.prepare_group_move(&authz, group).await?;
    let platform = w.pg.platform_scope_for_host();

    let mut moving = platform.begin_group_move(&movement).await?;
    let result = moving.move_whole_group().await;
    assert!(
        matches!(result, Err(proxiima_core::StorageError::Conflict(_))),
        "{result:?}"
    );
    moving.commit_with_holder_caps().await?;
    assert_eq!(w.owner_of(memory).await?, owner);
    Ok(())
}

/// The waiters on `owner`'s fence in this test's database.
async fn owner_fence_waiters(pool: &sqlx::PgPool, owner: OwnerId) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*)::bigint
           FROM pg_locks l JOIN pg_stat_activity a USING (pid),
                LATERAL (SELECT hashtextextended('proxiima-owner-fence:' || $1::text, 0) AS key) k
          WHERE l.locktype = 'advisory' AND NOT l.granted
            AND a.datname = current_database()
            AND l.classid::bigint = ((k.key >> 32) & 4294967295)
            AND l.objid::bigint = (k.key & 4294967295)",
    )
    .bind(owner.into_inner())
    .fetch_one(pool)
    .await?)
}

/// The deadlocks PostgreSQL has detected in this test's database.
async fn database_deadlocks(pool: &sqlx::PgPool) -> TestResult<i64> {
    Ok(sqlx::query_scalar(
        "SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()",
    )
    .fetch_one(pool)
    .await?)
}

/// `Proxiima.OwnerAuthority.hostGroupMoveLockOrder`: a host's group-move
/// transaction waits for a write admitted into the group before it holds
/// anything that write waits for. The host then takes the cap regime, as its
/// own cap write does, runs the move and commits, and the write commits
/// first. Were the fences taken by the move after the regime, the write's
/// commit would wait for the regime while the move waited for the write's
/// fence, and PostgreSQL would abort one of the two as a deadlock.
#[tokio::test]
async fn a_host_group_move_waits_for_a_write_in_flight_and_both_commit() -> TestResult {
    use proxiima_core::storage_ports::WriteSessionFactory as _;

    let w = World::new("group_move_first_locks").await;
    let pool = w.pg.pool_for_tests();
    let group = w.group().await?;
    let group_owner = OwnerId::from(group);
    let caller = user();
    let authz = holding(caller, [(group_owner, Role::admin())]);
    create_user(pool, caller).await?;
    add_member(pool, group, caller, Relation::Admin).await?;
    let earlier = w.memory_of(group_owner).await?;
    let movement = w.engine.prepare_group_move(&authz, group).await?;
    let platform = w.pg.platform_scope_for_host();
    let deadlocks = database_deadlocks(pool).await?;

    let scope = owner_scope_for_tests(&[group_owner]);
    let mut write = w.pg.begin(Some(&scope)).await?;
    let written = TestMemory::fact()
        .create_in(write.as_mut(), group_owner)
        .await?
        .memory_id;

    let host = async {
        let mut moving = platform.begin_group_move(&movement).await?;
        sqlx::query("SELECT proxiima_core.set_holder_cap($1, 100, NULL)")
            .bind(caller.into_inner())
            .execute(moving.transaction().as_mut())
            .await?;
        let moved = moving.move_whole_group().await?;
        proxiima_storage_pg::empty_group(moving.transaction(), group).await?;
        moving.commit_with_holder_caps().await?;
        TestResult::<u64>::Ok(moved)
    };
    let writer = async {
        let mut waiting = false;
        for _ in 0..400 {
            waiting = owner_fence_waiters(pool, group_owner).await? > 0;
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(waiting, "the host waits for the fence the write holds");
        write.commit().await?;
        TestResult::<()>::Ok(())
    };
    let (moved, committed) = tokio::join!(host, writer);
    committed?;
    assert_eq!(moved?, 2, "the move takes the write's memory too");

    for memory in [earlier, written] {
        assert_eq!(w.owner_of(memory).await?, OwnerId::from(caller));
    }
    assert_eq!(database_deadlocks(pool).await?, deadlocks);
    Ok(())
}
