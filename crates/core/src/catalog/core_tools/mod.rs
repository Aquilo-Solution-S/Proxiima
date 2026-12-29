//! Substrate-shipped MCP tools registered into every composite binary.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) mod ancestry;
pub mod citation_of_fact;
pub mod episode;
pub mod fact;
pub mod facts_citing_object;
pub mod recall;
pub mod search_memories;
pub mod think;

pub mod forgotten;
pub mod get_conversation;
pub mod get_graph;
pub mod get_memories;
pub mod get_memory;
pub mod goal;
pub mod goal_reads;
pub mod goal_surroundings;
pub mod list_schemas;
pub mod list_substrate_tools;
pub mod membership;
pub mod memory;
pub mod memory_counts;
pub mod memory_impact;
pub mod memory_spaces;
pub mod memory_why;
pub(crate) mod other_stores;
pub use other_stores::{readable_stores, render_stores};
pub mod retention;
pub mod retracted_grounds;
pub mod share;
pub mod transfer;
pub mod turn;
pub mod upload;
pub mod walk_memory_lineage;
pub(crate) mod wire_ref;
pub mod written_by;

pub use crate::storage_ports::other_stores::{NodeStatus, UnavailableReason};
pub use episode::EpisodeCommitTool;
pub use fact::CoreFactTool;
pub use goal::CoreGoalTool;
pub use membership::{CoreListMembersTool, CoreMembershipTool};
pub use memory::{
    DecideTool, DeriveTool, ForgetTool, ForkTool, InterpretTool, RecordUtteranceBatchTool,
    RecordUtteranceTool, RememberTool, RestoreTool,
};
pub use memory_spaces::MemorySpacesTool;
pub use recall::RecallTool;
pub use retention::{RetentionTool, SetRetentionTool};
pub use search_memories::SearchMemoriesTool;
pub use share::{CorePreviewShareTool, CoreShareTool};
pub use think::ThinkTool;
pub use transfer::CoreTransferTool;
pub use upload::CoreUploadTool;

/// Shared page bounds for the keyset-paginated read surfaces (edges,
/// goals, citations, membership, lineage).
pub(crate) const DEFAULT_PAGE_LIMIT: u32 = crate::ledger!(Proxiima.Query.defaultPageLimit);
pub(crate) const MAX_PAGE_LIMIT: u32 = crate::ledger!(Proxiima.Query.maxPageLimit);

// `Proxiima.Query.pageLimit`.
pub(crate) fn resolve_page_limit(limit: Option<u32>) -> Result<u32, crate::ToolError> {
    // Shared with the spiice tool trait so zero is refused on both surfaces.
    crate::reject_zero_limit(limit)?;
    Ok(limit.unwrap_or(DEFAULT_PAGE_LIMIT).min(MAX_PAGE_LIMIT))
}

static SUBSTRATE_TOOL_BUILDS: AtomicUsize = AtomicUsize::new(0);

/// How many times this process has built the substrate tool list.
#[cfg(test)]
#[must_use]
pub(crate) fn substrate_tool_builds() -> usize {
    SUBSTRATE_TOOL_BUILDS.load(Ordering::Relaxed)
}

fn built_substrate_tools() -> &'static [crate::ToolDescriptor] {
    static BUILT: OnceLock<Vec<crate::ToolDescriptor>> = OnceLock::new();
    BUILT.get_or_init(|| {
        SUBSTRATE_TOOL_BUILDS.fetch_add(1, Ordering::Relaxed);
        let mut registry = crate::SpiiceRegistry::bare();
        install_substrate_tools(&mut registry)
            .expect("built-in MCP tool registration must be valid");
        registry.mcp_tools
    })
}

/// Register every substrate-shipped MCP tool into the `SpiiceRegistry`.
/// Called from `SpiiceRegistry::default()`.
///
/// The list is built once per process. Later registries clone those
/// descriptors, so schema generation does not run again.
pub(crate) fn register_all(registry: &mut crate::SpiiceRegistry) {
    registry
        .mcp_tools
        .extend(built_substrate_tools().iter().cloned());
}

fn install_substrate_tools(
    registry: &mut crate::SpiiceRegistry,
) -> Result<(), crate::SpiiceRegistryError> {
    registry.try_add_tool::<SearchMemoriesTool>("core")?;
    registry.try_add_tool::<RecallTool>("core")?;
    registry.try_add_tool::<ThinkTool>("core")?;
    registry.try_add_tool::<MemorySpacesTool>("core")?;
    registry.try_add_tool::<RememberTool>("core")?;
    registry.try_add_tool::<DecideTool>("core")?;
    registry.try_add_tool::<EpisodeCommitTool>("core")?;
    registry.try_add_tool::<ForgetTool>("core")?;
    registry.try_add_tool::<RestoreTool>("core")?;
    registry.try_add_tool::<ForkTool>("core")?;
    registry.try_add_tool::<RecordUtteranceTool>("core")?;
    registry.try_add_tool::<RecordUtteranceBatchTool>("core")?;
    registry.try_add_tool::<DeriveTool>("core")?;
    registry.try_add_tool::<InterpretTool>("core")?;
    registry.try_add_tool::<CoreGoalTool>("core")?;
    registry.try_add_tool::<CoreFactTool>("core")?;
    registry.try_add_tool::<CoreMembershipTool>("core")?;
    registry.try_add_tool::<CoreListMembersTool>("core")?;
    registry.try_add_tool::<CoreTransferTool>("core")?;
    registry.try_add_tool::<CorePreviewShareTool>("core")?;
    registry.try_add_tool::<CoreShareTool>("core")?;
    registry.try_add_tool::<CoreUploadTool>("core")?;
    registry.try_add_tool::<RetentionTool>("core")?;
    registry.try_add_tool::<SetRetentionTool>("core")?;
    Ok(())
}

#[cfg(test)]
mod substrate_build_tests {
    #[test]
    fn the_substrate_tool_list_is_built_once_per_process() {
        let before = super::substrate_tool_builds();
        let first = crate::SpiiceRegistry::new();
        let second = crate::SpiiceRegistry::new();
        let after = super::substrate_tool_builds();
        assert!(after >= 1, "the list is built");
        assert!(
            after - before <= 1,
            "two registries built the substrate list {before} -> {after}"
        );
        let names = |registry: &crate::SpiiceRegistry| {
            registry
                .mcp_tools
                .iter()
                .map(|tool| tool.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&first), names(&second));
        assert!(names(&first).contains(&"core_fork"));
        assert!(names(&first).contains(&"core_goal"));
        assert!(names(&first).contains(&"core_set_retention"));
        assert!(names(&first).contains(&"core_list_members"));
        assert!(names(&first).contains(&"core_preview_share"));
    }
}

#[cfg(test)]
mod page_limit_tests {
    use super::{MAX_PAGE_LIMIT, resolve_page_limit};
    use crate::reject_zero_limit;

    #[test]
    fn page_limits_match_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/ledger_vectors.json"))
                .expect("generated ledger vectors");
        let rows = vectors["Proxiima.Query.pageLimit"]
            .as_array()
            .expect("page vectors");
        for row in rows {
            let input = match row["in"][0].as_str().expect("limit input") {
                "omitted" => None,
                "zero" => Some(0),
                "withinBound" => Some(1),
                "aboveBound" => Some(MAX_PAGE_LIMIT + 1),
                other => panic!("unexpected limit input {other}"),
            };
            let expected = match row["out"].as_str().expect("limit action") {
                "useDefault" => Some(super::DEFAULT_PAGE_LIMIT),
                "refuse" => None,
                "keep" => input,
                "clamp" => Some(MAX_PAGE_LIMIT),
                other => panic!("unexpected limit action {other}"),
            };
            assert_eq!(resolve_page_limit(input).ok(), expected, "limit {input:?}");
        }
    }

    #[test]
    fn zero_is_rejected_and_the_upper_bound_is_clamped() {
        assert!(reject_zero_limit(Some(0)).is_err());
        assert!(reject_zero_limit(Some(1)).is_ok());
        assert!(reject_zero_limit(None).is_ok());
        assert!(reject_zero_limit(Some(u32::MAX)).is_ok());
        assert!(resolve_page_limit(Some(0)).is_err());
        assert_eq!(resolve_page_limit(Some(1)).unwrap(), 1);
        assert_eq!(
            resolve_page_limit(Some(MAX_PAGE_LIMIT + 1)).unwrap(),
            MAX_PAGE_LIMIT,
        );
        assert_eq!(resolve_page_limit(Some(u32::MAX)).unwrap(), MAX_PAGE_LIMIT);
    }

    /// Zero limit is invalid input, and the message names the bound.
    #[test]
    fn the_rejection_is_invalid_input_and_names_the_bound() {
        let crate::ToolError::InvalidInput(message) = reject_zero_limit(Some(0)).unwrap_err()
        else {
            panic!("a zero limit must be invalid input, not any other error kind");
        };
        assert!(
            message.contains("at least 1"),
            "the message must tell the caller the bound: {message}"
        );
    }
}
