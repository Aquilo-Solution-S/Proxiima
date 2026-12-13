//! Recall collects Goals motivated by the recalled Perspective heads.

use super::goal_evidence_kinds::{Env, handle_of};
use serde_json::json;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

// `Proxiima.Goals.recallActiveGoal`.
#[tokio::test]
async fn recall_returns_the_goals_assigned_to_every_recalled_perspective() {
    let env = Env::new("proxiima_recall_assigned")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let fact = env.remember("assigned source").await?;
        let mut cued = Vec::new();
        let mut goals = Vec::new();
        for n in 0..3 {
            let perspective = env.interpret(&format!("stance {n}"), &fact).await?;
            let goal = handle_of(
                &env.set_goal(&[&fact], &perspective, &format!("goal {n}"))
                    .await?,
            )?;
            cued.push(perspective);
            goals.push(goal);
        }
        // Assigned to a Perspective the cue does not reach: not recalled.
        let other = env.interpret("an unrelated stance", &fact).await?;
        let uncued = handle_of(&env.set_goal(&[&fact], &other, "uncued goal").await?)?;

        let packet = env
            .call("core_recall", json!({"subjects": cued, "kind": "Goal"}))
            .await?;
        let mut assigned: Vec<&str> = packet["sketches"]
            .as_array()
            .ok_or("sketches")?
            .iter()
            .filter(|sketch| sketch["reason"] == "assigned_goal")
            .filter_map(|sketch| sketch["handle"].as_str())
            .collect();
        assigned.sort_unstable();
        let mut expected: Vec<&str> = goals.iter().map(String::as_str).collect();
        expected.sort_unstable();
        assert_eq!(assigned, expected, "{packet}");
        assert!(!assigned.contains(&uncued.as_str()), "{packet}");
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("assigned goals of every recalled perspective");
}

// `Proxiima.Query.question_yields_only_to_subject` and `Proxiima.Goals.recallActiveGoal`.
#[tokio::test]
async fn question_matches_leave_room_for_the_subjects_assigned_goal() {
    let env = Env::new("proxiima_recall_full")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let source = env.remember("instrument history").await?;
        let subject = env
            .interpret("keep instruments calibrated", &source)
            .await?;
        let active = handle_of(
            &env.set_goal(&[&source], &subject, "inspect sensors")
                .await?,
        )?;
        let limit: usize = proxiima_core::ledger!(Proxiima.Query.defaultRecallLimit);
        for n in 0..limit {
            env.remember(&format!("zephyr reading {n}")).await?;
        }

        let cue = json!({"subjects": [subject], "question": "zephyr"});
        let mut filtered = cue.clone();
        filtered["kind"] = json!("Fact");
        let baseline = env.call("core_recall", filtered).await?;
        let facts = baseline["sketches"].as_array().ok_or("sketches")?;
        assert_eq!(facts.len(), limit);
        assert!(
            facts
                .iter()
                .all(|row| row["kind"] == "Fact" && row["reason"] == "question")
        );

        let check = async |goal: Option<&str>| -> TestResult<()> {
            let mut pair = cue.clone();
            pair["limit"] = json!(2);
            for (args, cap) in [(cue.clone(), limit), (pair, 2)] {
                let packet = env.call("core_recall", args).await?;
                let rows = packet["sketches"].as_array().ok_or("sketches")?;
                assert_eq!(rows.len(), cap, "{packet}");
                let ids = rows
                    .iter()
                    .map(handle_of)
                    .collect::<TestResult<std::collections::HashSet<_>>>()?;
                assert_eq!(ids.len(), cap, "{packet}");
                assert_eq!(rows[0]["handle"], subject, "{packet}");
                assert_eq!(rows[0]["reason"], "subject");

                let mut matches = rows[1..].to_vec();
                if let Some(goal) = goal {
                    let index = matches
                        .iter()
                        .position(|row| row["handle"] == goal)
                        .unwrap_or_else(|| panic!("missing assigned goal {goal} in {packet}"));
                    let assigned = matches.remove(index);
                    assert_eq!(assigned["kind"], "Goal");
                    assert_eq!(assigned["reason"], "assigned_goal");
                }
                assert_eq!(matches, facts[..matches.len()]);
            }
            Ok(())
        };
        check(Some(&active)).await?;
        let started = env
            .call("core_goal", json!({"action": "start", "goal": active}))
            .await?;
        let in_progress = handle_of(&started)?;
        check(Some(&in_progress)).await?;
        env.call(
            "core_goal",
            json!({"action": "pause", "goal": in_progress, "pending": "keep", "reason": "blocked"}),
        )
        .await?;
        check(None).await
    }
    .await;
    env.shutdown().await;
    result.expect("question rank and assigned goal across lifecycle changes");
}
