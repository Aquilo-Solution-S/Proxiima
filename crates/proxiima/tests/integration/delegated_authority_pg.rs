//! A delegated grant issued through the service the runtime composes is
//! stored by `PgDelegationStore` and redeemed from the stored row.

use crate::example_engine;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use example_engine::{
    expect_described, fixture_pool, initialize_store_number, migrated_db, storage_over,
};
use proxiima::SpiiceBundle as _;
use proxiima::spiice::SpiiceRegistry;
use proxiima_core::lexical_language::LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT;
use proxiima_core::test_fixtures::authenticated_context;
use proxiima_core::{
    AccessCeiling, AgentNoteV1, AuthPath, AuthzContext, DelegatedAuthorityService,
    DelegatedCommand, Engine, ErrorCode, FactWriteCommand, GoalAccess, GroupId, OwnerId, Relation,
    Role, ServedSurface, SidecarPayload, StoragePorts, UserId,
};
use proxiima_example::ExampleSpiice;
use proxiima_example::contract::LIST_NOTEBOOKS_TOOL;
use proxiima_storage_pg::test_fixtures::{add_member, create_group, create_user};
use proxiima_storage_pg::{
    PgDelegationStore, PgOwnerAccessResolver, PgPlatformScope, remove_group_member,
};
use time::OffsetDateTime;
use uuid::Uuid;

#[tokio::test]
async fn an_issued_grant_is_stored_as_issued_and_redeems() {
    let db = migrated_db("proxiima_delegated_authority").await;
    let admin = expect_described("admin connection", fixture_pool(&db.admin_url(), 2).await).await;
    let platform = expect_described(
        "platform validation",
        PgPlatformScope::new(
            expect_described(
                "platform connection",
                fixture_pool(db.platform_url(), 2).await,
            )
            .await,
            &["proxiima_core", "proxiima_example"],
        )
        .await,
    )
    .await;

    let subject = UserId::new(Uuid::now_v7());
    let group = GroupId::new(Uuid::now_v7());
    let owner = OwnerId::from(group);
    create_user(&admin, subject).await.expect("user");
    create_group(&admin, group).await.expect("group");
    add_member(&admin, group, subject, Relation::Editor)
        .await
        .expect("editor membership");

    let mut registry = SpiiceRegistry::new();
    ExampleSpiice::register(&mut registry).expect("the example spiice registers");
    let (engine, _system, delegation_runtime) =
        Engine::new_with_runtime_authorities_or_panic_for_tests(
            registry.freeze_or_panic_for_tests(),
            StoragePorts::rejecting_for_tests(),
        );
    let registry = Arc::new(engine.registry().clone());
    let service = DelegatedAuthorityService::new(
        Arc::new(PgDelegationStore::new(platform.clone())),
        Arc::new(PgOwnerAccessResolver::new(admin.clone(), platform)),
        registry.clone(),
        ServedSurface::All,
        &delegation_runtime,
    );

    // Whole seconds, so the stored timestamp compares exactly.
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("after the epoch");
    let bearer_expiry = SystemTime::UNIX_EPOCH + Duration::from_secs(now.as_secs() + 600);
    let source = authenticated_context(
        AuthzContext::for_subject_with_role(
            subject,
            [(owner, Role::editor())],
            AuthPath::HostBearer,
        )
        .with_expires_at(Some(bearer_expiry)),
    );
    let command = DelegatedCommand::parse(LIST_NOTEBOOKS_TOOL, &registry).expect("a flat tool");
    let ceiling = Role::new(AccessCeiling::Abstraction, AccessCeiling::Fact)
        .expect("write within read")
        .with_goals(GoalAccess::Reads);

    let issued = service
        .issue(&source, owner, command.clone(), ceiling)
        .await
        .expect("the grant is issued and stored");
    assert_eq!(issued.expires_at, bearer_expiry);

    let (stored_subject, stored_owner, tool, action, read, write, goals, administers, expires_at) =
        sqlx::query_as::<
            _,
            (
                Uuid,
                Uuid,
                String,
                Option<String>,
                AccessCeiling,
                AccessCeiling,
                GoalAccess,
                bool,
                OffsetDateTime,
            ),
        >(
            "SELECT subject_user_id, owner_id, tool_name, action_name, read_ceiling,
                    write_ceiling, goal_access, administers, expires_at
               FROM proxiima_core.delegated_authority_grants
              WHERE delegation_id = $1",
        )
        .bind(issued.id.into_uuid())
        .fetch_one(&admin)
        .await
        .expect("the issued grant is stored");
    assert_eq!(UserId::new(stored_subject), subject);
    assert_eq!(OwnerId::new(stored_owner), owner);
    assert_eq!(tool, LIST_NOTEBOOKS_TOOL);
    assert_eq!(action, None);
    let stored_role = Role::new(read, write)
        .expect("stored write within read")
        .with_goals(goals);
    assert!(!administers);
    assert_eq!(stored_role, ceiling);
    assert_eq!(SystemTime::from(expires_at), bearer_expiry);

    let _phase = service
        .redeem_phase(issued.id, owner, &command)
        .await
        .expect("the stored grant redeems for its owner and command");
}

/// `Proxiima.OwnerAuthority.recheckedAtCommit`: a redeemed phase's Group
/// role is its issuer's stored membership, read again when its write
/// commits.
#[tokio::test]
async fn a_delegated_write_commits_nothing_once_its_issuers_membership_is_removed() {
    let db = migrated_db("proxiima_delegated_membership").await;
    initialize_store_number(&db)
        .await
        .unwrap_or_else(|why| panic!("{why}"));
    let admin = expect_described("admin connection", fixture_pool(&db.admin_url(), 2).await).await;
    let mut registry = SpiiceRegistry::new();
    ExampleSpiice::register(&mut registry).expect("the example spiice registers");
    let registry = registry.freeze_or_panic_for_tests();
    let storage = storage_over(db.runtime_url(), db.platform_url(), &registry).await;
    let platform = storage.platform_scope_for_host();
    let (engine, _system, delegation_runtime) =
        Engine::new_with_runtime_authorities_or_panic_for_tests(
            registry,
            Arc::new(storage).storage_ports(),
        );
    let registry = Arc::new(engine.registry().clone());
    let service = DelegatedAuthorityService::new(
        Arc::new(PgDelegationStore::new(platform.clone())),
        Arc::new(PgOwnerAccessResolver::new(admin.clone(), platform)),
        registry.clone(),
        ServedSurface::All,
        &delegation_runtime,
    );

    let subject = UserId::new(Uuid::now_v7());
    let group = GroupId::new(Uuid::now_v7());
    let owner = OwnerId::from(group);
    create_user(&admin, subject).await.expect("user");
    create_group(&admin, group).await.expect("group");
    add_member(&admin, group, subject, Relation::Editor)
        .await
        .expect("editor membership");
    let source = authenticated_context(
        AuthzContext::for_subject_with_role(
            subject,
            [(owner, Role::editor())],
            AuthPath::HostBearer,
        )
        .with_expires_at(Some(SystemTime::now() + Duration::from_secs(600))),
    );
    let command = DelegatedCommand::parse(LIST_NOTEBOOKS_TOOL, &registry).expect("a flat tool");
    let issued = service
        .issue(&source, owner, command.clone(), Role::editor())
        .await
        .expect("the grant is issued");
    let phase = service
        .redeem_phase(issued.id, owner, &command)
        .await
        .expect("the grant redeems while its issuer is a member");
    let write = |title: &str| {
        let note = AgentNoteV1 {
            note_id: Uuid::now_v7(),
            title: title.to_owned(),
            body: "body".to_owned(),
            tags: Vec::new(),
            idempotency_key: None,
        };
        let mut draft = FactWriteCommand::from_payload("delegated", &note);
        draft.lexical_language = Some(LEXICAL_LANGUAGE_DEPLOYMENT_DEFAULT.to_owned());
        (draft, [SidecarPayload::fact(note)])
    };

    let (draft, sidecars) = write("kept");
    let authorized = engine
        .authorize_fact_ingest(&phase, draft, &sidecars)
        .await
        .expect("the phase admits a Fact write");
    engine
        .ingest_authorized_fact(&authorized)
        .await
        .expect("the write commits while the issuer is a member");

    // The phase was redeemed; the membership its role came from goes.
    let mut conn = admin.acquire().await.expect("admin connection");
    remove_group_member(&mut conn, group, OwnerId::from(subject))
        .await
        .expect("the membership is removed");
    drop(conn);

    let (draft, sidecars) = write("refused");
    let authorized = engine
        .authorize_fact_ingest(&phase, draft, &sidecars)
        .await
        .expect("the phase's sealed role still admits the write");
    assert_eq!(
        engine
            .ingest_authorized_fact(&authorized)
            .await
            .map(|_| ())
            .map_err(|error| error.code),
        Err(ErrorCode::Forbidden),
        "the write checks its issuer's stored membership when it commits"
    );
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM proxiima_core.memory WHERE owner_id = $1")
            .bind(owner.into_inner())
            .fetch_one(&admin)
            .await
            .expect("count the Group's memories");
    assert_eq!(stored, 1, "no refused Fact stored");
}
