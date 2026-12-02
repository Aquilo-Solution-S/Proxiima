//! A write's answer says what the call wrote: the head a new version displaced,
//! the episode items that replayed, and the owner the items landed in. A
//! restore's answer is tested beside its other answers in `forgotten_targets`.

use proxiima::Proxiima;
use proxiima_core::{OwnerId, Role, UserId};
use uuid::Uuid;

use super::split_core_db::clone_split_core_db;
use super::{AgentMemoryApp, call_test_model_tool, space_authz};

fn text(answer: &serde_json::Value, field: &str) -> Result<String, String> {
    answer[field]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{field} in {answer}"))
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one fixture, one answer field per section
async fn a_write_answer_names_what_the_call_wrote() {
    let split_db = clone_split_core_db("proxiima_write_answers")
        .await
        .expect("PG required for tests");
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let owner = OwnerId::from(UserId::new(Uuid::now_v7()));
        let built = Proxiima::<AgentMemoryApp>::app()
            .configure(|b| {
                b.database_url(split_db.runtime_url().to_owned())
                    .store_number(0)
                    .platform_database_url(split_db.platform_url().to_owned())
                    .owner(owner)
                    .served_surface(proxiima_core::ServedSurface::All)
            })
            .build()
            .await?;
        let tools = built.host().core_mcp_tools();
        let authz = space_authz(owner, vec![owner], Role::admin());
        let call = |tool: &'static str, args: serde_json::Value| {
            call_test_model_tool(&tools, authz.clone(), owner, tool, args)
        };
        let note = |body: &str, key: &str, supersedes: Option<&str>| {
            let mut args = serde_json::json!({"title": body, "body": body, "idempotency_key": key});
            if let Some(prior) = supersedes {
                args["supersedes"] = serde_json::json!(prior);
            }
            args
        };

        // Superseding a historical version displaces the series' current head.
        let v1 = call("core_remember", note("answer v1", "answer-v1", None)).await?;
        assert!(v1.get("superseded").is_none(), "a first version: {v1}");
        let v1 = text(&v1, "handle")?;
        let v2 = call("core_remember", note("answer v2", "answer-v2", Some(&v1))).await?;
        assert_eq!(v2["superseded"], v1.as_str(), "v2 displaced v1: {v2}");
        let v2 = text(&v2, "handle")?;
        let v3 = call("core_remember", note("answer v3", "answer-v3", Some(&v1))).await?;
        assert_eq!(
            v3["superseded"],
            v2.as_str(),
            "v3 displaced the head v2: {v3}"
        );
        let replay = call("core_remember", note("answer v3", "answer-v3", Some(&v1))).await?;
        assert_eq!(replay["idempotent_replay"], true, "{replay}");
        assert!(
            replay.get("superseded").is_none(),
            "a replay displaces none: {replay}"
        );

        let source = v1.clone();
        let derive = |key: &str, supersedes: Option<&str>| {
            let mut args = serde_json::json!({
                "kind": "Abstraction", "title": key, "body": key, "tags": [],
                "source_handles": [source.clone()], "model_id": "test-model",
                "idempotency_key": key,
            });
            if let Some(prior) = supersedes {
                args["supersedes"] = serde_json::json!(prior);
            }
            args
        };
        let d1 = call("core_derive", derive("answer-derive-1", None)).await?;
        assert!(d1.get("superseded").is_none(), "{d1}");
        let d1 = text(&d1, "handle")?;
        let d2 = call("core_derive", derive("answer-derive-2", Some(&d1))).await?;
        assert_eq!(d2["superseded"], d1.as_str(), "{d2}");

        // An episode names its replayed items and the owner its items landed in.
        let goal = |key: &str| {
            serde_json::json!({
                "schema_id": "core/simple-text-v1", "title": key, "text": key, "body": {},
                "idempotency_key": key,
            })
        };
        let first = call(
            "core_episode_commit",
            serde_json::json!({
                "remember": [note("episode one", "episode-one", None)],
                "goal": [goal("episode-goal")],
            }),
        )
        .await?;
        assert!(first.get("replayed").is_none(), "nothing replayed: {first}");
        assert_eq!(first["owner"], owner.into_inner().to_string(), "{first}");
        let one = first["remembered"][0].clone();
        let second = call(
            "core_episode_commit",
            serde_json::json!({
                "remember": [
                    note("episode one", "episode-one", None),
                    note("episode two", "episode-two", None),
                ],
                "goal": [goal("episode-goal")],
            }),
        )
        .await?;
        assert_eq!(
            second["replayed"],
            serde_json::json!([one, first["goals"][0]]),
            "the first item and the goal replayed: {second}"
        );
        assert!(second.get("superseded").is_none(), "{second}");
        let two = second["remembered"][1]
            .as_str()
            .ok_or("second remembered")?
            .to_owned();
        let third = call(
            "core_episode_commit",
            serde_json::json!({
                "remember": [note("episode three", "episode-three", Some(&two))],
            }),
        )
        .await?;
        assert_eq!(
            third["superseded"],
            serde_json::json!([two]),
            "the item displaced its series head: {third}"
        );

        built.shutdown().await;
        Ok(())
    }
    .await;
    result.expect("write answers");
}
