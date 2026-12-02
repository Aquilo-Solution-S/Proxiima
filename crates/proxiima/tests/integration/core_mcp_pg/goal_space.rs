//! A listed goal, and the single-goal read, name the space the goal lives in;
//! a goal write answers with the owner it wrote the version in.

use super::{
    AgentMemoryApp, GroupId, OwnerId, PgStorage, Proxiima, Relation, Role, UserId, Uuid,
    call_test_model_tool, clone_split_core_db, read_test_model_resource, seed_group_membership,
    server_issued_group_space_selector, space_authz,
};

#[tokio::test]
#[allow(clippy::too_many_lines)] // one group fixture, a set and an edit per space
async fn a_goal_names_the_space_it_lives_in() {
    let split_db = clone_split_core_db("proxiima_goal_space")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let member = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(member)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let scope = proxiima_storage_pg::PgPlatformScope::new(
            sqlx::PgPool::connect(&platform_url).await?,
            &["proxiima_core"],
        )
        .await?;
        let pg = PgStorage::connect_with_config(
            &runtime_url,
            proxiima_storage_pg::PgPoolConfig::from_env()?,
            proxiima_storage_pg::PgTuning::from_env()?,
            scope,
            0,
        )
        .await?;
        seed_group_membership(&pg, &group, Relation::Admin, &member).await;
        let authz = space_authz(member, vec![member, group], Role::admin());
        let group_key = server_issued_group_space_selector(&tools, authz.clone(), member).await;

        let mut sets = Vec::new();
        for (title, space, owner) in [
            ("own goal", "current", member),
            ("group goal", group_key.as_str(), group),
        ] {
            let set = call_test_model_tool(
                &tools,
                authz.clone(),
                member,
                "core_goal",
                serde_json::json!({
                    "action": "set", "space": space, "schema_id": "core/simple-text-v1",
                    "title": title, "text": title, "body": {},
                }),
            )
            .await?;
            assert_eq!(
                set["owner"],
                owner.into_inner().to_string(),
                "{title}: {set}"
            );
            // An edit without `space` writes the next version in the goal's own owner.
            let paused = call_test_model_tool(
                &tools,
                authz.clone(),
                member,
                "core_goal",
                serde_json::json!({
                    "action": "pause", "goal": set["handle"], "pending": "keep",
                }),
            )
            .await?;
            assert_ne!(paused["handle"], set["handle"], "{title}: {paused}");
            assert_eq!(
                paused["owner"],
                owner.into_inner().to_string(),
                "{title} paused: {paused}"
            );
            sets.push((
                title,
                space,
                set["goal_handle"].as_str().ok_or("handle")?.to_owned(),
            ));
        }

        let list =
            read_test_model_resource(&tools, authz.clone(), member, "proxiima://goals").await?;
        for (title, space, series) in &sets {
            let row = list["goals"]
                .as_array()
                .ok_or("goals")?
                .iter()
                .find(|row| row["handle"] == series.as_str())
                .ok_or_else(|| format!("{title} is listed: {list}"))?;
            assert_eq!(row["space"], *space, "{title} in the list");
            let single = read_test_model_resource(
                &tools,
                authz.clone(),
                member,
                &format!("proxiima://goal/{series}"),
            )
            .await?;
            assert_eq!(single["space"], *space, "{title} read alone");
        }

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("goal space test failed");
}
