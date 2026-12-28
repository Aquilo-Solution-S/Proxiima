//! Unmotivated Active Goals remain recallable in their selected memory space.

use super::goal_evidence_kinds::handle_of;
use super::*;

fn goal_args(title: &str, target: Option<&str>) -> serde_json::Value {
    let mut args = serde_json::json!({
        "action": "set", "schema_id": "core/simple-text-v1",
        "title": title, "text": title,
    });
    if let Some(target) = target {
        args["motivated_by"] = serde_json::json!([target]);
    }
    args
}

// `Proxiima.Goals.recallGoal`.
#[tokio::test]
async fn recall_unassigned_goals_keeps_space_scope_pages_and_dedupes_subjects() {
    let split_db = clone_split_core_db("proxiima_recall_unassigned")
        .await
        .expect("PG required for tests");
    let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
    let shared = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let built = Proxiima::<AgentMemoryApp>::app()
        .configure(|b| {
            b.database_url(split_db.runtime_url().to_owned())
                .store_number(0)
                .platform_database_url(split_db.platform_url().to_owned())
                .owner(personal)
                .served_surface(proxiima_core::ServedSurface::All)
        })
        .build()
        .await
        .expect("host builds");
    let tools = built.host().core_mcp_tools();
    let authz = space_authz(personal, vec![personal, shared], Role::admin());
    let authz = super::stored(split_db.name(), authz)
        .await
        .expect("roles stored");
    let call = |owner, tool: &'static str, args| {
        call_test_model_tool(&tools, authz.clone(), owner, tool, args)
    };

    let result: Result<(), Box<dyn std::error::Error>> = async {
        let shared_space =
            server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let shared_goal =
            handle_of(&call(shared, "core_goal", goal_args("shared standalone", None)).await?)?;
        let personal_goal = handle_of(
            &call(
                personal,
                "core_goal",
                goal_args("personal standalone", None),
            )
            .await?,
        )?;
        let fact = handle_of(
            &call(
                shared,
                "core_remember",
                serde_json::json!({"title":"assigned source", "body":"assigned source"}),
            )
            .await?,
        )?;
        let target = handle_of(
            &call(
                shared,
                "core_interpret",
                serde_json::json!({"claim":"assigned stance", "subjects":[fact]}),
            )
            .await?,
        )?;
        // Newer assigned Goals fill the first pages but are unrelated to this cue.
        for title in ["assigned first", "assigned second"] {
            call(shared, "core_goal", goal_args(title, Some(&target))).await?;
        }

        let selected = call(
            personal,
            "core_recall",
            serde_json::json!({
                "query":"unmatchedcue", "kind":"Goal", "space":shared_space,
                "limit":1,
            }),
        )
        .await?;
        assert_eq!(selected["space"], shared_space, "{selected}");
        let selected_rows = selected["sketches"].as_array().ok_or("sketches")?;
        assert_eq!(selected_rows.len(), 1, "{selected}");
        assert_eq!(selected_rows[0]["handle"], shared_goal, "{selected}");
        assert_eq!(selected_rows[0]["reason"], "unassigned_goal", "{selected}");

        let current = call(
            personal,
            "core_recall",
            serde_json::json!({"query":"unmatchedcue", "kind":"Goal", "limit":1}),
        )
        .await?;
        assert_eq!(current["space"], "current", "{current}");
        let current_rows = current["sketches"].as_array().ok_or("sketches")?;
        assert_eq!(current_rows.len(), 1, "{current}");
        assert_eq!(current_rows[0]["handle"], personal_goal, "{current}");

        let subject = call(
            personal,
            "core_recall",
            serde_json::json!({
                "subjects":[shared_goal], "kind":"Goal", "space":shared_space,
                "limit":16,
            }),
        )
        .await?;
        assert_eq!(subject["space"], shared_space, "{subject}");
        let subject_rows = subject["sketches"].as_array().ok_or("sketches")?;
        assert_eq!(subject_rows.len(), 1, "{subject}");
        assert_eq!(subject_rows[0]["handle"], shared_goal, "{subject}");
        assert_eq!(subject_rows[0]["reason"], "subject", "{subject}");
        Ok(())
    }
    .await;

    built.shutdown().await;
    result.expect("unassigned goal recall respects scope, paging, and dedupe");
}

#[tokio::test]
async fn recall_question_and_perspective_subjects_respect_the_selected_owner() {
    let split_db = clone_split_core_db("proxiima_recall_question_scope")
        .await
        .expect("PG required for tests");
    let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
    let shared = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let built = Proxiima::<AgentMemoryApp>::app()
        .configure(|b| {
            b.database_url(split_db.runtime_url().to_owned())
                .store_number(0)
                .platform_database_url(split_db.platform_url().to_owned())
                .owner(personal)
                .served_surface(proxiima_core::ServedSurface::All)
        })
        .build()
        .await
        .expect("host builds");
    let tools = built.host().core_mcp_tools();
    let authz = space_authz(personal, vec![personal, shared], Role::admin());
    let authz = super::stored(split_db.name(), authz)
        .await
        .expect("roles stored");
    let call = |owner, tool: &'static str, args| {
        call_test_model_tool(&tools, authz.clone(), owner, tool, args)
    };
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let shared_space =
            server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let shared_match = handle_of(
            &call(
                shared,
                "core_remember",
                serde_json::json!({"title":"needle shared fact", "body":"needle shared fact"}),
            )
            .await?,
        )?;
        let personal_match = handle_of(
            &call(
                personal,
                "core_remember",
                serde_json::json!({"title":"needle personal fact", "body":"needle personal fact"}),
            )
            .await?,
        )?;
        let question = call(
            personal,
            "core_recall",
            serde_json::json!({
                "query":"needle", "kind":"Fact", "space":shared_space,
                "limit":16,
            }),
        )
        .await?;
        let rows = question["sketches"].as_array().ok_or("sketches")?;
        let handles: Vec<&str> = rows
            .iter()
            .filter(|row| row["reason"] == "question")
            .filter_map(|row| row["handle"].as_str())
            .collect();
        assert!(handles.contains(&shared_match.as_str()), "{question}");
        assert!(!handles.contains(&personal_match.as_str()), "{question}");
        let interpret = |owner, fact: String| {
            call(
                owner,
                "core_interpret",
                serde_json::json!({"claim":"a stance on the cue", "confidence":80, "subjects":[fact]}),
            )
        };
        let shared_stance = handle_of(&interpret(shared, shared_match).await?)?;
        let personal_stance = handle_of(&interpret(personal, personal_match).await?)?;
        let subjects = call(
            personal,
            "core_recall",
            serde_json::json!({
                "subjects": [shared_stance, personal_stance], "kind": "Perspective",
                "space": shared_space,
            }),
        )
        .await?;
        let sketches = subjects["sketches"].as_array().ok_or("sketches")?;
        assert_eq!(sketches.len(), 1, "{subjects}");
        assert_eq!(sketches[0]["handle"], shared_stance, "{subjects}");
        assert_eq!(sketches[0]["reason"], "subject", "{subjects}");
        Ok(())
    }
    .await;
    built.shutdown().await;
    result.expect("recall question and Perspective subjects respect selected owner scope");
}

/// A question for Goals alone looks for the selected space's Perspectives: a
/// better match of another readable space takes no place from them.
#[tokio::test]
async fn a_question_for_goals_stays_in_the_selected_space() {
    let split_db = clone_split_core_db("proxiima_recall_goal_question")
        .await
        .expect("PG required for tests");
    let personal = OwnerId::from(UserId::new(Uuid::now_v7()));
    let shared = OwnerId::from(GroupId::new(Uuid::now_v7()));
    let built = Proxiima::<AgentMemoryApp>::app()
        .configure(|b| {
            b.database_url(split_db.runtime_url().to_owned())
                .store_number(0)
                .platform_database_url(split_db.platform_url().to_owned())
                .owner(personal)
                .served_surface(proxiima_core::ServedSurface::All)
        })
        .build()
        .await
        .expect("host builds");
    let tools = built.host().core_mcp_tools();
    let authz = space_authz(personal, vec![personal, shared], Role::admin());
    let authz = super::stored(split_db.name(), authz)
        .await
        .expect("roles stored");
    let call = |owner, tool: &'static str, args| {
        call_test_model_tool(&tools, authz.clone(), owner, tool, args)
    };
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let source = handle_of(
            &call(
                personal,
                "core_remember",
                serde_json::json!({"title": "orchard", "body": "orchard visit"}),
            )
            .await?,
        )?;
        let stance = handle_of(
            &call(
                personal,
                "core_interpret",
                serde_json::json!({"claim": "the quince needs a long season", "subjects": [source]}),
            )
            .await?,
        )?;
        let goal = handle_of(
            &call(personal, "core_goal", goal_args("plant it early", Some(&stance))).await?,
        )?;
        let theirs = handle_of(
            &call(
                shared,
                "core_remember",
                serde_json::json!({"title": "fruit", "body": "fruit"}),
            )
            .await?,
        )?;
        let better = handle_of(
            &call(
                shared,
                "core_interpret",
                serde_json::json!({"claim": "quince", "subjects": [theirs]}),
            )
            .await?,
        )?;

        // Control: over both spaces the group's stance is the better match.
        let best = call(
            personal,
            "core_recall",
            serde_json::json!({"query": "quince", "kind": "Perspective", "limit": 1}),
        )
        .await?;
        assert_eq!(best["sketches"][0]["handle"], better, "{best}");
        let goals = call(
            personal,
            "core_recall",
            serde_json::json!({"query": "quince", "kind": "Goal", "limit": 1}),
        )
        .await?;
        assert_eq!(goals["sketches"][0]["handle"], goal, "{goals}");
        Ok(())
    }
    .await;
    built.shutdown().await;
    result.expect("a question for Goals");
}
