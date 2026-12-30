//! The per-group half of the Postgres access port.
//!
//! `PgOwnerAccessResolver::resolve_group_role` answers out of one probe on
//! the membership primary key, not the member's whole enumeration. What is
//! pinned here is that the probe is *byte-identical* to the eager map's
//! answer for every group shape — a mapped group, an unmapped group, a group
//! with more than one relation (resolved to their join). The separate owner
//! registry probe recognises both Personal and Group owners and refuses
//! unregistered ids, using the resolver's validated platform authority.

use proxiima_core::{GroupId, OwnerAccessPort, OwnerId, Relation, Role, UserId};
use proxiima_pg_testkit::{db_url, drop_db};
use proxiima_storage_pg::test_fixtures::{add_member, create_core_db, create_user};
use proxiima_storage_pg::{PgOwnerAccessResolver, PgStorage, RegisteredOwner};
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

#[tokio::test]
async fn per_group_probe_matches_the_eager_map_for_every_group_shape() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(error) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {error}");
    }
    let result = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&db_url(&db_name))
            .await?;

        let forwarder = UserId::new(Uuid::now_v7());
        let stranger = UserId::new(Uuid::now_v7());
        let editor_group = GroupId::new(Uuid::now_v7());
        let layered_group = GroupId::new(Uuid::now_v7());
        let unmapped_group = GroupId::new(Uuid::now_v7());
        let promoted_group = GroupId::new(Uuid::now_v7());
        let personal = UserId::new(Uuid::now_v7());
        let unknown = OwnerId::new(Uuid::now_v7());
        create_user(&pool, personal).await?;
        add_member(&pool, editor_group, forwarder, Relation::Editor).await?;
        // Promoted after joining: an Admin row beside the Viewer row. The rows
        // come back in enum order, Admin first.
        add_member(&pool, promoted_group, forwarder, Relation::Viewer).await?;
        add_member(&pool, promoted_group, forwarder, Relation::Admin).await?;
        add_member(&pool, layered_group, forwarder, Relation::Viewer).await?;
        add_member(&pool, layered_group, forwarder, Relation::Ingest).await?;
        // Someone else's membership in the unmapped group must not leak in.
        add_member(&pool, unmapped_group, stranger, Relation::Admin).await?;

        let port = PgOwnerAccessResolver::new(pool, pg.platform_scope_for_host());
        assert_eq!(
            port.registered_owner(personal.into()).await?,
            Some(RegisteredOwner::Personal(personal))
        );
        for group in [editor_group, unmapped_group] {
            assert_eq!(
                port.registered_owner(OwnerId::from(group)).await?,
                Some(RegisteredOwner::Group(group))
            );
        }
        assert_eq!(
            port.registered_owner(unknown).await?,
            None,
            "an unknown id never becomes registered through a probe"
        );
        let eager = port.resolve_roles_for_subject(forwarder).await?;

        for group in [editor_group, layered_group, promoted_group, unmapped_group] {
            let probed = port.resolve_group_role(forwarder, group).await?;
            assert_eq!(
                probed,
                eager.role_for(&OwnerId::from(group)),
                "per-group probe must equal the eager map for {group:?}"
            );
        }

        assert_eq!(
            port.resolve_group_role(forwarder, editor_group).await?,
            Some(Role::editor())
        );
        // Several relations in one group resolve to their join, never to the
        // last (weakest) row.
        assert_eq!(
            port.resolve_group_role(forwarder, promoted_group).await?,
            Some(Role::admin())
        );
        assert_eq!(
            port.resolve_group_role(forwarder, layered_group).await?,
            Some(Role::viewer().join(Role::ingest()))
        );
        assert_eq!(
            port.resolve_group_role(forwarder, unmapped_group).await?,
            None,
            "a group the subject holds no relation in is no role, never a default one"
        );
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("per-group probe matches the eager map");
}

/// `Proxiima.OwnerAuthority.registerOwner`: an owner is registered as what
/// they are, once, and an id the store holds stays what it is.
#[tokio::test]
async fn an_owner_is_registered_once_as_what_they_are() {
    let db_name = format!("proxiima_test_{}", Uuid::now_v7().simple());
    if let Err(error) = create_core_db(&db_name).await {
        panic!("PG required for tests but admin connect failed: {error}");
    }
    let result = async {
        let pg = PgStorage::connect_for_tests(db_url(&db_name)).await?;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&db_url(&db_name))
            .await?;
        let member = UserId::new(Uuid::now_v7());
        let team = GroupId::new(Uuid::now_v7());
        add_member(&pool, team, member, Relation::Viewer).await?;
        let port = PgOwnerAccessResolver::new(pool, pg.platform_scope_for_host());
        let as_person = |id: Uuid| RegisteredOwner::Personal(UserId::new(id));
        let as_group = |id: Uuid| RegisteredOwner::Group(GroupId::new(id));
        let (person, group) = (Uuid::now_v7(), Uuid::now_v7());
        for (given, held) in [
            (as_person(person), as_person(person)),
            (as_group(group), as_group(group)),
            (as_person(person), as_person(person)),
            (as_group(group), as_group(group)),
            (as_group(person), as_person(person)),
            (as_person(group), as_group(group)),
        ] {
            port.register_owner(given).await?;
            assert_eq!(
                port.registered_owner(given.into()).await?,
                Some(held),
                "{given:?}"
            );
        }

        // A member nobody registered yet is a person, whatever is said of them.
        let member = member.into_inner();
        port.register_owner(as_group(member)).await?;
        assert_eq!(port.registered_owner(OwnerId::new(member)).await?, None);
        port.register_owner(as_person(member)).await?;
        assert_eq!(
            port.registered_owner(OwnerId::new(member)).await?,
            Some(as_person(member))
        );

        let together = as_person(Uuid::now_v7());
        let (first, second) =
            tokio::join!(port.register_owner(together), port.register_owner(together));
        first?;
        second?;
        assert_eq!(
            port.registered_owner(together.into()).await?,
            Some(together)
        );
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;
    let _ = drop_db(&db_name).await;
    result.expect("owners are registered once");
}
