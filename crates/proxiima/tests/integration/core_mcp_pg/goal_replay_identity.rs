//! A Goal write's replay identity: an exact retry answers its stored result,
//! and a retry that changed anything the write stores never does
//! (`Proxiima.Goals.requestReplay`, `Proxiima.Goals.decomposeReplay`).

use super::goal_evidence_kinds::Env;
use super::{
    AgentMemoryApp, GroupId, OwnerId, PgStorage, Proxiima, Relation, Role, UserId, Uuid,
    call_test_model_tool, clone_split_core_db, seed_group_membership,
    server_issued_group_space_selector, space_authz,
};
use proxiima::CoreMcpError;

fn words(title: &str) -> serde_json::Value {
    serde_json::json!({"schema_id": "core/simple-text-v1", "title": title, "text": title, "body": {}})
}

fn with(mut base: serde_json::Value, extra: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Object(fields) = extra else {
        panic!("extra fields are an object");
    };
    for (key, value) in fields {
        base[key] = value;
    }
    base
}

fn conflicts(result: &Result<serde_json::Value, CoreMcpError>) -> bool {
    matches!(result, Err(err) if err.to_string().contains("IdempotencyConflict"))
}

#[tokio::test]
async fn a_modify_replay_covers_its_motivations() {
    let env = Env::new("proxiima_replay_modify_motivations")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let set = env
            .call(
                "core_goal",
                with(words("motivated"), serde_json::json!({"action": "set"})),
            )
            .await?;
        let modify = |motivations: Option<serde_json::Value>| {
            let mut args = with(
                words("motivated, revised"),
                serde_json::json!({
                    "action": "modify", "goal": set["handle"],
                    "idempotency_key": "modify-motivations",
                }),
            );
            if let Some(motivations) = motivations {
                args["motivated_by"] = motivations;
            }
            env.call("core_goal", args)
        };
        let first = modify(None).await?;
        assert_eq!(first["idempotent_replay"], false, "{first}");
        assert_eq!(modify(None).await?["handle"], first["handle"]);

        let changed = modify(Some(serde_json::json!([]))).await;
        assert!(
            conflicts(&changed),
            "a changed motivation list conflicts: {changed:?}"
        );
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("modify replay covers motivations");
}

#[tokio::test]
async fn a_decompose_replay_covers_its_whole_child_list() {
    let env = Env::new("proxiima_replay_decompose_children")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let parent = env
            .call(
                "core_goal",
                with(words("parent"), serde_json::json!({"action": "set"})),
            )
            .await?;
        let decompose = |children: Vec<serde_json::Value>| {
            env.call(
                "core_goal",
                serde_json::json!({
                    "action": "decompose", "parent_goal": parent["handle"],
                    "children": children, "idempotency_key": "decompose-children",
                }),
            )
        };
        let first = decompose(vec![words("child one"), words("child two")]).await?;
        assert_eq!(
            first["children"].as_array().map(Vec::len),
            Some(2),
            "{first}"
        );

        let shortened = decompose(vec![words("child one")]).await;
        assert!(
            conflicts(&shortened),
            "a shortened child list conflicts: {shortened:?}"
        );
        let replayed = decompose(vec![words("child one"), words("child two")]).await?;
        assert_eq!(replayed["idempotent_replay"], true, "{replayed}");
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("decompose replay covers the whole child list");
}

/// A pause and a revision of one Goal under one key are different requests,
/// whichever versions their declarations carry.
#[tokio::test]
async fn a_pause_and_a_revision_under_one_key_conflict() {
    let env = Env::new("proxiima_replay_verbs_conflict")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let set = env
            .call(
                "core_goal",
                with(words("paused"), serde_json::json!({"action": "set"})),
            )
            .await?;
        env.call(
            "core_goal",
            serde_json::json!({
                "action": "pause", "goal": set["handle"], "pending": "keep",
                "reason": "waiting on review",
                "idempotency_key": "one-key",
            }),
        )
        .await?;
        let revised = env
            .call(
                "core_goal",
                with(
                    words("revised"),
                    serde_json::json!({
                        "action": "modify", "goal": set["handle"], "idempotency_key": "one-key",
                    }),
                ),
            )
            .await;
        assert!(
            conflicts(&revised),
            "a different verb conflicts: {revised:?}"
        );
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a pause and a revision under one key conflict");
}

/// A revision an earlier release stored restated an omitted evidence list.
/// Its exact retry is answered with a typed refusal, never with a conflict.
#[tokio::test]
async fn a_retry_of_a_write_an_earlier_release_stored_is_refused_not_conflicted() {
    let env = Env::new("proxiima_replay_earlier_release")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let fact = env.remember("evidence").await?;
        let set = env
            .call(
                "core_goal",
                with(
                    words("evidenced"),
                    serde_json::json!({"action": "set", "evidence": [fact]}),
                ),
            )
            .await?;
        let modify = || {
            env.call(
                "core_goal",
                with(
                    words("evidenced, revised"),
                    serde_json::json!({
                        "action": "modify", "goal": set["handle"],
                        "idempotency_key": "modify-before-upgrade",
                    }),
                ),
            )
        };
        let first = modify().await?;
        let admin = env.admin().await?;
        let fact_id = Uuid::parse_str(&fact)?;
        // The declaration table is append-only; seed the earlier release's row
        // with its guard off, as a restore of that release's data would.
        let mut tx = admin.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        let restated = sqlx::query(
            "UPDATE proxiima_core.goal_replay_declaration
                SET declaration = (declaration - 'motivated_by')
                    || jsonb_build_object(
                        'version', 1,
                        'evidence', jsonb_build_array(jsonb_build_object('memory_id', $2::uuid)))
              WHERE goal_t = $1",
        )
        .bind(Uuid::parse_str(first["handle"].as_str().ok_or("handle")?)?)
        .bind(fact_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        admin.close().await;
        assert_eq!(restated.rows_affected(), 1);

        let retried = modify().await;
        assert!(!conflicts(&retried), "no conflict: {retried:?}");
        assert!(
            matches!(&retried, Err(err) if err.to_string().contains("earlier release")),
            "a typed refusal: {retried:?}"
        );
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("an earlier release's write is refused, not conflicted");
}

/// A member who edited a Goal through its grant and then gains the owner's
/// authority retries exactly and gets the stored edit.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one group, two authority routes and two edit verbs read best together"
)]
async fn a_goal_edit_replays_across_authority_routes() {
    let split_db = clone_split_core_db("proxiima_replay_authority_route")
        .await
        .expect("PG required for tests");
    let (runtime_url, platform_url) = (
        split_db.runtime_url().to_owned(),
        split_db.platform_url().to_owned(),
    );
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let lead = OwnerId::from(UserId::new(Uuid::now_v7()));
        let member = OwnerId::from(UserId::new(Uuid::now_v7()));
        let group = OwnerId::from(GroupId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(runtime_url.clone())
                    .store_number(0)
                    .platform_database_url(platform_url.clone())
                    .owner(lead)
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
        seed_group_membership(&pg, &group, Relation::Admin, &lead).await;
        seed_group_membership(&pg, &group, Relation::Admin, &member).await;
        let lead_authz = space_authz(lead, vec![lead, group], Role::admin());
        let space = server_issued_group_space_selector(&tools, lead_authz.clone(), lead).await;
        let lead_call = |tool: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, lead_authz.clone(), lead, tool, args)
        };
        let mut goals = Vec::new();
        for title in ["revise me", "achieve me"] {
            let set = lead_call(
                "core_goal",
                with(
                    words(title),
                    serde_json::json!({"action": "set", "space": space}),
                ),
            )
            .await?;
            lead_call(
                "core_goal",
                serde_json::json!({
                    "action": "grant_access", "goal_handle": set["goal_handle"],
                    "subject": member.into_inner(), "read_ceiling": "Fact",
                    "write_ceiling": "Fact", "works_goals": true, "manage": false,
                }),
            )
            .await?;
            goals.push(set["handle"].clone());
        }
        let edits = [
            with(
                words("revised"),
                serde_json::json!({
                    "action": "modify", "goal": goals[0], "idempotency_key": "route-modify",
                }),
            ),
            serde_json::json!({
                "action": "mark_achieved", "goal": goals[1], "idempotency_key": "route-achieve",
            }),
        ];
        // The member's own space only: the grant admits the edit.
        let through_grant = space_authz(member, vec![member], Role::admin());
        // The group's admin role: the owner's authority admits it.
        let through_owner = space_authz(member, vec![member, group], Role::admin());
        for args in edits {
            let first = call_test_model_tool(
                &tools,
                through_grant.clone(),
                member,
                "core_goal",
                args.clone(),
            )
            .await?;
            assert_eq!(first["idempotent_replay"], false, "{first}");
            let replayed = call_test_model_tool(
                &tools,
                through_owner.clone(),
                member,
                "core_goal",
                args.clone(),
            )
            .await?;
            assert_eq!(replayed["handle"], first["handle"], "{args}");
            assert_eq!(replayed["idempotent_replay"], true, "{replayed}");
        }
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("a Goal edit replays across authority routes");
}
