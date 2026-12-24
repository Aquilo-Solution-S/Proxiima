//! One refused call over both transports: MCP answers a result the model can
//! read and correct, REST its problem document, and a request behavior an
//! error.

use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use proxiima_core::catalog::{Next, ToolCall, ToolEffect};
use proxiima_core::error::ProtocolError;
use proxiima_core::{
    MemoryId, ReplayDrift, RequestBehavior, StorageError, Tool, ToolCtx, ToolError, ToolReply,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::SpiiceRegistry;
use super::nul_arguments::{Surfaces, TestResult};

const TOOL: &str = "proxiima-refusing_send";
const ID: &str = "018f0000-0000-7000-8000-000000000001";

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Invalid,
    Missing,
    Failed,
    Forbidden,
    Layered,
    Unsearched,
    ProviderFailed,
    KeyTaken,
    KeyTakenRaw,
    ReplayChangedRaw,
    HeadMoved,
    HeadMovedRaw,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct SendArgs {
    /// The memory to send.
    id: Uuid,
    /// How the call goes.
    outcome: Outcome,
}

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct SendOutput {}

struct SendTool;

impl Tool for SendTool {
    const OPEN_WORLD: bool = false;
    const TITLE: &'static str = "Send";
    const NAME: &'static str = TOOL;
    const DESCRIPTION: &'static str = "Refuses in the way it is asked to.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::ReadOnly);
    type Args = SendArgs;
    type Output = SendOutput;

    fn call(
        _ctx: ToolCtx,
        args: SendArgs,
    ) -> futures_util::future::BoxFuture<'static, Result<Self::Output, ToolError>> {
        Box::pin(async move {
            Err(match args.outcome {
                Outcome::Invalid => ToolError::InvalidInput("no recipient".into()),
                Outcome::Missing => ToolError::memory_not_found(args.id),
                Outcome::Failed => ToolError::Failure("the relay is closed".into()),
                Outcome::Forbidden => ToolError::NotAuthorized(TOOL.into()),
                Outcome::Layered => ToolError::LayeringViolation(
                    "Summary cannot be derived from Draft d-1; name only Note sources".into(),
                ),
                Outcome::Unsearched => unsearched(None),
                Outcome::ProviderFailed => unsearched(Some("provider answered 503")),
                Outcome::KeyTaken => ProtocolError::idempotency_conflict("k-1", args.id).into(),
                // What a tool that passes the storage's own error on with `?` returns.
                Outcome::KeyTakenRaw => StorageError::IdempotencyConflict {
                    request_id: "k-1".into(),
                    existing: Some(args.id),
                }
                .into(),
                Outcome::ReplayChangedRaw => {
                    StorageError::ReplayChanged(ReplayDrift::FactRefs).into()
                }
                Outcome::HeadMoved => ProtocolError::head_moved(named(), head(args.id)).into(),
                Outcome::HeadMovedRaw => StorageError::HeadMoved {
                    named: named(),
                    head: head(args.id),
                }
                .into(),
            })
        })
    }
}

fn named() -> MemoryId {
    MemoryId::new(Uuid::from_u128(7))
}

fn head(id: Uuid) -> MemoryId {
    MemoryId::new(id)
}

fn unsearched(provider_failure: Option<&str>) -> ToolError {
    ToolError::SpacesUnsearched {
        unsearched_spaces: vec!["current".into(), "space-b".into()],
        provider_failure: provider_failure.map(Into::into),
    }
}

/// What a behavior around the call saw of it.
#[derive(Clone, Debug, Default)]
struct Outcomes(Arc<Mutex<Vec<Result<ToolReply, String>>>>);

#[async_trait::async_trait]
impl RequestBehavior for Outcomes {
    async fn handle(&self, call: ToolCall, next: Next<'_>) -> Result<ToolReply, ToolError> {
        let outcome = next.run(call).await;
        self.0
            .lock()
            .expect("outcomes")
            .push(outcome.as_ref().map_err(ToString::to_string).cloned());
        outcome
    }
}

async fn start() -> TestResult<(Surfaces, Outcomes)> {
    let outcomes = Outcomes::default();
    let mut registry = SpiiceRegistry::new();
    registry.add_tool_or_panic_for_tests::<SendTool>("proxiima-refusing");
    registry.add_request_behavior(outcomes.clone());
    Ok((Surfaces::start(registry).await?, outcomes))
}

/// The text of a refusal answered as a result; the whole message when it is not one.
fn refusal(message: &Value) -> Result<&str, &Value> {
    let result = &message["result"];
    if message.get("error").is_some()
        || result["isError"] != true
        || result.get("structuredContent").is_some()
    {
        return Err(message);
    }
    result["content"][0]["text"].as_str().ok_or(message)
}

#[tokio::test]
async fn refused_arguments_are_a_readable_result_over_mcp_and_keep_their_rest_status()
-> TestResult<()> {
    let (surfaces, outcomes) = start().await?;
    let not_found = format!("memory {ID} not found");
    let mut wrong = Vec::new();
    for (name, args, status, reason) in [
        (
            "does not parse",
            json!({"id": "x", "outcome": "invalid"}),
            StatusCode::BAD_REQUEST,
            "UUID parsing failed",
        ),
        (
            "unknown field, refused before the tool runs",
            json!({"id": ID, "outcome": "invalid", "extra": 1}),
            StatusCode::BAD_REQUEST,
            "extra",
        ),
        (
            "refused by the tool",
            json!({"id": ID, "outcome": "invalid"}),
            StatusCode::BAD_REQUEST,
            "invalid input: no recipient",
        ),
        (
            "names what is not there",
            json!({"id": ID, "outcome": "missing"}),
            StatusCode::NOT_FOUND,
            not_found.as_str(),
        ),
        (
            "failed in the tool's own words",
            json!({"id": ID, "outcome": "failed"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "the relay is closed",
        ),
    ] {
        outcomes.0.lock().expect("outcomes").clear();
        let message = surfaces
            .mcp("tools/call", json!({"name": TOOL, "arguments": args}))
            .await?;
        match refusal(&message) {
            Ok(text) if text.contains(reason) => {}
            _ => wrong.push(format!("{name}: {message}")),
        }
        let seen = std::mem::take(&mut *outcomes.0.lock().expect("outcomes"));
        assert!(
            matches!(&seen[..], [Err(_) | Ok(ToolReply::Failure(_))]),
            "{name}: a behavior never sees a success: {seen:?}"
        );

        let answer = surfaces
            .rest(Method::POST, &format!("/v1/tools/{TOOL}"), Some(args))
            .await;
        assert_eq!(answer.status, status, "{name}");
        assert!(
            answer.json()["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains(reason)),
            "{name}: {}",
            answer.json()
        );
    }
    surfaces.stop().await;
    assert!(
        wrong.is_empty(),
        "not a readable result:\n{}",
        wrong.join("\n")
    );
    Ok(())
}

/// A refusal other arguments mend is a result that says what to change, with
/// its details in `_meta`, in every spelling a tool can return it. REST keeps
/// its status, its `detail` and the version it names.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_mendable_refusal_is_a_readable_result_over_mcp_and_keeps_its_rest_answer()
-> TestResult<()> {
    let (surfaces, _) = start().await?;
    let taken = format!(
        "idempotency_key k-1 already names {ID} with other content; resend it unchanged to \
         replay, or use a new key for a new write and, where the refused tool or item \
         takes `supersedes`, name {ID} \
         there to revise it"
    );
    let drift = "fact replay changed declared refs";
    let moved = format!(
        "version {} is not the head of its series, {ID} is",
        named().into_inner()
    );
    let read_first = format!("{moved}; nothing was written; read {ID} before you revise it");
    let no_route = "semantic search unavailable: no usable embedding route for current, space-b";
    let provider = format!("{no_route}; the embedding provider failed: provider answered 503");
    let layered = "layering violation: Summary cannot be derived from Draft d-1; name only \
                   Note sources";
    let conflict = json!({"code": "idempotency_conflict", "existing": ID});
    let head_moved = json!({"code": "head_moved", "existing": ID});
    let mut wrong = Vec::new();
    for (outcome, text, change, details, status, detail) in [
        (
            "layered",
            layered.to_owned(),
            "name only Note sources",
            json!({"code": "layering_violation"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            layered.to_owned(),
        ),
        (
            "unsearched",
            no_route.to_owned(),
            "set `mode` to hybrid or lexical",
            json!({"code": "spaces_unsearched", "unsearched_spaces": ["current", "space-b"]}),
            StatusCode::SERVICE_UNAVAILABLE,
            no_route.to_owned(),
        ),
        (
            "provider_failed",
            provider.clone(),
            "a retry may succeed; `mode` lexical searches without the provider",
            json!({
                "code": "spaces_unsearched",
                "unsearched_spaces": ["current", "space-b"],
                "provider_failure": "provider answered 503",
            }),
            StatusCode::SERVICE_UNAVAILABLE,
            provider,
        ),
        (
            "key_taken",
            format!("idempotency_conflict: {taken}"),
            "use a new key for a new write",
            conflict.clone(),
            StatusCode::CONFLICT,
            format!("IdempotencyConflict: {taken}"),
        ),
        (
            "key_taken_raw",
            format!("idempotency_conflict: {taken}"),
            "use a new key for a new write",
            conflict,
            StatusCode::CONFLICT,
            "storage: idempotency_conflict:k-1".to_owned(),
        ),
        (
            "replay_changed_raw",
            format!("idempotency_conflict: {drift}"),
            "use a new key for a new write",
            json!({"code": "idempotency_conflict"}),
            StatusCode::CONFLICT,
            format!("storage: {drift}"),
        ),
        (
            "head_moved",
            format!("head_moved: {read_first}"),
            "before you revise it",
            head_moved.clone(),
            StatusCode::CONFLICT,
            format!("HeadMoved: {read_first}"),
        ),
        (
            "head_moved_raw",
            format!("head_moved: {read_first}"),
            "before you revise it",
            head_moved,
            StatusCode::CONFLICT,
            format!("storage: {moved}"),
        ),
    ] {
        let args = json!({"id": ID, "outcome": outcome});
        let message = surfaces
            .mcp("tools/call", json!({"name": TOOL, "arguments": args}))
            .await?;
        match refusal(&message) {
            Ok(said)
                if said.starts_with(&text)
                    && said.contains(change)
                    && message["result"]["_meta"]["dev.proxiima/error"] == details => {}
            _ => wrong.push(format!("{outcome}: {message}")),
        }

        let answer = surfaces
            .rest(Method::POST, &format!("/v1/tools/{TOOL}"), Some(args))
            .await;
        assert_eq!(answer.status, status, "{outcome}");
        let problem = answer.json();
        assert_eq!(problem["detail"], detail, "{outcome}");
        assert_eq!(
            problem.get("existing"),
            details.get("existing"),
            "{outcome}"
        );
    }
    surfaces.stop().await;
    assert!(
        wrong.is_empty(),
        "not a readable result:\n{}",
        wrong.join("\n")
    );
    Ok(())
}

/// The reserved call-context arguments are arguments too.
#[tokio::test]
async fn a_refused_call_context_argument_is_a_readable_result() -> TestResult<()> {
    let (surfaces, _) = start().await?;
    let mut wrong = Vec::new();
    for (field, value) in [
        ("model_id", json!(7)),
        ("caller_self_perspective", json!("x")),
    ] {
        let mut args = json!({"id": ID, "outcome": "invalid"});
        args[field] = value;
        let message = surfaces
            .mcp("tools/call", json!({"name": TOOL, "arguments": args}))
            .await?;
        match refusal(&message) {
            Ok(text) if text.contains(field) => {}
            _ => wrong.push(format!("{field}: {message}")),
        }
    }
    surfaces.stop().await;
    assert!(
        wrong.is_empty(),
        "not a readable result:\n{}",
        wrong.join("\n")
    );
    Ok(())
}

/// A call no tool or authorization admits, and every refused read, is a
/// JSON-RPC error.
#[tokio::test]
async fn an_unknown_tool_a_refused_authorization_and_a_missing_resource_stay_protocol_errors()
-> TestResult<()> {
    let (surfaces, _) = start().await?;
    for (method, params, code) in [
        (
            "tools/call",
            json!({"name": "no_such_tool", "arguments": {}}),
            -32602,
        ),
        // The tool is unknown whatever its arguments hold.
        (
            "tools/call",
            json!({"name": "no_such_tool", "arguments": {"model_id": 7}}),
            -32602,
        ),
        (
            "tools/call",
            json!({"name": TOOL, "arguments": {"id": ID, "outcome": "forbidden"}}),
            -32600,
        ),
        (
            "resources/read",
            json!({"uri": "proxiima://no-such-resource"}),
            -32002,
        ),
        (
            "resources/read",
            json!({"uri": "proxiima://goals?unknown=1"}),
            -32602,
        ),
    ] {
        let message = surfaces.mcp(method, params.clone()).await?;
        assert!(message.get("result").is_none(), "{params}: {message}");
        assert_eq!(message["error"]["code"], code, "{params}: {message}");
    }
    surfaces.stop().await;
    Ok(())
}
