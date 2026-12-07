//! `core_recall` packet ordering and resolved-space reporting.

use super::goal_evidence_kinds::handle_of;
use super::*;

#[tokio::test]
async fn recall_preserves_question_rank_order_when_capped() {
    let split_db = clone_split_core_db("proxiima_recall_question_rank")
        .await
        .expect("PG required for tests");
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
        .await
        .expect("host builds");
    let tools = built.host().core_mcp_tools();
    let authz = space_authz(owner, vec![owner], Role::admin());
    let call =
        |tool: &'static str, args| call_test_model_tool(&tools, authz.clone(), owner, tool, args);
    let result: Result<(), Box<dyn std::error::Error>> = async {
        // Write weak older matches first so their UUIDv7 handles sort before
        // the strongest newest match.
        let weak_oldest = handle_of(
            &call(
                "core_remember",
                serde_json::json!({
                    "title": "Background note one",
                    "body": "Routine status log mentioning zephyr once among unrelated details about networking and storage layout."
                }),
            )
            .await?,
        )?;
        let weak_middle = handle_of(
            &call(
                "core_remember",
                serde_json::json!({
                    "title": "Background note two",
                    "body": "Another long summary mentioning zephyr once alongside unrelated deployment notes and scheduling checklists."
                }),
            )
            .await?,
        )?;
        let strong_newest = handle_of(
            &call(
                "core_remember",
                serde_json::json!({
                    "title": "Zephyr calibration checklist",
                    "body": "Zephyr calibration checklist: exact zephyr calibration parameters and zephyr calibration procedure."
                }),
            )
            .await?,
        )?;
        let cue_subject = handle_of(
            &call(
                "core_remember",
                serde_json::json!({
                    "title": "Anchor subject",
                    "body": "Unrelated cue subject."
                }),
            )
            .await?,
        )?;
        assert!(weak_oldest < strong_newest && weak_middle < strong_newest);

        let packet = call(
            "core_recall",
            serde_json::json!({
                "subjects": [cue_subject],
                "question": "zephyr calibration",
                "kind": "Fact",
                "limit": 2,
            }),
        )
        .await?;
        let sketches = packet["sketches"].as_array().ok_or("sketches")?;
        assert_eq!(sketches.len(), 2, "{packet}");
        assert_eq!(sketches[0]["handle"], cue_subject, "{packet}");
        assert_eq!(sketches[0]["reason"], "subject", "{packet}");
        assert_eq!(sketches[1]["handle"], strong_newest, "{packet}");
        assert_eq!(sketches[1]["reason"], "question", "{packet}");
        Ok(())
    }
    .await;
    built.shutdown().await;
    result.expect("recall keeps highest-ranked question hit under cap");
}

#[tokio::test]
async fn recall_output_reports_resolved_space_including_when_empty() {
    let split_db = clone_split_core_db("proxiima_recall_output_space")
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
    let call = |owner, tool: &'static str, args| {
        call_test_model_tool(&tools, authz.clone(), owner, tool, args)
    };
    let result: Result<(), Box<dyn std::error::Error>> = async {
        let shared_space =
            server_issued_group_space_selector(&tools, authz.clone(), personal).await;
        let shared_fact = handle_of(
            &call(
                shared,
                "core_remember",
                serde_json::json!({
                    "title": "Shared-only entry",
                    "body": "quartz-signal exists only in the shared space"
                }),
            )
            .await?,
        )?;

        // Omitted `space` reads `current` and declares it even when empty.
        let omitted_empty = call(
            personal,
            "core_recall",
            serde_json::json!({"question": "quartz-signal"}),
        )
        .await?;
        assert_eq!(omitted_empty["space"], "current", "{omitted_empty}");
        assert_eq!(
            omitted_empty["sketches"],
            serde_json::json!([]),
            "{omitted_empty}"
        );

        // Explicit `"current"` and the session's own bare UUID both report `"current"`.
        for selector in ["current".to_string(), personal.into_inner().to_string()] {
            let reply = call(
                personal,
                "core_recall",
                serde_json::json!({"question": "quartz-signal", "space": selector}),
            )
            .await?;
            assert_eq!(reply["space"], "current", "{reply}");
            assert_eq!(reply["sketches"], serde_json::json!([]), "{reply}");
        }

        // Explicit group space reports that group's key both on hits and when empty.
        let shared_hit = call(
            personal,
            "core_recall",
            serde_json::json!({"question": "quartz-signal", "space": shared_space}),
        )
        .await?;
        assert_eq!(shared_hit["space"], shared_space, "{shared_hit}");
        assert_eq!(
            shared_hit["sketches"][0]["handle"], shared_fact,
            "{shared_hit}"
        );

        let shared_empty = call(
            personal,
            "core_recall",
            serde_json::json!({"question": "unmatchedtokenxyz", "space": shared_space}),
        )
        .await?;
        assert_eq!(shared_empty["space"], shared_space, "{shared_empty}");
        assert_eq!(
            shared_empty["sketches"],
            serde_json::json!([]),
            "{shared_empty}"
        );
        Ok(())
    }
    .await;
    built.shutdown().await;
    result.expect("recall reports resolved space for current and group calls");
}
