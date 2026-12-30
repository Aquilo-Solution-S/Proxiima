//! A decomposition that names no space puts its children in the parent's own
//! space; a caller outside that space finds no such Goal.

use super::{
    AgentMemoryApp, GroupId, OwnerId, PgStorage, Proxiima, Relation, Role, UserId, Uuid,
    call_test_model_tool, clone_split_core_db, seed_group_membership,
    server_issued_group_space_selector, space_authz,
};

fn decompose(parent: &serde_json::Value, key: &str) -> serde_json::Value {
    serde_json::json!({
        "action": "decompose", "goal": parent,
        "children": [{
            "schema_id": "core/simple-text-v1", "title": "child", "text": "child", "body": {},
        }],
        "idempotency_key": key,
    })
}

#[tokio::test]
async fn a_decomposition_without_space_stays_in_the_parents_space() {
    let split_db = clone_split_core_db("proxiima_goal_decompose_space")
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
        let outsider = OwnerId::from(UserId::new(Uuid::now_v7()));
        let outsider_authz = space_authz(outsider, vec![outsider], Role::admin());

        for (title, space, owner) in [
            ("own goal", "current", member),
            ("group goal", group_key.as_str(), group),
        ] {
            let parent = call_test_model_tool(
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
            let decomposed = call_test_model_tool(
                &tools,
                authz.clone(),
                member,
                "core_goal",
                decompose(&parent["handle"], &format!("decompose-{title}")),
            )
            .await?;
            assert_eq!(
                decomposed["children"][0]["owner"],
                owner.into_inner().to_string(),
                "{title}: {decomposed}"
            );
            // One refusal for no Goal at all and for one outside the
            // caller's reach, however it is named.
            let absent = serde_json::json!(uuid::Uuid::now_v7());
            for (case, caller, authz, named) in [
                ("absent", member, &authz, &absent),
                ("outsider", outsider, &outsider_authz, &parent["handle"]),
                (
                    "outsider, series",
                    outsider,
                    &outsider_authz,
                    &parent["goal_handle"],
                ),
            ] {
                let refusal = call_test_model_tool(
                    &tools,
                    authz.clone(),
                    caller,
                    "core_goal",
                    decompose(named, &format!("{case}-{title}")),
                )
                .await
                .expect_err("no Goal version the caller may edit");
                assert_eq!(
                    refusal.to_string(),
                    "tool error (NotFound): Goal not found",
                    "{title}, {case}"
                );
            }
        }

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("goal decompose space test failed");
}
