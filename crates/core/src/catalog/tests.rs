use super::*;
use crate::{ToolCtx, ToolError};

mod delegated_authority;
mod engine_errors;
mod erase_gate;

mod manifest_tests {
    use std::{collections::BTreeSet, sync::Arc};

    use super::*;
    use crate::protocol::resource as protocol_resource;
    use crate::protocol::tool as protocol_tool;
    use crate::{AuthPath, AuthzContext, GoalId, MemoryId, OwnerId, SpiiceRegistry, UserId};

    #[test]
    fn resource_constants_match_manifest_scope_keys() {
        let expected = BTreeSet::from([
            protocol_resource::SCHEMAS,
            protocol_resource::SCHEMA,
            protocol_resource::TOOLS,
            protocol_resource::GRAPH,
            protocol_resource::MEMORY,
            protocol_resource::MEMORIES,
            protocol_resource::CONVERSATION,
            protocol_resource::MEMORY_COUNTS,
            protocol_resource::MEMORY_RETRACTED_GROUNDS,
            protocol_resource::MEMORY_FORGOTTEN,
            protocol_resource::MEMORY_IMPACT,
            protocol_resource::MEMORY_WHY,
            protocol_resource::MEMORY_LINEAGE,
            protocol_resource::GOALS,
            protocol_resource::GOAL,
            protocol_resource::GOAL_SURROUNDINGS,
            protocol_resource::GOAL_VERSIONS,
        ]);
        let actual = all_core_resources()
            .map(|resource| resource.scope_key)
            .collect::<BTreeSet<_>>();

        assert_eq!(actual, expected);
    }

    #[test]
    fn protocol_errors_map_to_json_rpc_error_classes() {
        let forbidden = ToolError::from(crate::error::ProtocolError::forbidden(
            "source ingest denied",
        ));
        assert_eq!(forbidden.kind(), ToolErrorKind::InvalidRequest);
        assert!(
            forbidden.to_string().contains("source ingest denied"),
            "message: {forbidden}"
        );

        let invalid = ToolError::from(crate::error::ProtocolError::invalid_argument(
            "fact",
            "expected Fact id",
        ));
        assert_eq!(invalid.kind(), ToolErrorKind::InvalidInput);
        assert!(
            invalid.to_string().contains("expected Fact id"),
            "message: {invalid}"
        );
    }

    #[tokio::test]
    async fn dispatcher_rejects_cross_action_goal_fields_before_execution() {
        let ctx = wire_ctx();
        let goal = (GoalId::new(uuid::Uuid::now_v7())).into_inner().to_string();
        let desc = ctx
            .registry()
            .list_mcp_tools()
            .iter()
            .find(|tool| tool.name == protocol_tool::CORE_GOAL)
            .expect("core_goal registered");

        let err = desc
            .call_ungated(
                ctx.clone(),
                serde_json::json!({
                    "action": "pause",
                    "goal": goal,
                    "pending": "keep",
                    "reason": "blocked",
                    "title": "belongs to set/modify",
                }),
            )
            .await
            .expect_err("foreign action field must be rejected before execution");
        assert_eq!(err.kind(), ToolErrorKind::InvalidInput);
        let message = err.to_string();
        assert!(message.contains("title"), "message: {message}");
        assert!(message.contains("pause"), "message: {message}");
    }

    #[tokio::test]
    async fn dispatcher_refuses_a_pending_that_does_not_fit_the_action() {
        let desc_ctx = wire_ctx();
        let desc = desc_ctx
            .registry()
            .list_mcp_tools()
            .iter()
            .find(|tool| tool.name == protocol_tool::CORE_GOAL)
            .expect("core_goal registered");
        // None of these reaches the engine (the test context has none): each
        // is refused where the argument is parsed.
        for (action, pending, reason, named) in [
            ("pause", None, Some("blocked"), vec!["pending"]),
            ("pause", Some("keep"), None, vec!["reason"]),
            ("pause", Some("keep"), Some("   "), vec!["reason", "blank"]),
            ("resume", Some("keep"), None, vec!["pending", "resume"]),
            ("resume", None, Some("blocked"), vec!["reason", "resume"]),
            ("abandon", Some("discard"), None, vec!["pending", "abandon"]),
            ("abandon", None, Some("   "), vec!["reason", "blank"]),
            ("release", None, Some("blocked"), vec!["reason", "release"]),
            (
                "pause",
                Some("maybe"),
                Some("blocked"),
                vec!["maybe", "keep"],
            ),
        ] {
            let ctx = wire_ctx();
            let goal = (GoalId::new(uuid::Uuid::now_v7())).into_inner().to_string();
            let mut args = serde_json::json!({ "action": action, "goal": goal });
            if let Some(pending) = pending {
                args["pending"] = pending.into();
            }
            if let Some(reason) = reason {
                args["reason"] = reason.into();
            }
            let err = desc
                .call_ungated(ctx, args)
                .await
                .expect_err("a pending that does not fit the action is refused");
            assert_eq!(err.kind(), ToolErrorKind::InvalidInput, "{action}");
            let message = err.to_string();
            for name in named {
                assert!(message.contains(name), "{action}: {message}");
            }
        }
    }

    #[tokio::test]
    async fn dispatcher_rejects_cross_action_fact_fields_before_execution() {
        let ctx = wire_ctx();
        let fact = (MemoryId::new(uuid::Uuid::now_v7()))
            .into_inner()
            .to_string();
        let desc = ctx
            .registry()
            .list_mcp_tools()
            .iter()
            .find(|tool| tool.name == protocol_tool::CORE_FACT)
            .expect("core_fact registered");

        let err = desc
            .call_ungated(
                ctx.clone(),
                serde_json::json!({
                    "action": "citation_of_fact",
                    "fact": fact,
                    "confirm": true,
                    "expect_handle": "F:wrong",
                }),
            )
            .await
            .expect_err("foreign action fields must be rejected before execution");
        assert_eq!(err.kind(), ToolErrorKind::InvalidInput);
        let message = err.to_string();
        assert!(message.contains("confirm"), "message: {message}");
        assert!(message.contains("expect_handle"), "message: {message}");
        assert!(message.contains("citation_of_fact"), "message: {message}");
    }

    #[tokio::test]
    async fn wire_ctx_rejects_prefixed_ids() {
        let ctx = wire_ctx();
        let id = uuid::Uuid::now_v7();
        for prefix in ['F', 'A', 'P', 'G', 'R'] {
            let raw = format!("{prefix}:{id}");
            assert!(ctx.resolve_memory(&raw).is_err());
            assert!(ctx.resolve_goal(&raw).is_err());
        }
        assert_eq!(
            ctx.resolve_memory(&id.to_string())
                .expect("UUID")
                .into_inner(),
            id
        );
    }

    fn wire_ctx() -> ToolCtx {
        let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        crate::test_fixtures::tool_ctx(
            owner,
            AuthzContext::single_owner(&owner, AuthPath::HostBearer),
            Arc::new(SpiiceRegistry::new().freeze_or_panic_for_tests()),
        )
    }
}
