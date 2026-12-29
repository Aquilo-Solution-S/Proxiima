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

/// A Goal shows what it said before its words were changed, in a recall and
/// where it is read. A change of state is none, and only versions the caller
/// reads count.
#[tokio::test]
async fn a_goal_names_what_it_said_before() {
    let env = Env::new("proxiima_recall_earlier_goal")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let set = env
            .goal(json!({
                "action": "set", "schema_id": "core/simple-text-v1",
                "title": "Sell the mugs", "text": "Sell 40 mugs by May.",
            }))
            .await?;
        let series = set["goal_handle"].as_str().ok_or("goal_handle")?;
        let seen = async |version: &str| -> TestResult<Option<Value>> {
            let asked = json!({"query": "sell mugs bowls"});
            let packet = env.call("core_recall", asked).await?;
            let shown = earlier(&packet, version)?.cloned();
            let read = env.read(&format!("proxiima://goal/{series}")).await?;
            assert_eq!(read.get("earlier"), shown.as_ref(), "{read}");
            Ok(shown)
        };
        let step = async |args: Value| -> TestResult<String> { handle_of(&env.goal(args).await?) };
        let all = format!("proxiima://goal/{series}/versions");
        let before = |text: &str| Some(json!({"text": text, "read": all}));

        let first = handle_of(&set)?;
        assert_eq!(seen(&first).await?, None);
        let started = step(json!({"action": "start", "goal": first})).await?;
        assert_eq!(seen(&started).await?, None);
        let more = step(json!({
            "action": "modify", "goal": started, "text": "Sell 60 mugs by May.",
        }))
        .await?;
        assert_eq!(seen(&more).await?, before("Sell 40 mugs by May."));
        let paused = step(json!({
            "action": "pause", "goal": more, "reason": "blocked", "pending": "keep",
        }))
        .await?;
        assert_eq!(seen(&paused).await?, before("Sell 40 mugs by May."));

        // The text of a version an older release wrote may not be known. It says
        // nothing of a change, on either side.
        let mut admin = env.admin().await?.acquire().await?;
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut *admin)
            .await?;
        let mut set_text = async |version: &str, text: Option<&str>| {
            sqlx::query("UPDATE proxiima_core.goal SET text = $2 WHERE t = $1::uuid")
                .bind(version)
                .bind(text)
                .execute(&mut *admin)
                .await
        };
        set_text(&started, None).await?;
        assert_eq!(seen(&paused).await?, before("Sell 40 mugs by May."));
        set_text(&paused, None).await?;
        assert_eq!(seen(&paused).await?, None);
        set_text(&paused, Some("Sell 60 mugs by May.")).await?;
        drop(admin);

        let resumed = step(json!({"action": "resume", "goal": paused})).await?;
        let named = step(json!({
            "action": "modify", "goal": resumed, "title": "Sell every mug",
        }))
        .await?;
        let renamed = json!({"title": "Sell the mugs", "read": all});
        assert_eq!(seen(&named).await?, Some(renamed));
        let both = step(json!({
            "action": "modify", "goal": named, "title": "Sell the bowls",
            "text": "Sell 9 bowls.",
        }))
        .await?;
        let mut said = json!({"title": "Sell every mug", "text": "Sell 60 mugs by May."});
        said["read"] = json!(all);
        assert_eq!(seen(&both).await?, Some(said.clone()));
        let versions = env.read(&all).await?;
        assert_eq!(versions["versions"].as_array().map(Vec::len), Some(7));

        // Without the address where the token does not offer it.
        let limited = super::host_authz(&env.owner, super::palette_of(&["core_recall"]));
        let asked = json!({"query": "sell mugs bowls"});
        let packet = env
            .call_as_member(env.owner, &limited, "core_recall", asked)
            .await?;
        let mut bare = said.clone();
        bare.as_object_mut().ok_or("said")?.remove("read");
        assert_eq!(earlier(&packet, &both)?, Some(&bare), "{packet}");

        // A guest who reads the Goal reads its versions; nobody else does.
        let guest = OwnerId::from(UserId::new(Uuid::now_v7()));
        let asked = json!({"subjects": [both]});
        let packet = env.call_as(guest, "core_recall", asked.clone()).await?;
        assert!(!packet.to_string().contains("mugs"), "{packet}");
        env.goal(json!({
            "action": "grant_access", "goal": series, "subject": guest.into_inner(),
            "read_ceiling": "Fact", "write_ceiling": "None",
        }))
        .await?;
        let packet = env.call_as(guest, "core_recall", asked).await?;
        assert_eq!(earlier(&packet, &both)?, Some(&said), "{packet}");
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a revised Goal names its earlier words");
}
