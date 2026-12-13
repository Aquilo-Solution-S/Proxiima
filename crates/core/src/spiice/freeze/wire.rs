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
    use serde_json::json;

    use crate::catalog::core_tools::RecordUtteranceBatchTool;
    use crate::catalog::schema::find_schema_keyword;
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
        assert_eq!(rows.len(), 8);
        for row in rows {
            let origin = match row["in"][0].as_str().unwrap() {
                "substrate" => ToolOrigin::Substrate,
                "spiice" => ToolOrigin::Spiice("proxiima-test".into()),
                other => panic!("unknown origin {other}"),
            };
            let tool = match row["in"][1].as_str().unwrap() {
                "recordUtteranceBatch" => RecordUtteranceBatchTool::NAME,
                "other" => "core_goal",
                other => panic!("unknown tool {other}"),
            };
            let keyword = match row["in"][2].as_str().unwrap() {
                "batchByteLimit" => RecordUtteranceBatchTool::MAX_BYTES_KEYWORD,
                "other" => "x-proxiima-other",
                other => panic!("unknown extension {other}"),
            };
            assert_eq!(
                super::wire_extension_admitted(&origin, tool, keyword),
                row["out"].as_bool().unwrap(),
                "{row}"
            );
        }
    }

    /// Every position where JSON Schema (draft 2020-12, and the legacy
    /// `items` tuple, `additionalItems`, `dependencies` and `definitions`)
    /// holds a subschema: freeze finds an `x-` keyword planted there. The
    /// table is written from the vocabulary, not from the walk's own lists,
    /// so a position the walk drops fails here.
    #[test]
    fn freeze_finds_an_x_keyword_in_every_subschema_position() {
        let probe = || json!({ "x-probe": true });
        let positions = [
            ("properties", json!({ "properties": { "a": probe() } })),
            ("items as an object", json!({ "items": probe() })),
            ("items as a tuple", json!({ "items": [{}, probe()] })),
            ("prefixItems", json!({ "prefixItems": [{}, probe()] })),
            ("$defs", json!({ "$defs": { "a": probe() } })),
            ("definitions", json!({ "definitions": { "a": probe() } })),
            ("allOf", json!({ "allOf": [{}, probe()] })),
            ("anyOf", json!({ "anyOf": [{}, probe()] })),
            ("oneOf", json!({ "oneOf": [{}, probe()] })),
            ("not", json!({ "not": probe() })),
            ("if", json!({ "if": probe() })),
            ("then", json!({ "then": probe() })),
            ("else", json!({ "else": probe() })),
            (
                "additionalProperties",
                json!({ "additionalProperties": probe() }),
            ),
            (
                "patternProperties",
                json!({ "patternProperties": { "^a": probe() } }),
            ),
            (
                "dependentSchemas",
                json!({ "dependentSchemas": { "a": probe() } }),
            ),
            ("dependencies", json!({ "dependencies": { "a": probe() } })),
            ("propertyNames", json!({ "propertyNames": probe() })),
            ("contains", json!({ "contains": probe() })),
            (
                "unevaluatedProperties",
                json!({ "unevaluatedProperties": probe() }),
            ),
            ("unevaluatedItems", json!({ "unevaluatedItems": probe() })),
            ("additionalItems", json!({ "additionalItems": probe() })),
            ("contentSchema", json!({ "contentSchema": probe() })),
            (
                "a deep mix",
                json!({ "properties": { "a": { "items": { "anyOf": [{}, {
                    "additionalProperties": { "not": probe() }
                }] } } } }),
            ),
        ];
        for (position, schema) in positions {
            assert_eq!(
                find_schema_keyword(&schema, &|keyword| keyword.starts_with("x-")),
                Some("x-probe"),
                "{position}"
            );
        }
    }

    /// A property name and a literal value are no keywords, whatever they
    /// spell.
    #[test]
    fn freeze_reads_names_and_literals_as_no_keyword() {
        let x = json!({ "x-probe": true });
        let positions = [
            (
                "a property named x-",
                json!({ "properties": { "x-probe": {} } }),
            ),
            ("enum", json!({ "enum": [x] })),
            ("const", json!({ "const": x })),
            ("default", json!({ "default": x })),
            ("examples", json!({ "examples": [x] })),
        ];
        for (position, schema) in positions {
            assert_eq!(
                find_schema_keyword(&schema, &|keyword| keyword.starts_with("x-")),
                None,
                "{position}"
            );
        }
    }
}
