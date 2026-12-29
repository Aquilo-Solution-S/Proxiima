//! Every read the served catalog offers, asked at once, so that a test about
//! what a caller may not see covers a read that is added later.

use std::collections::BTreeMap;

use futures::StreamExt as _;
use proxiima_core::OwnerId;
use proxiima_core::catalog::{ToolEffect, all_core_resources};
use serde_json::{Map, Value};

use super::ResolvedAuthz;
use super::goal_evidence_kinds::Env;

/// What a caller asks about.
pub(super) struct Cue {
    /// The words a search is asked for.
    pub(super) words: &'static str,
    /// The entities each read that names one is asked for.
    pub(super) ids: Vec<String>,
    /// The space a read that names one is asked for.
    pub(super) space: OwnerId,
}

/// Each request `subject` can make, with what it answers. A refusal is an
/// answer too.
pub(super) async fn read_everything(
    env: &Env,
    subject: OwnerId,
    authz: &ResolvedAuthz,
    cue: &Cue,
) -> BTreeMap<String, String> {
    let resources = all_core_resources()
        .flat_map(|resource| uris(resource.uri_template, cue))
        .map(Request::Resource);
    let tools = env.registry().list_mcp_tools().iter().flat_map(|tool| {
        let mut asked: Vec<(Option<&str>, &Value)> = tool
            .actions()
            .filter(|(_, effect)| *effect == ToolEffect::ReadOnly)
            .filter_map(|(action, _)| Some((Some(action), tool.action_argument_schema(action)?)))
            .collect();
        if tool.effect == Some(ToolEffect::ReadOnly) {
            asked.push((None, &tool.args_schema));
        }
        asked.into_iter().flat_map(move |(action, schema)| {
            arguments(tool.name, schema, cue)
                .into_iter()
                .map(move |mut args| {
                    if let Some(action) = action {
                        args.insert("action".into(), action.into());
                    }
                    Request::Tool(tool.name, Value::Object(args))
                })
        })
    });
    let requests: Vec<Request> = resources.chain(tools).collect();
    futures::stream::iter(requests)
        .map(|request| async move {
            match request {
                Request::Resource(uri) => {
                    let answer = env.read_as_member(subject, authz, &uri).await;
                    (uri, format!("{answer:?}"))
                }
                Request::Tool(name, args) => {
                    let request = format!("{name} {args}");
                    let answer = env.call_as_member(subject, authz, name, args).await;
                    (request, format!("{answer:?}"))
                }
            }
        })
        .buffer_unordered(8)
        .collect()
        .await
}

enum Request {
    Resource(String),
    Tool(&'static str, Value),
}

/// The URIs of one resource template: its path for each id, plain and with
/// the parameters that show more.
fn uris(template: &str, cue: &Cue) -> Vec<String> {
    let (path, parameters) = template
        .trim_end_matches('}')
        .split_once("{?")
        .unwrap_or((template, ""));
    let path = path
        .replace("{schema_id}", "core/simple-text-v1")
        .replace("{schema_version}", "1");
    let paths: Vec<String> = if path.contains("{id}") {
        cue.ids.iter().map(|id| path.replace("{id}", id)).collect()
    } else {
        vec![path]
    };
    assert!(
        paths.iter().all(|path| !path.contains('{')),
        "{template}: say what this path names"
    );
    let mut queries = vec![String::new()];
    for parameter in parameters.split(',').filter(|name| !name.is_empty()) {
        let values: &[&str] = match parameter {
            "ids" => &[&cue.ids.join(",")],
            "neighbor_edges" => &["structural"],
            "version" => &["head"],
            "direction" => &["ancestors", "descendants"],
            "state" => &["Achieved", "Abandoned"],
            "depth" => &["3"],
            // The rest narrow or page a read.
            _ => &[],
        };
        queries.extend(values.iter().map(|value| format!("?{parameter}={value}")));
    }
    paths
        .iter()
        .flat_map(|path| queries.iter().map(move |query| format!("{path}{query}")))
        .collect()
}

/// Argument sets for one read tool: every combination of the cues it takes.
fn arguments(tool: &str, schema: &Value, cue: &Cue) -> Vec<Map<String, Value>> {
    let required: Vec<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut sets = vec![Map::new()];
    for (name, property) in schema["properties"].as_object().into_iter().flatten() {
        let ids = || cue.ids.iter().cloned().map(Value::from);
        let values: Vec<Value> = match name.as_str() {
            "action" => continue,
            // By word and, in words the entity does not hold, by vector.
            "query" => vec![cue.words.into(), "nothing it says".into()],
            "subjects" | "seeds" => ids().map(|id| vec![id].into()).collect(),
            "decision" | "fact" | "cited_object_id" => ids().collect(),
            "kind" | "mode" | "direction" => choices(schema, property),
            "group" => vec![cue.space.to_string().into()],
            _ if required.contains(&name.as_str()) => {
                panic!("{tool}: say what `{name}` asks about")
            }
            _ => continue,
        };
        let optional = !required.contains(&name.as_str());
        sets = sets
            .iter()
            .flat_map(|set| {
                values
                    .iter()
                    .map(|value| {
                        let mut set = set.clone();
                        set.insert(name.clone(), value.clone());
                        set
                    })
                    .chain(optional.then(|| set.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
    }
    sets
}

/// The values a closed choice in `schema` admits.
fn choices(schema: &Value, property: &Value) -> Vec<Value> {
    if let Some(reference) = property["$ref"].as_str() {
        let target = schema.pointer(reference.trim_start_matches('#'));
        return choices(schema, target.expect("a schema resolves its references"));
    }
    if !property["const"].is_null() {
        return vec![property["const"].clone()];
    }
    if let Some(values) = property["enum"].as_array() {
        return values.iter().filter(|v| !v.is_null()).cloned().collect();
    }
    ["anyOf", "oneOf"]
        .iter()
        .filter_map(|key| property[key].as_array())
        .flatten()
        .flat_map(|branch| choices(schema, branch))
        .collect()
}
