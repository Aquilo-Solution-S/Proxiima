//! A Goal can complete its lifecycle without a motivating Perspective.

use super::goal_evidence_kinds::{Env, handle_of};
use proxiima_core::{OwnerId, UserId};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

fn words(title: &str) -> Value {
    json!({"schema_id": "core/simple-text-v1", "title": title, "text": title})
}

async fn recalled(env: &Env) -> TestResult<Vec<String>> {
    let out = env
        .call(
            "core_recall",
            json!({"query": "unrelated cue", "kind": "Goal"}),
        )
        .await?;
    out["sketches"]
        .as_array()
        .ok_or("sketches")?
        .iter()
        .map(|sketch| Ok(sketch["handle"].as_str().ok_or("handle")?.to_owned()))
        .collect()
}

async fn transition(env: &Env, goal: &str, state: &str) -> TestResult<String> {
    let mut args = json!({"action": state, "goal": goal});
    if state == "pause" {
        args["pending"] = json!("keep");
        args["reason"] = json!("blocked");
    }
    handle_of(&env.call("core_goal", args).await?)
}

// `Proxiima.Goals.recallGoal`.
#[tokio::test]
async fn a_goal_with_only_words_survives_every_write_and_recall() {
    let env = Env::new("proxiima_goal_words_only")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let mut args = words("Finish the draft");
        args["action"] = json!("set");
        let initial = env.call("core_goal", args).await?;
        let goal = handle_of(&initial)?;
        assert_eq!(initial["edge_count"], 0, "no motivation or evidence was invented");
        assert_eq!(recalled(&env).await?.as_slice(), std::slice::from_ref(&goal));

        let paused = transition(&env, &goal, "pause").await?;
        assert!(recalled(&env).await?.is_empty(), "a historical Active version is not recalled");
        let resumed = transition(&env, &paused, "resume").await?;
        assert_eq!(recalled(&env).await?.as_slice(), std::slice::from_ref(&resumed));

        let mut args = words("Finish the revised draft");
        args["action"] = json!("modify");
        args["goal"] = json!(resumed);
        let modified = handle_of(&env.call("core_goal", args).await?)?;
        assert_eq!(recalled(&env).await?.as_slice(), std::slice::from_ref(&modified));

        let out = env.call("core_goal", json!({
            "action": "decompose", "parent_goal": modified,
            "children": [words("Write the final paragraph")],
            "idempotency_key": "words-child",
        })).await?;
        let child = handle_of(&out["children"][0])?;
        let mut open = recalled(&env).await?;
        open.sort();
        let mut expected = vec![modified.clone(), child.clone()];
        expected.sort();
        assert_eq!(open, expected);

        env.call("core_goal", json!({"action": "mark_achieved", "goal": child})).await?;
        env.call("core_goal", json!({"action": "mark_achieved", "goal": modified})).await?;
        assert!(recalled(&env).await?.is_empty());

        let admin = env.admin().await?;
        let invalid: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.goal WHERE assignment_t IS NOT NULL OR cardinality(motivated_by) <> 0 OR cardinality(evidence_t) <> 0"
        ).fetch_one(&admin).await?;
        admin.close().await;
        assert_eq!(invalid, 0, "every successor preserves absent motivation and evidence");
        Ok(())
    }.await;
    env.shutdown().await;
    result.expect("words-only goal lifecycle and recall");
}

#[tokio::test]
async fn an_episode_can_commit_a_goal_with_only_words() {
    let env = Env::new("proxiima_episode_goal_words")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let out = env
            .call(
                "core_episode_commit",
                json!({"goal": [words("Ship the draft")]}),
            )
            .await?;
        let goal = out["goals"][0].as_str().ok_or("goal")?;
        assert_eq!(recalled(&env).await?, [goal]);
        let admin = env.admin().await?;
        let topology: (Option<uuid::Uuid>, Vec<uuid::Uuid>) =
            sqlx::query_as("SELECT assignment_t, evidence_t FROM proxiima_core.goal WHERE t = $1")
                .bind(uuid::Uuid::parse_str(goal)?)
                .fetch_one(&admin)
                .await?;
        admin.close().await;
        assert_eq!(topology, (None, Vec::new()));
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("words-only episode goal");
}

#[tokio::test]
async fn caller_self_does_not_assign_goals_without_an_explicit_target() {
    let env = Env::new("proxiima_goal_explicit_assignment")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let fact = env.remember("The caller is writing a draft").await?;
        let perspective = env.interpret("The caller values clarity", &fact).await?;
        let self_id = proxiima_core::MemoryId::new(uuid::Uuid::parse_str(&perspective)?);
        let mut args = words("Write the draft");
        args["action"] = json!("set");
        let goal = handle_of(&env.call_with_self("core_goal", args, self_id).await?)?;
        let children = env
            .call_with_self(
                "core_goal",
                json!({
                    "action": "decompose", "parent_goal": goal,
                    "children": [words("Write the final paragraph")],
                    "idempotency_key": "caller-self-child",
                }),
                self_id,
            )
            .await?;
        let child = handle_of(&children["children"][0])?;
        let episode = env
            .call_with_self(
                "core_episode_commit",
                json!({"goal": [words("Proofread the draft")]}),
                self_id,
            )
            .await?;
        let episode_goal = episode["goals"][0].as_str().ok_or("episode goal")?;
        let mut args = words("An explicitly assigned goal");
        args["action"] = json!("set");
        args["motivated_by"] = json!([perspective]);
        let assigned = handle_of(&env.call_with_self("core_goal", args, self_id).await?)?;

        let admin = env.admin().await?;
        let unassigned: Vec<uuid::Uuid> = [goal.as_str(), child.as_str(), episode_goal]
            .into_iter()
            .map(uuid::Uuid::parse_str)
            .collect::<Result<_, _>>()?;
        let assignments: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM proxiima_core.goal WHERE t = ANY($1) AND (assignment_t IS NOT NULL OR cardinality(motivated_by) > 0)",
        )
        .bind(&unassigned)
        .fetch_one(&admin)
        .await?;
        assert_eq!(assignments, 0, "caller context never supplies an assignment");
        let explicit: (Option<uuid::Uuid>, Vec<uuid::Uuid>) = sqlx::query_as(
            "SELECT assignment_t, motivated_by FROM proxiima_core.goal WHERE t = $1",
        )
        .bind(uuid::Uuid::parse_str(&assigned)?)
        .fetch_one(&admin)
        .await?;
        assert_eq!(explicit, (None, vec![self_id.into_inner()]));
        admin.close().await;
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("goal assignment is independent of caller self");
}

async fn set(env: &Env, title: &str, text: &str) -> TestResult<String> {
    let mut goal = words(title);
    goal["action"] = json!("set");
    goal["text"] = json!(text);
    handle_of(&env.call("core_goal", goal).await?)
}

/// The Goals a recall found by the words of its question.
fn named(recall: &Value) -> TestResult<Vec<&str>> {
    Ok(recall["sketches"]
        .as_array()
        .ok_or("sketches")?
        .iter()
        .filter(|sketch| sketch["kind"] == "Goal" && sketch["reason"] == "question")
        .filter_map(|sketch| sketch["handle"].as_str())
        .collect())
}

/// Many newer Goals stand before the one a question names: its words find it,
/// whatever motivates it and in any state, which the sketch says.
// `Proxiima.Goals.recallGoal`.
#[tokio::test]
async fn a_recall_finds_a_goal_by_its_words() {
    let env = Env::new("proxiima_goal_by_words")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let shelf = set(
            &env,
            "Repaint the shelf",
            "Sand it, then two coats of grey.",
        )
        .await?;
        let oak = set(&env, "Order oak planks", "For the counter.").await?;
        let birch = set(&env, "Order birch planks", "For the counter.").await?;
        let fence = set(&env, "Paint the fence", "Use linseed oil.").await?;
        let linseed = set(&env, "Fetch the linseed", "Before noon.").await?;
        let set_gate = set(&env, "Mend the gate", "The lower hinge.").await?;
        let gate = transition(&env, &set_gate, "pause").await?;
        let lock = set(&env, "Mend the lock", "The upper hinge.").await?;
        let lock = transition(&env, &lock, "abandon").await?;
        // The newer one holds the same words in its text alone.
        let titled = set(&env, "Varnish the deck", "Before the rain.").await?;
        let texted = set(&env, "Saturday", "Varnish the deck.").await?;
        let fact = env.remember("the lamp flickers").await?;
        let stance = env.interpret("the lamp is worn out", &fact).await?;
        let motivated = handle_of(
            &env.set_goal(&[&fact], &stance, "replace the lantern")
                .await?,
        )?;
        for errand in 0..20 {
            set(&env, &format!("Errand {errand}"), "In town.").await?;
        }

        for (question, wanted) in [
            ("which colour did I want the shelf to get?", vec![&*shelf]),
            ("grey coats", vec![&*shelf]),
            ("birch planks", vec![&*birch, &*oak]),
            ("oak planks", vec![&*oak, &*birch]),
            // Both words, though one stands in the text alone, before one of
            // them in a newer title.
            ("linseed for the fence", vec![&*fence, &*linseed]),
            (
                "order something for the shelf counter",
                vec![&*birch, &*oak, &*shelf],
            ),
            ("lantern", vec![&*motivated]),
            ("varnish the deck", vec![&*titled, &*texted]),
            // Paused, then abandoned: the one that goes on stands first.
            ("hinge", vec![&*gate, &*lock]),
            ("upper hinge", vec![&*lock, &*gate]),
        ] {
            let asked = json!({"query": question, "kind": "Goal"});
            let recall = env.call("core_recall", asked).await?;
            assert_eq!(named(&recall)?, wanted, "{question}");
        }

        // An older version among the subjects says no state, and does not
        // stand for the Goal the question names.
        let asked = env
            .call(
                "core_recall",
                json!({"query": "hinge", "kind": "Goal", "subjects": [shelf, set_gate]}),
            )
            .await?;
        let shown: Vec<(&Value, &Value)> = asked["sketches"]
            .as_array()
            .ok_or("sketches")?
            .iter()
            .map(|sketch| (&sketch["handle"], &sketch["state"]))
            .take(4)
            .collect();
        assert_eq!(
            shown,
            [
                (&json!(shelf), &json!("Active")),
                (&json!(set_gate), &Value::Null),
                (&json!(gate), &json!("Paused")),
                (&json!(lock), &json!("Abandoned")),
            ],
            "{asked}"
        );

        let stranger = OwnerId::from(UserId::new(Uuid::now_v7()));
        let theirs = env
            .call_as(
                stranger,
                "core_recall",
                json!({"query": "shelf", "kind": "Goal"}),
            )
            .await?;
        assert_eq!(theirs["sketches"], json!([]), "{theirs}");
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("goals found by their words");
}

/// Without a kind, a Goal the question names takes only a place no memory
/// match needs; a Goal of a matching Perspective keeps the one it has.
// `Proxiima.Query.recallGoalSource`.
#[tokio::test]
async fn a_named_goal_and_the_memories_share_one_recall() {
    let env = Env::new("proxiima_named_goal_places")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let recall = async |ask: Value| env.call("core_recall", ask).await;
        let fact = env.remember("the lamp flickers").await?;
        env.interpret("the lamp is worn out", &fact).await?;
        let birch = set(&env, "Order birch planks", "For the counter.").await?;
        set(&env, "Sell the lamp", "To Ines.").await?;
        assert_eq!(named(&recall(json!({"query": "birch"})).await?)?, [&*birch]);
        let full = recall(json!({"query": "lamp", "limit": 2})).await?;
        let rows = full["sketches"].as_array().ok_or("sketches")?;
        assert_eq!(rows.len(), 2, "control: the memories fill it: {full}");
        assert!(rows.iter().all(|row| row["kind"] != "Goal"), "{full}");

        // Facts that match better do not hide the Perspective a Goal follows.
        for drip in 0..3 {
            env.remember(&format!("glaze glaze drips {drip}")).await?;
        }
        let stance = env.interpret("our glaze runs", &fact).await?;
        let follows = handle_of(&env.set_goal(&[&fact], &stance, "call the supplier").await?)?;
        let all = recall(json!({"query": "glaze", "limit": 2})).await?;
        let kinds = [&all["sketches"][0]["kind"], &all["sketches"][1]["kind"]];
        assert_eq!(kinds, ["Fact", "Fact"], "control: {all}");
        let asked = recall(json!({"query": "glaze", "kind": "Goal", "limit": 2})).await?;
        assert_eq!(asked["sketches"][0]["handle"], follows.as_str(), "{asked}");
        assert_eq!(asked["sketches"][0]["reason"], "assigned_goal", "{asked}");

        // A Goal the question names keeps its place before another Goal of
        // the supplied Perspective.
        env.set_goal(&[&fact], &stance, "wash the buckets").await?;
        let asked = recall(json!({"query": "supplier", "subjects": [stance], "limit": 2})).await?;
        assert_eq!(asked["sketches"][1]["handle"], follows.as_str(), "{asked}");
        assert_eq!(asked["sketches"][1]["reason"], "question", "{asked}");
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a named goal beside memories");
}
