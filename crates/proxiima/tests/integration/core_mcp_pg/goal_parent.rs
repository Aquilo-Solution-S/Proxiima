//! A listed goal names the series decompose split it from.

use proxiima_core::verbs::goal_write::{
    GoalAuthorship, GoalCreateRequest, GoalDependencyRef, GoalTopologyWrite, IdempotencyKey,
};
use proxiima_core::{GoalId, SimpleTextGoalV1};
use uuid::Uuid;

use super::goal_evidence_kinds::{Env, handle_of};

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

#[tokio::test]
async fn a_listed_goal_names_the_series_decompose_split_it_from() {
    let env = Env::new("proxiima_goal_parent")
        .await
        .expect("PG required for tests");
    let result: TestResult<()> = async {
        let fact = env.remember("parent fact").await?;
        let target = env.interpret("parent target", &fact).await?;
        let top = env.set_goal(&[&fact], &target, "top").await?;
        let top_version = handle_of(&top)?;
        let top_series = top["goal_handle"].as_str().ok_or("top series")?.to_owned();
        let split = env
            .decompose_goal(&top_version, &[&[&fact]], &target, "split")
            .await?;
        let child = &split["children"][0];
        let child_series = child["goal_handle"]
            .as_str()
            .ok_or("child series")?
            .to_owned();
        let prerequisite = env
            .engine()
            .create_goal(
                env.authz(),
                GoalCreateRequest {
                    owner: env.owner,
                    topology: GoalTopologyWrite::new(
                        Vec::new(),
                        vec![GoalDependencyRef::new(GoalId::new(Uuid::parse_str(
                            &top_version,
                        )?))],
                        Vec::new(),
                    )
                    .expect("one prerequisite"),
                    title: "prerequisite".into(),
                    text: "prerequisite".into(),
                    payload: SimpleTextGoalV1 {},
                    request_id: IdempotencyKey::new("prerequisite").expect("key"),
                    authorship: GoalAuthorship::User,
                    author_self_perspective_id: None,
                },
            )
            .await?;
        let prerequisite_series = prerequisite.goal_handle.into_inner().to_string();

        let list = env.read("proxiima://goals?include_text=true").await?;
        let row = |series: &str| {
            list["goals"]
                .as_array()
                .expect("goals")
                .iter()
                .find(|row| row["handle"] == series)
                .unwrap_or_else(|| panic!("{series} is listed: {list}"))
                .clone()
        };
        let child_row = row(&child_series);
        let top_row = row(&top_series);
        let prerequisite_row = row(&prerequisite_series);
        assert_eq!(
            child_row["parent_handle"].as_str(),
            Some(top_series.as_str())
        );
        assert_eq!(top_row.get("parent_handle"), Some(&serde_json::Value::Null));
        assert_eq!(
            prerequisite_row.get("parent_handle"),
            Some(&serde_json::Value::Null)
        );
        let names_version = |row: &serde_json::Value| {
            row["dependencies"]
                .as_array()
                .expect("dependencies")
                .iter()
                .any(|id| id.as_str() == Some(top_version.as_str()))
        };
        assert!(names_version(&child_row));
        assert!(names_version(&prerequisite_row));
        Ok(())
    }
    .await;
    env.shutdown().await;
    result.expect("a decomposed subgoal names its parent series");
}
