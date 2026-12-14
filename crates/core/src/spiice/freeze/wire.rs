//! The `x-` keywords a served input schema carries
//! (`Proxiima.ToolSurface.wireExtensionAdmitted`): one predicate, asked by
//! freeze for every registered tool and by the host tool listing for a host
//! tool. A keyword under `x-proxiima-` is Proxiima's; any other is its
//! tool's own.

use super::{SpiiceRegistry, SpiiceRegistryError};
use crate::catalog::core_tools::RecordUtteranceBatchTool;
use crate::catalog::schema::find_schema_keyword;
use crate::{Tool, ToolOrigin};

/// The head of every `x-` keyword Proxiima defines, matched ignoring ASCII
/// case.
const RESERVED_PREFIX: &str = crate::ledger!(Proxiima.ToolSurface.reservedExtensionPrefix);

impl SpiiceRegistry {
    /// Refuse a tool whose wire input schema carries an `x-` keyword its
    /// source may not serve, nested ones included.
    pub(super) fn validate_wire_extensions(&self) -> Result<(), SpiiceRegistryError> {
        for tool in &self.mcp_tools {
            let source = match tool.origin {
                ToolOrigin::Substrate => SchemaSource::Substrate,
                ToolOrigin::Spiice(_) => SchemaSource::Spiice,
            };
            let served = if tool.name == RecordUtteranceBatchTool::NAME {
                ServedTool::RecordUtteranceBatch
            } else {
                ServedTool::Other
            };
            if let Some(keyword) = refused_keyword(source, served, &tool.args_schema) {
                return Err(SpiiceRegistryError::UnownedWireExtension {
                    name: tool.name,
                    keyword: keyword.to_owned(),
                });
            }
        }
        Ok(())
    }
}

/// The first keyword under Proxiima's reserved `x-proxiima-` prefix, in any
/// letter case, that a host tool's input schema carries, nested ones
/// included. A client reads such a keyword as a Proxiima contract, so the
/// host tool listing does not serve the schema. Any other `x-` keyword is
/// the host's and is served unchanged.
#[must_use]
pub fn host_schema_reserved_keyword(schema: &serde_json::Value) -> Option<&str> {
    refused_keyword(SchemaSource::HostTool, ServedTool::Other, schema)
}

fn refused_keyword(
    source: SchemaSource,
    tool: ServedTool,
    schema: &serde_json::Value,
) -> Option<&str> {
    find_schema_keyword(schema, &|keyword| {
        wire_extension(keyword)
            .is_some_and(|extension| !wire_extension_admitted(source, tool, extension))
    })
}

/// Where a served input schema comes from.
#[derive(Clone, Copy, Debug)]
enum SchemaSource {
    Substrate,
    Spiice,
    HostTool,
}

/// The tool whose input schema carries the keyword.
#[derive(Clone, Copy, Debug)]
enum ServedTool {
    RecordUtteranceBatch,
    Other,
}

/// An `x-` keyword, by who defines it.
#[derive(Clone, Copy, Debug)]
enum WireExtension {
    BatchByteLimit,
    Reserved,
    HostOwned,
}

/// Which `x-` keyword `keyword` is; `None` for one that does not start with
/// `x-` in any letter case.
fn wire_extension(keyword: &str) -> Option<WireExtension> {
    let under = |prefix: &str| {
        keyword
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    };
    if keyword == RecordUtteranceBatchTool::MAX_BYTES_KEYWORD {
        Some(WireExtension::BatchByteLimit)
    } else if under(RESERVED_PREFIX) {
        Some(WireExtension::Reserved)
    } else if under("x-") {
        Some(WireExtension::HostOwned)
    } else {
        None
    }
}

/// `Proxiima.ToolSurface.wireExtensionAdmitted`, case by case. Core serves
/// its batch byte limit on the batch tool and nothing else
/// (`Proxiima.ToolSurface.core_serves_only_the_batch_byte_limit`); a spiice
/// or host tool serves its own keywords
/// (`Proxiima.ToolSurface.host_owned_extension_is_served`) and none under the
/// reserved prefix, so the prefix names a keyword's owner
/// (`Proxiima.ToolSurface.served_extension_prefix_names_its_owner`).
fn wire_extension_admitted(
    source: SchemaSource,
    tool: ServedTool,
    extension: WireExtension,
) -> bool {
    use {SchemaSource as S, ServedTool as T, WireExtension as E};
    match (source, tool, extension) {
        (S::Substrate, T::RecordUtteranceBatch, E::BatchByteLimit)
        | (S::Spiice | S::HostTool, T::RecordUtteranceBatch | T::Other, E::HostOwned) => true,
        (S::Substrate, T::RecordUtteranceBatch, E::Reserved | E::HostOwned)
        | (S::Substrate, T::Other, E::BatchByteLimit | E::Reserved | E::HostOwned)
        | (
            S::Spiice | S::HostTool,
            T::RecordUtteranceBatch | T::Other,
            E::BatchByteLimit | E::Reserved,
        ) => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{SchemaSource, ServedTool, WireExtension, wire_extension, wire_extension_admitted};
    use crate::catalog::core_tools::RecordUtteranceBatchTool;
    use crate::catalog::schema::find_schema_keyword;

    /// The ledger's table, replayed against the predicate freeze and the
    /// host tool listing ask.
    #[test]
    fn wire_extension_admission_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/ledger_vectors.json")).unwrap();
        let rows = vectors["Proxiima.ToolSurface.wireExtensionAdmitted"]
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 18);
        for row in rows {
            let source = match row["in"][0].as_str().unwrap() {
                "substrate" => SchemaSource::Substrate,
                "spiice" => SchemaSource::Spiice,
                "hostTool" => SchemaSource::HostTool,
                other => panic!("unknown source {other}"),
            };
            let tool = match row["in"][1].as_str().unwrap() {
                "recordUtteranceBatch" => ServedTool::RecordUtteranceBatch,
                "other" => ServedTool::Other,
                other => panic!("unknown tool {other}"),
            };
            let keyword = match row["in"][2].as_str().unwrap() {
                "batchByteLimit" => RecordUtteranceBatchTool::MAX_BYTES_KEYWORD,
                "reserved" => "x-proxiima-other",
                "hostOwned" => "x-reference",
                other => panic!("unknown extension {other}"),
            };
            let extension = wire_extension(keyword).expect("an x- keyword");
            assert_eq!(
                wire_extension_admitted(source, tool, extension),
                row["out"].as_bool().unwrap(),
                "{row}"
            );
        }
    }

    /// The reserved prefix is matched ignoring ASCII case, the batch limit
    /// only as core spells it, and a keyword outside `x-` is no extension.
    #[test]
    fn a_keyword_is_classified_by_its_prefix_in_any_letter_case() {
        for (keyword, expected) in [
            ("x-proxiima-max-bytes", Some("batch")),
            ("X-Proxiima-Max-Bytes", Some("reserved")),
            ("x-proxiima-other", Some("reserved")),
            ("X-PROXIIMA-OTHER", Some("reserved")),
            ("x-reference", Some("host")),
            ("X-Reference", Some("host")),
            ("x-proxiima", Some("host")),
            ("reference", None),
            ("type", None),
            ("x", None),
        ] {
            let found = wire_extension(keyword).map(|extension| match extension {
                WireExtension::BatchByteLimit => "batch",
                WireExtension::Reserved => "reserved",
                WireExtension::HostOwned => "host",
            });
            assert_eq!(found, expected, "{keyword}");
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
