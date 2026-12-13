use proxiima::Proxiima;
use proxiima_core::{AuthPath, AuthzContext, GroupId, OwnerId, Role, UserId};
use uuid::Uuid;

use super::split_core_db::clone_split_core_db;
use super::{
    AgentMemoryApp, call_test_model_tool, read_test_model_resource,
    server_issued_group_space_selector, space_authz,
};

/// A personal Abstraction is derived from a Fact in an abandoned group;
/// erasing the group leaves the Abstraction's pin and an erase witness.
/// Its neighbours and its lineage then name the Fact `erased target`. The
/// witness itself is readable only by a reader who can read the pinning
/// Abstraction.
#[tokio::test]
async fn a_pin_to_an_erased_memory_reads_erased_target() {
    let split_db = clone_split_core_db("proxiima_erased_targets")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group_id = GroupId::new(Uuid::now_v7());
        let group = OwnerId::from(group_id);
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(personal)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        register_abandoned_group(&platform_url, group_id).await?;
        let tools = built.host().core_mcp_tools();
        let authz = super::stored(
            split_db.name(),
            space_authz(personal, vec![personal, group], Role::admin()),
        )
        .await?;
        let shared = server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let call = |tool: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), personal, tool, args)
        };
        let handle = |made: serde_json::Value| made["handle"].as_str().expect("handle").to_owned();

        let fact = handle(
            call(
                "core_remember",
                serde_json::json!({
                    "space": shared,
                    "title": "group fact",
                    "body": "group fact",
                    "tags": []
                }),
            )
            .await?,
        );
        let derived = handle(
            call(
                "core_derive",
                serde_json::json!({
                    "kind": "Abstraction",
                    "title": "personal conclusion",
                    "body": "personal conclusion",
                    "source_handles": [fact],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );

        erase_group(built.host().engine(), split_db.name(), group_id, &authz).await?;

        let read = read_test_model_resource(
            &tools,
            authz.clone(),
            personal,
            &format!("proxiima://memory/{derived}?neighbor_edges=structural"),
        )
        .await?;
        let targets = edge_targets(&read["neighbor_edges"]);
        // `Proxiima.Edges.projectTarget`.
        assert_eq!(targets, ["erased target"], "{read}");

        let lineage = read_test_model_resource(
            &tools,
            authz.clone(),
            personal,
            &format!("proxiima://memory/{derived}/lineage?direction=ancestors&depth=2"),
        )
        .await?;
        assert_eq!(
            edge_targets(&lineage["edges"]),
            ["erased target"],
            "{lineage}"
        );

        // The witness's owner read policy, fed a reader who reads no memory
        // that pins the erased id: the row is not there for it.
        let pool = built.host().pool_for_tests();
        let fact = Uuid::parse_str(&fact)?;
        assert!(
            witness_visible(pool, personal, fact).await?,
            "the pinning owner sees it"
        );
        let stranger = OwnerId::from(UserId::new(Uuid::now_v7()));
        assert!(
            !witness_visible(pool, stranger, fact).await?,
            "a reader with no pinning memory learns nothing"
        );
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("erased targets");
}

/// `Proxiima.Edges.TargetProjection.named`: a page that leaves edges for the
/// next ends on a target its reader may name, and an erased one is not:
/// paged one edge at a time, the lineage walk and the edge listing of an
/// Abstraction over a kept Fact and an erased one name the erased id in no
/// page or cursor.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the walk, the engine walk and the edge listing page one fixture"
)]
async fn a_page_cursor_names_no_erased_target() {
    let split_db = clone_split_core_db("proxiima_erased_target_cursors")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group_id = GroupId::new(Uuid::now_v7());
        let group = OwnerId::from(group_id);
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(personal)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        register_abandoned_group(&platform_url, group_id).await?;
        let tools = built.host().core_mcp_tools();
        let engine = built.host().engine();
        let authz = super::stored(
            split_db.name(),
            space_authz(personal, vec![personal, group], Role::admin()),
        )
        .await?;
        let shared = server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let call = |tool: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), personal, tool, args)
        };
        let handle = |made: serde_json::Value| made["handle"].as_str().expect("handle").to_owned();
        let remember = |space: serde_json::Value, title: &'static str| {
            call(
                "core_remember",
                serde_json::json!({"space": space, "title": title, "body": title, "tags": []}),
            )
        };

        // The kept Fact is older, so the erased one's edge sorts first.
        let kept = handle(remember(serde_json::json!("current"), "kept fact").await?);
        let erased = handle(remember(serde_json::json!(shared), "group fact").await?);
        let derived = handle(
            call(
                "core_derive",
                serde_json::json!({
                    "kind": "Abstraction",
                    "title": "personal conclusion",
                    "body": "personal conclusion",
                    "source_handles": [kept, erased],
                    "model_id": "test-model"
                }),
            )
            .await?,
        );
        erase_group(engine, split_db.name(), group_id, &authz).await?;
        let derived_id = proxiima_core::MemoryId::new(Uuid::parse_str(&derived)?);
        let names = |seen: &str| seen.contains(&erased);

        let mut cursor: Option<String> = None;
        let mut targets = Vec::new();
        for _ in 0..4 {
            let query = cursor
                .as_ref()
                .map_or_else(String::new, |token| format!("&cursor={token}"));
            let page = read_test_model_resource(
                &tools,
                authz.clone(),
                personal,
                &format!("proxiima://memory/{derived}/lineage?limit=1{query}"),
            )
            .await?;
            assert!(!names(&page.to_string()), "{page}");
            targets.extend(edge_targets(&page["edges"]).into_iter().map(str::to_owned));
            cursor = page["next_cursor"].as_str().map(str::to_owned);
            let Some(token) = &cursor else { break };
            let wrapped: serde_json::Value = proxiima_core::catalog::cursor::decode_token(token)
                .ok_or("a lineage cursor is a token")?;
            assert!(!names(&wrapped.to_string()), "{wrapped}");
        }
        assert!(cursor.is_none(), "the served walk ends");
        assert_eq!(targets, ["erased target", kept.as_str()]);

        let mut after = None;
        for _ in 0..4 {
            let page = engine
                .walk_memory_lineage(
                    &authz,
                    &proxiima::MemoryLineageRequest {
                        owner: personal,
                        start_memory_id: derived_id,
                        direction: proxiima::MemoryLineageDirection::Ancestors,
                        edges: proxiima::EdgeScope::Structural,
                        depth: 2,
                        limit: 1,
                        after,
                    },
                )
                .await?;
            let seen = format!("{:?} {:?}", page.edges, page.next_cursor);
            assert!(!names(&seen), "{seen}");
            after = page.next_cursor;
            if after.is_none() {
                break;
            }
        }
        assert!(after.is_none(), "the engine walk ends");

        let mut cursor = None;
        let mut listed = 0;
        for _ in 0..4 {
            let page = engine
                .read_edges(
                    &authz,
                    &proxiima::host::EdgeReadRequest {
                        filter: proxiima::host::EdgeFilter {
                            kind: None,
                            source: Some(proxiima_core::EntityRef::Memory(derived_id)),
                            target: None,
                        },
                        limit: 1,
                        cursor,
                    },
                )
                .await?;
            listed += page.edges.len();
            let seen = format!("{:?} {:?}", page.edges, page.next_cursor);
            assert!(!names(&seen), "{seen}");
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert!(cursor.is_none(), "the edge listing ends");
        assert_eq!(listed, 2, "both origins are listed");

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("erased target cursors");
}

/// An abandoned group: registered as a group, with no members, so its owner
/// may be erased.
pub(super) async fn register_abandoned_group(
    platform_url: &str,
    group: GroupId,
) -> Result<(), Box<dyn std::error::Error>> {
    let platform = sqlx::PgPool::connect(platform_url).await?;
    let mut register = platform.begin().await?;
    sqlx::query("SELECT set_config('app.proxiima_scope', 'platform', true)")
        .execute(&mut *register)
        .await?;
    proxiima_storage_pg::access::owner_registry::register_group(&mut register, group).await?;
    register.commit().await?;
    platform.close().await;
    Ok(())
}

/// Whether `reader`'s owner-scope transaction on the runtime pool sees the
/// erase witness of `erased`.
async fn witness_visible(
    pool: &sqlx::PgPool,
    reader: OwnerId,
    erased: Uuid,
) -> Result<bool, Box<dyn std::error::Error>> {
    let scope = proxiima_core::test_fixtures::owner_scope_for_tests(&[reader]);
    let mut tx = proxiima_storage_pg::begin_owner_transaction(pool, &scope).await?;
    let seen: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM proxiima_core.erased_pin_target WHERE t = $1)",
    )
    .bind(erased)
    .fetch_one(&mut *tx)
    .await?;
    tx.rollback().await?;
    Ok(seen)
}

/// Erase `group` with system authority once `member`, its only stored
/// member, has left; the erase must complete.
pub(super) async fn erase_group(
    engine: &proxiima_core::Engine,
    database: &str,
    group: GroupId,
    member: &AuthzContext,
) -> Result<(), Box<dyn std::error::Error>> {
    let admin = sqlx::PgPool::connect(&proxiima_pg_testkit::db_url(database)).await?;
    proxiima::testkit::leave_sealed_memberships(&admin, member).await?;
    admin.close().await;
    let owner = OwnerId::from(group);
    let system =
        proxiima_core::test_fixtures::authenticated_context(AuthzContext::for_subject_with_role(
            UserId::new(Uuid::now_v7()),
            [(owner, Role::admin())],
            AuthPath::System,
        ))
        .narrowed_to_owner(owner)
        .ok_or("the erase context covers the group")?;
    let outcome = engine.erase_group_owner(&system, group).await?;
    assert!(
        matches!(outcome, proxiima_core::OwnerEraseOutcome::Completed { .. }),
        "{outcome:?}"
    );
    Ok(())
}

/// The `target` of every edge in a wire edge array.
fn edge_targets(edges: &serde_json::Value) -> Vec<&str> {
    edges
        .as_array()
        .expect("edges")
        .iter()
        .filter_map(|edge| edge["target"].as_str())
        .collect()
}
