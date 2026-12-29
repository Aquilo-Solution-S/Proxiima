//! A recall says where a revised memory's earlier versions are read.

use super::goal_evidence_kinds::{Env, handle_of};
use proxiima_core::{OwnerId, UserId};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

impl Env {
    /// `title` noted anew once for each of `bodies`: the handles, oldest first.
    async fn revised(&self, title: &str, bodies: &[&str]) -> TestResult<Vec<String>> {
        let mut versions: Vec<String> = Vec::new();
        for body in bodies {
            let mut note = json!({"title": title, "body": body});
            if let Some(before) = versions.last() {
                note["supersedes"] = json!(before);
                note["idempotency_key"] = json!(format!("{title}: {body}"));
            }
            versions.push(handle_of(&self.call("core_remember", note).await?)?);
        }
        Ok(versions)
    }

    async fn goal(&self, args: Value) -> TestResult<Value> {
        Ok(self.call("core_goal", args).await?)
    }
}

/// The `earlier` of the sketch of `memory` in `packet`.
fn earlier<'a>(packet: &'a Value, memory: &str) -> TestResult<Option<&'a Value>> {
    let sketches = packet["sketches"].as_array().ok_or("sketches")?;
    let shown = sketches.iter().find(|sketch| sketch["handle"] == memory);
    Ok(shown.ok_or("the memory is shown")?.get("earlier"))
}

/// What a sketch says of `versions`, of which the newest said `text`.
fn before(text: &str, versions: &[&str]) -> Value {
    json!({"text": text, "read": format!("proxiima://memories?ids={}", versions.join(","))})
}

// `Proxiima.Query.earlierVersionsMax`.
#[tokio::test]
async fn a_revised_memory_names_what_it_said_before() {
    let env = Env::new("proxiima_recall_earlier")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let mugs = env
            .revised("price of the mugs", &["12 euros", "14 euros", "17 euros"])
            .await?;
        let only = env
            .revised("price of the mugs, wholesale", &["9 euros"])
            .await?;
        let recall = async || {
            let asked = json!({"query": "price of the mugs"});
            env.call("core_recall", asked).await
        };

        let packet = recall().await?;
        let read = before("14 euros", &[&mugs[1], &mugs[0]]);
        assert_eq!(earlier(&packet, &mugs[2])?, Some(&read), "{packet}");
        assert_eq!(earlier(&packet, &only[0])?, None, "{packet}");
        let said = env.read(read["read"].as_str().ok_or("read")?).await?;
        let bodies = said["memories"].as_array().ok_or("memories")?;
        let bodies: Vec<&Value> = bodies.iter().map(|memory| &memory["body"]).collect();
        assert_eq!(bodies, ["14 euros", "12 euros"], "{said}");

        // A version named itself has only what came before it.
        let packet = env
            .call("core_recall", json!({"subjects": [mugs[1]]}))
            .await?;
        assert_eq!(
            earlier(&packet, &mugs[1])?,
            Some(&before("12 euros", &[&mugs[0]]))
        );

        env.call("core_forget", json!({"memory": mugs[1]})).await?;
        let packet = recall().await?;
        assert_eq!(
            earlier(&packet, &mugs[2])?,
            Some(&before("12 euros", &[&mugs[0]]))
        );

        let bench = env
            .revised("colour of the bench", &["1", "2", "3", "4", "5", "6"])
            .await?;
        let asked = json!({"query": "colour of the bench"});
        let packet = env.call("core_recall", asked).await?;
        let newest = before("5", &[&bench[4], &bench[3], &bench[2], &bench[1]]);
        assert_eq!(earlier(&packet, &bench[5])?, Some(&newest));
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a revised memory names its earlier versions");
}

/// An address is named to a caller who can read it, and holds no version that
/// caller may not read.
#[tokio::test]
async fn earlier_versions_are_named_to_whoever_reads_them() {
    let env = Env::new("proxiima_recall_earlier_readers")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let mugs = env
            .revised("price of the mugs", &["12 euros", "14 euros"])
            .await?;
        let asked = json!({"subjects": [mugs[1]]});
        for (palette, expected) in [
            (
                &["core_recall", "resource:memories"][..],
                Some(before("12 euros", &[&mugs[0]])),
            ),
            (
                &["core_recall", "resource:memory"][..],
                Some(json!({"text": "12 euros"})),
            ),
        ] {
            let limited = super::host_authz(&env.owner, super::palette_of(palette));
            let packet = env
                .call_as_member(env.owner, &limited, "core_recall", asked.clone())
                .await?;
            assert_eq!(
                earlier(&packet, &mugs[1])?,
                expected.as_ref(),
                "{palette:?}"
            );
        }

        let goal = env
            .goal(json!({
                "action": "set", "schema_id": "core/simple-text-v1",
                "title": "sell the mugs", "text": "sell the mugs",
            }))
            .await?["goal_handle"]
            .clone();
        let guest = OwnerId::from(UserId::new(Uuid::now_v7()));
        env.goal(json!({
            "action": "grant_access", "goal": goal, "subject": guest.into_inner(),
            "read_ceiling": "Fact", "write_ceiling": "None",
        }))
        .await?;
        for (published, expected) in [
            (&mugs[1], None),
            (&mugs[0], Some(before("12 euros", &[&mugs[0]]))),
        ] {
            env.goal(json!({
                "action": "publish", "goal": goal, "memory": published,
                "permitted_use": "Read",
            }))
            .await?;
            let packet = env.call_as(guest, "core_recall", asked.clone()).await?;
            assert_eq!(earlier(&packet, &mugs[1])?, expected.as_ref(), "{packet}");
        }
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("only readable versions are named");
}
