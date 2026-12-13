//! The freeze check over the `x-` keywords a served input schema carries:
//! the one spring for every registered tool, core's and a spiice's alike.

use super::{SpiiceRegistry, SpiiceRegistryError};
use crate::catalog::core_tools::RecordUtteranceBatchTool;
use crate::catalog::schema::find_schema_keyword;
use crate::{Tool, ToolOrigin};

impl SpiiceRegistry {
    /// Refuse a tool whose wire input schema carries an `x-` keyword
    /// [`wire_extension_admitted`] does not admit, nested ones included.
    pub(super) fn validate_wire_extensions(&self) -> Result<(), SpiiceRegistryError> {
        for tool in &self.mcp_tools {
            let unowned = |keyword: &str| {
                keyword.starts_with("x-")
                    && !wire_extension_admitted(&tool.origin, tool.name, keyword)
            };
            if let Some(keyword) = find_schema_keyword(&tool.args_schema, &unowned) {
                return Err(SpiiceRegistryError::UnownedWireExtension {
                    name: tool.name,
                    keyword: keyword.to_owned(),
                });
            }
        }
        Ok(())
    }
}

/// Whether `tool` may serve the `x-` keyword `keyword`: only the batch byte
/// limit, only on the core batch tool.
fn wire_extension_admitted(origin: &ToolOrigin, tool: &str, keyword: &str) -> bool {
    // `Proxiima.ToolSurface.wireExtensionAdmitted`.
    matches!(origin, ToolOrigin::Substrate)
        && tool == RecordUtteranceBatchTool::NAME
        && keyword == RecordUtteranceBatchTool::MAX_BYTES_KEYWORD
}

#[cfg(test)]
mod tests {
    use crate::catalog::core_tools::RecordUtteranceBatchTool;
    use crate::{Tool, ToolOrigin};

    /// `Proxiima.ToolSurface.spiice_serves_no_wire_extension` holds of the
    /// model; this replays the model's table against the predicate freeze asks.
    #[test]
    fn wire_extension_admission_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/ledger_vectors.json")).unwrap();
        let rows = vectors["Proxiima.ToolSurface.wireExtensionAdmitted"]
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 4);
        for row in rows {
            let origin = match row["in"][0].as_str().unwrap() {
                "substrate" => ToolOrigin::Substrate,
                "spiice" => ToolOrigin::Spiice("proxiima-test".into()),
                other => panic!("unknown origin {other}"),
            };
            let (tool, keyword) = match row["in"][1].as_str().unwrap() {
                "batchByteLimit" => (
                    RecordUtteranceBatchTool::NAME,
                    RecordUtteranceBatchTool::MAX_BYTES_KEYWORD,
                ),
                "other" => (RecordUtteranceBatchTool::NAME, "x-proxiima-other"),
                other => panic!("unknown extension {other}"),
            };
            assert_eq!(
                super::wire_extension_admitted(&origin, tool, keyword),
                row["out"].as_bool().unwrap(),
                "{row}"
            );
        }
        assert!(!super::wire_extension_admitted(
            &ToolOrigin::Substrate,
            "core_goal",
            RecordUtteranceBatchTool::MAX_BYTES_KEYWORD
        ));
    }
}
