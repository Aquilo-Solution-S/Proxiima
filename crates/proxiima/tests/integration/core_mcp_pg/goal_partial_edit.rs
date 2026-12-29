//! `core_goal` `modify` takes only what changes. What it leaves out stays as
//! the version it edits has it.

use super::goal_evidence_kinds::{Env, handle_of};
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[tokio::test]
async fn an_edit_keeps_every_field_it_does_not_name() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let env = Env::new("proxiima_goal_partial_edit")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let fact = env.remember("ground").await?;
        let edit = async |goal: &str, named: Value| {
            let mut args = named;
            args["action"] = json!("modify");
            args["goal"] = json!(goal);
            env.call("core_goal", args).await
        };
        let shown = async |goal: &str| -> TestResult<Value> {
            let read = env.read(&format!("proxiima://goal/{goal}")).await?;
            Ok(json!([
                read["schema_id"],
                read["title"],
                read["text"],
                read["evidence"]
            ]))
        };

        let set = env
            .call(
                "core_goal",
                json!({
                    "action": "set", "schema_id": "core/simple-text-v1", "title": "paint",
                    "text": "paint the fence", "evidence": [fact],
                }),
            )
            .await?;
        let set = handle_of(&set)?;
        let evidence = shown(&set).await?[3].clone();

        let nothing = edit(&set, json!({})).await.expect_err("names no change");
        assert!(
            nothing.to_string().contains("names no field to change"),
            "{nothing}"
        );

        let text = json!({"text": "paint the gate", "idempotency_key": "text"});
        let retext = edit(&set, text.clone()).await?;
        let gate = handle_of(&retext)?;
        assert_eq!(
            shown(&gate).await?,
            json!(["core/simple-text-v1", "paint", "paint the gate", evidence])
        );
        let retried = edit(&set, text).await?;
        assert_eq!(retried["handle"], retext["handle"], "one request");
        assert_eq!(retried["idempotent_replay"], json!(true));

        let retitled = handle_of(&edit(&gate, json!({"title": "gate"})).await?)?;
        let bare = handle_of(&edit(&retitled, json!({"evidence": []})).await?)?;
        assert_eq!(
            shown(&bare).await?,
            json!(["core/simple-text-v1", "gate", "paint the gate", []])
        );

        // A Goal read does not show a body, so an edit never keeps one unsaid.
        let task = env
            .call(
                "core_goal",
                json!({
                    "action": "set", "schema_id": "core/task-v1", "title": "call",
                    "text": "call the roofer", "body": {"due_at": null, "priority": "High"},
                }),
            )
            .await?;
        let task = handle_of(&task)?;
        let unsaid = edit(&task, json!({"title": "ring"}))
            .await
            .expect_err("a body left out");
        assert!(unsaid.to_string().contains("send `body` whole"), "{unsaid}");
        let low = json!({"body": {"due_at": null, "priority": "Low"}});
        let low = handle_of(&edit(&task, low).await?)?;
        assert_eq!(
            shown(&low).await?,
            json!(["core/task-v1", "call", "call the roofer", []])
        );
        let admin = env.admin().await?;
        let priority: String = sqlx::query_scalar(
            "SELECT priority::text FROM proxiima_core.task_goal_v1 WHERE t = $1",
        )
        .bind(uuid::Uuid::parse_str(&low)?)
        .fetch_one(&admin)
        .await?;
        admin.close().await;
        assert_eq!(priority, "Low");
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("an edit changes what it names");
}
