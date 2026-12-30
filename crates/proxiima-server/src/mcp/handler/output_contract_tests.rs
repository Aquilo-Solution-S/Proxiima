use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

use super::{host_tool_metadata, structured_tool_output};
use crate::HostTool;

#[derive(Debug, Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<String>>>);

#[derive(Default)]
struct Fields(String);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        write!(self.0, " {}={value:?}", field.name()).unwrap();
    }
}

impl Subscriber for CapturedLogs {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap()
            .push(format!("{}{}", event.metadata().level(), fields.0));
    }

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}

fn host_tool(output_schema: Value) -> HostTool {
    HostTool::new(
        "host_shapes",
        "Output contract fixture",
        json!({"type": "object"}),
        proxiima_core::ToolEffect::ReadOnly,
        false,
    )
    .with_output_schema(output_schema)
}

#[test]
fn host_object_union_metadata_lists_the_object_root_alone() {
    for union in ["oneOf", "anyOf"] {
        let schema = json!({
            "title": "HostUnion",
            union: [
                {"type": "object", "properties": {"value": {"type": "string"}}},
                {"type": "object", "properties": {"count": {"type": "integer"}}},
            ],
        });
        let metadata = host_tool_metadata(host_tool(schema.clone())).expect("object union listed");
        let metadata = serde_json::to_value(metadata).unwrap();
        assert_eq!(metadata["outputSchema"], json!({"type": "object"}));
    }
}

#[test]
fn a_host_tool_lists_its_title_and_defaults_to_its_name() {
    let listed = |tool| serde_json::to_value(host_tool_metadata(tool).expect("listed")).unwrap();
    let named = listed(host_tool(json!({"type": "object"})));
    assert_eq!(named["title"], "host_shapes");
    assert_eq!(named["annotations"]["title"], "host_shapes");
    let titled = listed(host_tool(json!({"type": "object"})).with_title("Host shapes"));
    assert_eq!(titled["title"], "Host shapes");
    assert_eq!(titled["annotations"]["title"], "Host shapes");
}

#[test]
fn invalid_host_output_schemas_are_not_listed_and_warn_with_the_tool_name() {
    for schema in [
        json!(true),
        json!(false),
        json!({}),
        json!({"type": "string"}),
        json!({"type": "array", "items": {"type": "object"}}),
        json!({"type": ["object", "null"]}),
        json!({"anyOf": [{"type": "object"}, {"type": "null"}]}),
        json!({"oneOf": []}),
    ] {
        let logs = CapturedLogs::default();
        tracing::subscriber::with_default(logs.clone(), || {
            assert!(
                host_tool_metadata(host_tool(schema.clone())).is_none(),
                "{schema}"
            );
        });
        let events = logs.0.lock().unwrap();
        assert!(
            events.iter().any(|event| event.contains("WARN")
                && event.contains("tool=host_shapes")
                && event
                    .contains("host tool output schema must describe JSON objects; not listed")),
            "{events:?}"
        );
    }
}

fn host_tool_with_input(args_schema: Value) -> HostTool {
    HostTool::new(
        "host_shapes",
        "Input contract fixture",
        args_schema,
        proxiima_core::ToolEffect::ReadOnly,
        false,
    )
}

/// A keyword under `x-proxiima-` is Proxiima's, so a host tool that serves
/// one is not listed, wherever it sits and however it is cased.
#[test]
fn a_host_tool_with_a_reserved_keyword_is_not_listed_and_warns_with_its_name() {
    for (schema, keyword) in [
        (
            json!({"type": "object", "x-proxiima-max-bytes": 10}),
            "x-proxiima-max-bytes",
        ),
        (
            json!({"type": "object", "properties": {"a": {"type": "string", "x-proxiima-other": true}}}),
            "x-proxiima-other",
        ),
        (
            json!({"type": "object", "X-Proxiima-Max-Bytes": 10}),
            "X-Proxiima-Max-Bytes",
        ),
    ] {
        let logs = CapturedLogs::default();
        tracing::subscriber::with_default(logs.clone(), || {
            assert!(
                host_tool_metadata(host_tool_with_input(schema.clone())).is_none(),
                "{schema}"
            );
        });
        let events = logs.0.lock().unwrap();
        assert!(
            events.iter().any(|event| event.contains("WARN")
                && event.contains("tool=host_shapes")
                && event.contains(keyword)),
            "{events:?}"
        );
    }
}

/// Any other `x-` keyword is the host's and goes out where it was written.
#[test]
fn a_host_tool_serves_its_own_x_keywords_unchanged() {
    let schema = json!({
        "type": "object",
        "x-host-note": "kept",
        "properties": {"customer": {"type": "string", "x-reference": "customer"}},
    });
    let listed = host_tool_metadata(host_tool_with_input(schema.clone())).expect("listed");
    let listed = serde_json::to_value(listed).unwrap();
    assert_eq!(listed["inputSchema"], schema);
}

#[test]
fn nonobject_tool_output_is_redacted_and_logs_only_the_tool_name() {
    for output in [
        json!(null),
        json!("private-output"),
        json!(42),
        json!(true),
        json!(["private-output"]),
    ] {
        let logs = CapturedLogs::default();
        let error = tracing::subscriber::with_default(logs.clone(), || {
            structured_tool_output("host_shapes", output).expect_err("non-object output refused")
        });
        assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
        assert_eq!(error.message, proxiima_core::ToolError::INTERNAL_FAULT);
        assert!(error.data.is_none());
        let events = logs.0.lock().unwrap();
        assert!(
            events.iter().any(|event| event.contains("ERROR")
                && event.contains("tool=host_shapes")
                && event.contains("mcp tool output must be a JSON object")),
            "{events:?}"
        );
        assert!(events.iter().all(|event| !event.contains("private-output")));
    }
    let object = json!({"answer": [42], "nested": {"value": null}});
    let (structured, text) = structured_tool_output("host_shapes", object.clone()).unwrap();
    assert_eq!(structured, object);
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), object);
}

#[test]
fn host_instructions_over_the_cap_are_omitted_with_a_warning() {
    let over = "x".repeat(crate::MAX_HOST_INSTRUCTIONS_CHARS + 1);
    let logs = CapturedLogs::default();
    let composed = tracing::subscriber::with_default(logs.clone(), || {
        crate::selfdoc::compose_instructions("Proxiima text.", Some(&over))
    });
    assert_eq!(composed.as_deref(), Some("Proxiima text."));
    let events = logs.0.lock().unwrap();
    assert!(
        events.iter().any(|event| event.contains("WARN")
            && event.contains("host instructions over the length cap; not served")),
        "{events:?}"
    );
    assert!(events.iter().all(|event| !event.contains(&over)));
}
