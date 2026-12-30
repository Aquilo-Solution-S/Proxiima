//! A goal listed with its text, and the single-goal read, name the space the goal lives in;
//! a goal write answers with the owner it wrote the version in.

use super::decisions::{Shop, TestResult};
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
        let mut heads = Vec::new();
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
                    "reason": "waiting on review",
                }),
            )
            .await?;
            assert_ne!(paused["handle"], set["handle"], "{title}: {paused}");
            assert_eq!(
                paused["owner"],
                owner.into_inner().to_string(),
                "{title} paused: {paused}"
            );
            heads.push(paused["handle"].as_str().ok_or("head")?.to_owned());
            sets.push((
                title,
                space,
                set["goal_handle"].as_str().ok_or("handle")?.to_owned(),
            ));
        }

        let list = read_test_model_resource(
            &tools,
            authz.clone(),
            member,
            "proxiima://goals?include_text=true",
        )
        .await?;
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

        // A second goal in the group space (motivated by a Perspective in that
        // group) gives us multi-page pagination, combined `space` + `state`
        // filtering, and a check that filtering by `space` preserves both
        // guest-granted goals and published motivations belonging to that owner.
        let group_fact = call_test_model_tool(
            &tools,
            authz.clone(),
            member,
            "core_remember",
            serde_json::json!({
                "space": group_key.as_str(),
                "title": "group fact",
                "body": "group fact body",
            }),
        )
        .await?;
        let group_perspective = call_test_model_tool(
            &tools,
            authz.clone(),
            member,
            "core_interpret",
            serde_json::json!({
                "space": group_key.as_str(),
                "claim": "group stance behind active goal",
                "confidence": 85,
                "subjects": [group_fact["handle"]],
            }),
        )
        .await?;
        let group_perspective_id = group_perspective["handle"]
            .as_str()
            .ok_or("group perspective handle")?
            .to_owned();
        let group_active = call_test_model_tool(
            &tools,
            authz.clone(),
            member,
            "core_goal",
            serde_json::json!({
                "action": "set",
                "space": group_key.as_str(),
                "schema_id": "core/simple-text-v1",
                "title": "group active goal",
                "text": "group active goal",
                "body": {},
                "motivated_by": [group_perspective_id.as_str()],
            }),
        )
        .await?;
        let group_active_series = group_active["goal_handle"]
            .as_str()
            .ok_or("group active handle")?
            .to_owned();

        // A guest-granted goal in another owner appears in an unfiltered
        // `proxiima://goals` listing, and stays out of any single-space filter.
        let stranger = OwnerId::from(UserId::new(Uuid::now_v7()));
        let stranger_authz = space_authz(stranger, vec![stranger], Role::admin());
        let stranger_goal = call_test_model_tool(
            &tools,
            stranger_authz.clone(),
            stranger,
            "core_goal",
            serde_json::json!({
                "action": "set", "schema_id": "core/simple-text-v1",
                "title": "shared stranger goal", "text": "shared stranger goal", "body": {},
            }),
        )
        .await?;
        let stranger_series = stranger_goal["goal_handle"]
            .as_str()
            .ok_or("stranger goal handle")?
            .to_owned();
        call_test_model_tool(
            &tools,
            stranger_authz.clone(),
            stranger,
            "core_goal",
            serde_json::json!({
                "action": "grant_access",
                "goal": stranger_series,
                "subject": member.into_inner().to_string(),
                "read_ceiling": "None",
                "write_ceiling": "None",
                "works_goals": false,
                "manage": false,
            }),
        )
        .await?;

        // A second member with a Fact-only role in `group` (no owner-level Goal
        // or Perspective read) who holds an explicit guest grant on
        // `group_active` plus a published motivating Perspective must see the
        // exact same row and `motivated_by` under `?space=<group>` as in the
        // unfiltered listing, while excluding `stranger`'s guest-granted goal.
        let fact_only_member = OwnerId::from(UserId::new(Uuid::now_v7()));
        let fact_only_role = Role::new(
            proxiima_core::access::AccessCeiling::Fact,
            proxiima_core::access::AccessCeiling::None,
        )
        .expect("fact-only role");
        let fact_only_authz = space_authz(
            fact_only_member,
            vec![fact_only_member, group],
            fact_only_role,
        );
        call_test_model_tool(
            &tools,
            authz.clone(),
            member,
            "core_goal",
            serde_json::json!({
                "action": "grant_access",
                "goal": group_active_series.as_str(),
                "subject": fact_only_member.into_inner().to_string(),
                "read_ceiling": "Perspective",
                "write_ceiling": "None",
                "works_goals": false,
                "manage": false,
            }),
        )
        .await?;
        call_test_model_tool(
            &tools,
            authz.clone(),
            member,
            "core_goal",
            serde_json::json!({
                "action": "publish",
                "goal": group_active_series.as_str(),
                "memory": group_perspective_id.as_str(),
                "permitted_use": "Read",
            }),
        )
        .await?;
        call_test_model_tool(
            &tools,
            stranger_authz,
            stranger,
            "core_goal",
            serde_json::json!({
                "action": "grant_access",
                "goal": stranger_series.as_str(),
                "subject": fact_only_member.into_inner().to_string(),
                "read_ceiling": "None",
                "write_ceiling": "None",
                "works_goals": false,
                "manage": false,
            }),
        )
        .await?;

        let own_series = sets[0].2.as_str();
        let group_paused_series = sets[1].2.as_str();
        let handles_of = |value: &serde_json::Value| -> Vec<String> {
            value["goals"]
                .as_array()
                .expect("goals array")
                .iter()
                .map(|row| row["handle"].as_str().expect("handle").to_owned())
                .collect()
        };

        // Omitted `space` lists every readable space, including guest-granted goals.
        let all =
            read_test_model_resource(&tools, authz.clone(), member, "proxiima://goals").await?;
        let all_handles = handles_of(&all);
        let restricted = read_test_model_resource(
            &tools,
            authz
                .clone()
                .with_tool_scope(super::palette_of(&["resource:goals"])),
            member,
            "proxiima://goals",
        )
        .await?;
        assert_eq!(handles_of(&restricted), all_handles);
        for row in restricted["goals"].as_array().ok_or("goals")? {
            assert_eq!(row["kind"], "Goal");
            assert!(row.get("uri").is_none(), "{row}");
        }

        for expected in [
            own_series,
            group_paused_series,
            group_active_series.as_str(),
            stranger_series.as_str(),
        ] {
            assert!(
                all_handles.iter().any(|h| h == expected),
                "unfiltered list missing {expected}: {all}"
            );
        }

        // `space=current` and `space=<member-uuid>` return only `member`'s own goals.
        for own_uri in [
            "proxiima://goals?space=current&include_text=true".to_owned(),
            format!(
                "proxiima://goals?space={}&include_text=true",
                member.into_inner()
            ),
        ] {
            let own_only =
                read_test_model_resource(&tools, authz.clone(), member, &own_uri).await?;
            assert_eq!(handles_of(&own_only), vec![own_series], "{own_uri}");
            assert_eq!(own_only["goals"][0]["space"], "current");
        }

        // `space=<group>` returns only the group's goals, and composes with `state`.
        let group_only = read_test_model_resource(
            &tools,
            authz.clone(),
            member,
            &format!("proxiima://goals?space={group_key}&include_text=true"),
        )
        .await?;
        let mut group_handles = handles_of(&group_only);
        group_handles.sort();
        let mut expected_group = vec![group_paused_series.to_owned(), group_active_series.clone()];
        expected_group.sort();
        assert_eq!(group_handles, expected_group, "group space filter");
        assert!(
            group_only["goals"]
                .as_array()
                .expect("goals")
                .iter()
                .all(|row| row["space"] == group_key)
        );

        let group_active_only = read_test_model_resource(
            &tools,
            authz.clone(),
            member,
            &format!("proxiima://goals?space={group_key}&state=Active"),
        )
        .await?;
        assert_eq!(
            handles_of(&group_active_only),
            vec![group_active_series.as_str()]
        );

        // Keyset pagination stays within the selected space and fails closed
        // when replayed under a different or omitted `space`.
        let page1 = read_test_model_resource(
            &tools,
            authz.clone(),
            member,
            &format!("proxiima://goals?space={group_key}&limit=1"),
        )
        .await?;
        assert_eq!(page1["has_more"], serde_json::json!(true));
        let cursor = page1["next_cursor"].as_str().ok_or("next_cursor")?;
        let page2 = read_test_model_resource(
            &tools,
            authz.clone(),
            member,
            &format!(
                "proxiima://goals?space={group_key}&limit=1&cursor={cursor}&include_text=true"
            ),
        )
        .await?;
        assert_eq!(page2["has_more"], serde_json::json!(false));
        assert!(page1["goals"][0].get("text").is_none());
        assert!(page2["goals"][0].get("text").is_some());
        let mut paged_handles = handles_of(&page1);
        paged_handles.extend(handles_of(&page2));
        paged_handles.sort();
        assert_eq!(paged_handles, expected_group);

        for wrong_uri in [
            format!("proxiima://goals?space=current&limit=1&cursor={cursor}"),
            format!("proxiima://goals?limit=1&cursor={cursor}"),
        ] {
            let err = read_test_model_resource(&tools, authz.clone(), member, &wrong_uri)
                .await
                .expect_err("replaying a space-scoped cursor under another space must fail");
            assert!(
                err.to_string().contains("does not match"),
                "{wrong_uri}: {err}"
            );
        }

        // Unknown / non-role spaces (including a guest goal's owner) and
        // unknown query parameters fail closed.
        let stranger_err = read_test_model_resource(
            &tools,
            authz.clone(),
            member,
            &format!("proxiima://goals?space={}", stranger.into_inner()),
        )
        .await
        .expect_err("inaccessible space must be refused");
        assert!(
            stranger_err.to_string().contains("unknown memory space"),
            "{stranger_err}"
        );
        let unknown_param_err =
            read_test_model_resource(&tools, authz.clone(), member, "proxiima://goals?unknown=1")
                .await
                .expect_err("unknown query param must be refused");
        assert!(
            unknown_param_err.to_string().contains("unknown"),
            "{unknown_param_err}"
        );

        // Fact-only member sees both guest-granted goals when unfiltered, and
        // under `?space=<group>` keeps `group_active` with its published
        // `motivated_by` while excluding `stranger`'s guest-granted goal.
        let compact = read_test_model_resource(
            &tools,
            fact_only_authz.clone(),
            fact_only_member,
            "proxiima://goals",
        )
        .await?;
        let guest_all = read_test_model_resource(
            &tools,
            fact_only_authz.clone(),
            fact_only_member,
            "proxiima://goals?include_text=true",
        )
        .await?;
        assert_eq!(handles_of(&compact), handles_of(&guest_all));
        for row in compact["goals"].as_array().ok_or("goals")? {
            let single = read_test_model_resource(
                &tools,
                fact_only_authz.clone(),
                fact_only_member,
                row["uri"].as_str().ok_or("guest detail URI")?,
            )
            .await?;
            assert_eq!(single["handle"], row["handle"]);
            assert_eq!(single["title"], row["title"]);
            assert_eq!(single["state"], row["state"]);
            assert!(row.get("text").is_none());
        }
        let mut guest_all_handles = handles_of(&guest_all);
        guest_all_handles.sort();
        let mut expected_guest_all = vec![group_active_series.clone(), stranger_series.clone()];
        expected_guest_all.sort();
        assert_eq!(guest_all_handles, expected_guest_all, "{guest_all}");
        let guest_unfiltered_row = guest_all["goals"]
            .as_array()
            .expect("goals")
            .iter()
            .find(|row| row["handle"] == group_active_series.as_str())
            .expect("group active row in unfiltered guest list");
        assert_eq!(
            guest_unfiltered_row["motivated_by"],
            serde_json::json!([group_perspective_id.as_str()])
        );

        let guest_group = read_test_model_resource(
            &tools,
            fact_only_authz.clone(),
            fact_only_member,
            &format!("proxiima://goals?space={group_key}&include_text=true"),
        )
        .await?;
        assert_eq!(
            handles_of(&guest_group),
            vec![group_active_series.as_str()],
            "{guest_group}"
        );
        assert_eq!(
            guest_group["goals"][0], *guest_unfiltered_row,
            "filtering by space must preserve the row's visible fields identically"
        );

        // A recall finds by their words the Goals the listing of that space
        // shows the same caller, and no other.
        let active = group_active["handle"].as_str().ok_or("active head")?;
        let (own, paused) = (heads[0].as_str(), heads[1].as_str());
        let strangers = stranger_goal["handle"].as_str().ok_or("stranger head")?;
        let of_group = Some(group_key.as_str());
        for (reader, reader_authz, space, wanted) in [
            (member, &authz, Some("current"), vec![own]),
            (member, &authz, of_group, vec![active, paused]),
            (member, &authz, None, vec![strangers, active, paused, own]),
            (fact_only_member, &fact_only_authz, of_group, vec![active]),
            (
                fact_only_member,
                &fact_only_authz,
                None,
                vec![strangers, active],
            ),
        ] {
            let recalled = call_test_model_tool(
                &tools,
                reader_authz.clone(),
                reader,
                "core_recall",
                serde_json::json!({"query": "goal", "kind": "Goal", "space": space}),
            )
            .await?;
            let shown: Vec<&str> = recalled["sketches"]
                .as_array()
                .ok_or("sketches")?
                .iter()
                .filter_map(|sketch| sketch["handle"].as_str())
                .collect();
            assert_eq!(shown, wanted, "{space:?}: {recalled}");
        }

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("goal space test failed");
}

/// A person holds a Goal through a grant of their own and one of their group.
/// The list shows it once, and it takes one place of the page.
#[tokio::test]
async fn a_goal_granted_twice_takes_one_place_of_a_page() -> TestResult {
    let shop = Shop::new("proxiima_goal_granted_twice").await?;
    let result: TestResult = async {
        let mut shared = Vec::new();
        for title in ["one", "two", "three", "four"] {
            let set = shop
                .call(
                    "core_goal",
                    serde_json::json!({
                        "action": "set", "schema_id": "core/simple-text-v1",
                        "title": title, "text": title,
                    }),
                )
                .await?;
            let goal = set["goal_handle"].as_str().ok_or("goal")?.to_owned();
            for subject in [shop.colleague, shop.group] {
                shop.call(
                    "core_goal",
                    serde_json::json!({
                        "action": "grant_access", "goal": goal,
                        "subject": subject.into_inner(),
                        "read_ceiling": "None", "write_ceiling": "None",
                    }),
                )
                .await?;
            }
            shared.insert(0, goal);
        }

        let page = async |after: &str| -> TestResult<(Vec<String>, serde_json::Value)> {
            let page = shop
                .env
                .read_as_member(
                    shop.colleague,
                    &shop.theirs,
                    &format!("proxiima://goals?limit=3{after}"),
                )
                .await?;
            let goals = page["goals"].as_array().ok_or("goals")?;
            let handles = goals.iter().filter_map(|goal| goal["handle"].as_str());
            Ok((
                handles.map(str::to_owned).collect(),
                page["next_cursor"].clone(),
            ))
        };
        let (first, next) = page("").await?;
        assert_eq!(first, shared[..3], "newest first");
        let cursor = next.as_str().ok_or("a fourth Goal follows")?;
        let (second, next) = page(&format!("&cursor={cursor}")).await?;
        assert_eq!(second, shared[3..]);
        assert_eq!(next, serde_json::Value::Null);
        Ok(())
    }
    .await;
    shop.env.shutdown().await;
    result
}
