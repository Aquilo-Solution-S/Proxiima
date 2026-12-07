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
