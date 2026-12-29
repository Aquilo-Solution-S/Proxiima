//! A field that names a Goal series takes the series' own UUID or that of any
//! version the caller reads, as `proxiima://goal/{id}` does.

use super::goal_evidence_kinds::Env;
use super::goal_evidence_kinds::handle_of;
use serde_json::json;
use uuid::Uuid;

const WORK: &str = "SELECT count(*) FROM proxiima_core.goal_work_binding WHERE goal_handle = $1";

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

impl Env {
    /// A started Goal: its series, its first version and its latest.
    async fn started_goal(&self, title: &str) -> TestResult<(String, String, String)> {
        let set = self
            .call(
                "core_goal",
                json!({"action": "set", "schema_id": "core/simple-text-v1", "title": title, "text": title}),
            )
            .await?;
        let first = handle_of(&set)?;
        let started = self
            .call("core_goal", json!({"action": "start", "goal": first}))
            .await?;
        let series = set["goal_handle"].as_str().ok_or("goal_handle")?.to_owned();
        Ok((series, first, handle_of(&started)?))
    }

    async fn count(&self, rows_of: &'static str, goal: &str) -> TestResult<i64> {
        let admin = self.admin().await?;
        let rows = sqlx::query_scalar(rows_of)
            .bind(Uuid::parse_str(goal)?)
            .fetch_one(&admin)
            .await?;
        admin.close().await;
        Ok(rows)
    }
}

#[tokio::test]
async fn sharing_a_goal_takes_its_series_or_any_version() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let env = Env::new("proxiima_goal_either_id_share")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let (series, first, latest) = env.started_goal("shared").await?;
        let guest = Uuid::now_v7();
        let fact = env.remember("ground").await?;
        let note = env.derive("work", &fact).await?;
        let work = env.read(&format!("proxiima://memory/{note}")).await?["series"].clone();
        let revised = env
            .call(
                "core_derive",
                json!({
                    "kind": "Abstraction", "title": "work", "body": "more work",
                    "source_handles": [fact], "supersedes": note, "idempotency_key": "revised",
                }),
            )
            .await?;
        let revised = handle_of(&revised)?;

        // Each pair opens with an outdated version and closes with the latest.
        for (rows_of, open, close) in [
            (
                "SELECT count(*) FROM proxiima_core.goal_access_grant WHERE goal_handle = $1",
                json!({"action": "grant_access", "subject": guest, "read_ceiling": "None", "write_ceiling": "None"}),
                json!({"action": "revoke_access", "subject": guest}),
            ),
            (
                "SELECT count(*) FROM proxiima_core.goal_memory_publication WHERE goal_handle = $1",
                json!({"action": "publish", "memory": note, "permitted_use": "Read"}),
                json!({"action": "unpublish", "memory": note}),
            ),
            (
                WORK,
                json!({"action": "bind_work", "memory": work}),
                json!({"action": "unbind_work", "memory": note}),
            ),
            (
                WORK,
                json!({"action": "bind_work", "memory": revised}),
                json!({"action": "unbind_work", "memory": work}),
            ),
        ] {
            for (mut args, goal, rows) in [(open, &first, 1), (close, &latest, 0)] {
                args["goal"] = json!(goal);
                let answer = env.call("core_goal", args.clone()).await?;
                assert_eq!(answer["goal_handle"], json!(series), "{args}");
                assert_eq!(env.count(rows_of, &series).await?, rows, "{args}");
            }
        }
        let mut bound = 0;
        for tool in [
            ("core_derive", json!({"kind": "Abstraction", "title": "in the goal", "body": "in the goal", "source_handles": [fact]})),
            ("core_interpret", json!({"claim": "in the goal", "confidence": 80, "subjects": [note]})),
        ] {
            let (name, mut args) = tool;
            args["working_goal"] = json!(first);
            let by_version = env.call(name, args.clone()).await?;
            bound += 1;
            assert_eq!(env.count(WORK, &series).await?, bound, "{name}: the Goal's own work");
            args["working_goal"] = json!(series);
            let by_series = env.call(name, args).await?;
            assert_eq!(by_series["handle"], by_version["handle"], "{name}");
            assert_eq!(by_series["idempotent_replay"], json!(true), "{name}");
        }
        let claim = env.interpret("copied into the goal", &fact).await?;
        let fork = |goal: &str| json!({"source": claim, "working_goal": goal, "idempotency_key": "fork"});
        let by_version = env.call("core_fork", fork(&first)).await?;
        assert_eq!(env.count(WORK, &series).await?, bound + 1, "core_fork: the Goal's own work");
        let retried = env.call("core_fork", fork(&series)).await?;
        assert_eq!(retried["memory"], by_version["memory"], "one request");
        assert_eq!(retried["idempotent_replay"], json!(true));
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("each version of a Goal names the Goal it shares");
}

#[tokio::test]
async fn a_goal_waits_on_and_follows_the_series_a_version_names() {
    if proxiima_pg_testkit::admin_url_or_skip().is_none() {
        return;
    }
    let env = Env::new("proxiima_goal_either_id_order")
        .await
        .expect("PG required for tests");
    let result: TestResult = async {
        let (paint, paint_first, paint_latest) = env.started_goal("paint").await?;
        let (fence, fence_first, fence_latest) = env.started_goal("fence").await?;
        env.call("core_goal", json!({"action": "mark_achieved", "goal": fence_latest}))
            .await?;
        let set = |key: &str, waits_on: &[&String], follows: &String| {
            json!({
                "action": "set", "schema_id": "core/simple-text-v1", "title": "open", "text": "open",
                "prerequisites": waits_on, "follows": follows, "idempotency_key": key,
            })
        };
        let open = env.call("core_goal", set("k", &[&paint_first], &fence_first)).await?;
        let read = env.read(&format!("proxiima://goal/{}", handle_of(&open)?)).await?;
        assert_eq!(read["prerequisites"], json!([paint]));
        assert_eq!(read["follows"], json!(fence));

        // The request is the series it names: either spelling is its retry.
        let retried = env.call("core_goal", set("k", &[&paint], &fence)).await?;
        assert_eq!(retried["handle"], open["handle"]);
        assert_eq!(retried["idempotent_replay"], json!(true));
        // Two versions of one Goal are one prerequisite named twice.
        let twice = env
            .call("core_goal", set("twice", &[&paint_first, &paint_latest], &fence))
            .await
            .expect_err("one series named twice");
        assert!(twice.to_string().contains("duplicate goal prerequisite"), "{twice}");

        let (_, _, shop) = env.started_goal("shop").await?;
        let edit = env
            .call(
                "core_goal",
                json!({
                    "action": "modify", "goal": shop, "schema_id": "core/simple-text-v1",
                    "title": "shop", "text": "shop", "prerequisites": [paint_latest],
                }),
            )
            .await?;
        let read = env.read(&format!("proxiima://goal/{}", handle_of(&edit)?)).await?;
        assert_eq!(read["prerequisites"], json!([paint]));
        let shelf = |waits_on: &[&String]| {
            json!({
                "schema_id": "core/simple-text-v1", "title": "shelf", "text": "shelf",
                "prerequisites": waits_on,
            })
        };
        let split = env
            .call(
                "core_goal",
                json!({
                    "action": "decompose", "goal": handle_of(&edit)?, "idempotency_key": "split",
                    "children": [shelf(&[&paint_first, &fence_first]), shelf(&[]), shelf(&[&fence_first])],
                }),
            )
            .await?;
        for (child, waits_on) in [json!([paint, fence]), json!([]), json!([fence])]
            .into_iter()
            .enumerate()
        {
            let child = handle_of(&split["children"][child])?;
            let read = env.read(&format!("proxiima://goal/{child}")).await?;
            assert_eq!(read["prerequisites"], waits_on);
        }
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("each version of a Goal names the Goal waited on or followed");
}
