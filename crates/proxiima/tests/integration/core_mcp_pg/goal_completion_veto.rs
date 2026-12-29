//! A host veto on a working guest's Goal reads refuses that guest's
//! achievement, whose entry read asks it, while the guest still reads the
//! Goal through its grant: the read offers that guest no achievement
//! (`Proxiima.Goals.completionOffered`), and everyone else keeps theirs.

use super::*;
use proxiima::spiice::{AuthorizationHook, AuthzInput, AuthzOperation, AuthzVeto};
use std::sync::Mutex;

/// Subjects the hook denies every Goal read. Each test uses fresh subjects.
static GOAL_READ_VETOED: Mutex<Vec<UserId>> = Mutex::new(Vec::new());

#[derive(Debug)]
struct GoalReadVetoHook;

impl AuthorizationHook for GoalReadVetoHook {
    fn veto(&self, input: &AuthzInput<'_>) -> Result<(), AuthzVeto> {
        let vetoed = GOAL_READ_VETOED
            .lock()
            .expect("veto set")
            .contains(&input.authz.subject());
        if vetoed && matches!(input.operation, AuthzOperation::GoalRead) {
            return Err(AuthzVeto("host veto on Goal reads".into()));
        }
        Ok(())
    }
}

struct GoalReadVetoApp;

impl SpiiceBundle for GoalReadVetoApp {
    fn register(registry: &mut SpiiceRegistry) -> Result<(), proxiima_core::SpiiceRegistryError> {
        registry.add_authorization_hook(Arc::new(GoalReadVetoHook));
        Ok(())
    }

    fn migrators() -> Vec<NamedMigrator> {
        Vec::new()
    }
}

impl SpiiceApp for GoalReadVetoApp {
    fn app_info() -> AppInfo {
        AppInfo {
            id: "goal-read-veto-test",
            title: "Goal Read Veto Test",
            version: "1",
        }
    }
}

/// `may_mark_achieved` of `series` on `who`'s direct read and on its row of
/// the paged Goal read.
async fn offered(
    tools: &CoreMcpTools,
    authz: &ResolvedAuthz,
    who: OwnerId,
    series: &str,
) -> Result<(serde_json::Value, serde_json::Value), Box<dyn std::error::Error>> {
    let read = read_test_model_resource(
        tools,
        authz.clone(),
        who,
        &format!("proxiima://goal/{series}"),
    )
    .await?;
    let page = read_test_model_resource(
        tools,
        authz.clone(),
        who,
        "proxiima://goals?include_text=true",
    )
    .await?;
    let row = page["goals"]
        .as_array()
        .ok_or("goals")?
        .iter()
        .find(|row| row["handle"] == series)
        .ok_or_else(|| format!("{series} is listed for {who:?}: {page}"))?;
    Ok((
        read["may_mark_achieved"].clone(),
        row["may_mark_achieved"].clone(),
    ))
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one story keeps each reader's offer beside the write it predicts"
)]
async fn a_guest_the_host_denies_goal_reads_is_offered_no_achievement() {
    let db = clone_split_core_db("proxiima_goal_completion_veto")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let built = Proxiima::<GoalReadVetoApp>::app()
            .configure(|b| {
                b.database_url(db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(db.platform_url().to_owned())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let owner_authz = stored(db.name(), space_authz(owner, vec![owner], Role::admin())).await?;
        let created = call_test_model_tool(
            &tools,
            owner_authz.clone(),
            owner,
            "core_goal",
            serde_json::json!({
                "action": "set", "schema_id": "core/simple-text-v1",
                "title": "closable", "text": "closable", "body": {},
                "idempotency_key": "closable",
            }),
        )
        .await?;
        let goal = created["handle"].as_str().ok_or("handle")?.to_owned();
        let series = created["goal_handle"]
            .as_str()
            .ok_or("goal_handle")?
            .to_owned();
        let (worker, vetoed) = (
            OwnerId::from(UserId::new(Uuid::now_v7())),
            OwnerId::from(UserId::new(Uuid::now_v7())),
        );
        for guest in [worker, vetoed] {
            call_test_model_tool(
                &tools,
                owner_authz.clone(),
                owner,
                "core_goal",
                serde_json::json!({
                    "action": "grant_access", "goal": series,
                    "subject": guest.into_inner(), "read_ceiling": "Perspective",
                    "write_ceiling": "Perspective", "works_goals": true, "manage": false,
                }),
            )
            .await?;
        }
        GOAL_READ_VETOED
            .lock()
            .expect("veto set")
            .push(vetoed.as_user());
        let guest_authz = |guest: OwnerId| space_authz(guest, vec![guest], Role::viewer());
        let yes = (serde_json::json!(true), serde_json::json!(true));

        // The owner and the working guest the host admits are offered it.
        assert_eq!(offered(&tools, &owner_authz, owner, &series).await?, yes);
        assert_eq!(
            offered(&tools, &guest_authz(worker), worker, &series).await?,
            yes
        );
        // The vetoed guest still reads the Goal and its row through its
        // grant, and is offered nothing.
        assert_eq!(
            offered(&tools, &guest_authz(vetoed), vetoed, &series).await?,
            (serde_json::json!(false), serde_json::json!(false))
        );
        // As the write it would make is refused, and writes nothing.
        call_test_model_tool(
            &tools,
            guest_authz(vetoed),
            vetoed,
            "core_goal",
            serde_json::json!({
                "action": "mark_achieved", "goal": goal, "evidence": [],
                "idempotency_key": "vetoed-achieves",
            }),
        )
        .await
        .expect_err("the host's Goal read veto refuses the achievement");
        let head = read_test_model_resource(
            &tools,
            owner_authz.clone(),
            owner,
            &format!("proxiima://goal/{series}"),
        )
        .await?;
        assert_eq!(
            (&head["goal"], &head["state"]),
            (&serde_json::json!(goal), &serde_json::json!("Active"))
        );
        // The admitted guest's write, the control, closes the Goal.
        call_test_model_tool(
            &tools,
            guest_authz(worker),
            worker,
            "core_goal",
            serde_json::json!({
                "action": "mark_achieved", "goal": goal, "evidence": [],
                "idempotency_key": "worker-achieves",
            }),
        )
        .await?;
        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("a vetoed guest is offered no achievement");
}
