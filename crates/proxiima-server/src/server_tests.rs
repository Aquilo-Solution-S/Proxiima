use std::sync::Arc;

use super::*;
use crate::auth::AuthContext;
use proxiima_core::catalog::core_tools::walk_memory_lineage::WalkMemoryLineageDirectionArg;
use proxiima_core::catalog::{
    ActionArgSpec, HostToolCall, OwnerNeed, ToolAnswer, ToolAudience, ToolContent,
};
use proxiima_core::{
    AuthzContext, OwnerId, ScopeKey, ServedSurface, SpiiceRegistry, ToolScope, UserId,
};
use proxiima_core::{Tool, ToolCtx};

fn fake_owner() -> OwnerId {
    OwnerId::from(UserId::new(uuid::Uuid::now_v7()))
}

#[derive(Debug)]
struct RecordingBehavior(Arc<std::sync::Mutex<Vec<String>>>);

#[async_trait::async_trait]
impl proxiima_core::RequestBehavior for RecordingBehavior {
    async fn handle(&self, call: ToolCall, next: Next<'_>) -> Result<ToolReply, ToolError> {
        self.0.lock().expect("lock").push(call.name.clone());
        next.run(call).await
    }
}

#[derive(Debug)]
enum ChangeHostInput {
    Name,
    Arguments,
    Owner,
}

#[async_trait::async_trait]
impl proxiima_core::RequestBehavior for ChangeHostInput {
    async fn handle(&self, mut call: ToolCall, next: Next<'_>) -> Result<ToolReply, ToolError> {
        match self {
            Self::Name => call.name = "host_write".to_owned(),
            Self::Arguments => call.args["value"] = serde_json::json!(2),
            Self::Owner => call.ctx = call.ctx.with_owner(fake_owner()),
        }
        next.run(call).await
    }
}

#[tokio::test]
async fn a_host_tool_requires_the_admitted_name_owner_and_arguments() {
    let owner = fake_owner();
    let auth = AuthContext {
        owner,
        authz: AuthzContext::single_owner(&owner, AuthPath::HostBearer),
    };
    for change in [
        ChangeHostInput::Name,
        ChangeHostInput::Arguments,
        ChangeHostInput::Owner,
    ] {
        let mut registry = SpiiceRegistry::new();
        registry.add_request_behavior(change);
        let server = ToolHost::from_engine(
            proxiima_core::test_fixtures::rejecting_engine(Arc::new(
                registry.freeze_or_panic_for_tests(),
            )),
            SpiiceServices::default(),
        )
        .with_host_tools(Arc::new(EchoHostTools));
        let result = server
            .call_tool(
                "host_echo",
                serde_json::json!({"value": 1}),
                author(),
                Some(auth.clone()),
            )
            .await;
        assert!(
            matches!(
                result,
                Err(ToolInvocationError::Tool(ToolError::InputNotAdmitted))
            ),
            "{result:?}"
        );
    }
}

#[derive(Debug)]
struct EchoHostTools;

#[derive(Debug)]
struct OutputHostTools(serde_json::Value);

#[async_trait::async_trait]
impl HostTools for OutputHostTools {
    async fn list(&self, _: &AuthContext) -> Result<Vec<HostTool>, ToolError> {
        Ok(vec![host_tool("host_output", READ)])
    }

    async fn call(&self, _: ToolCall) -> Result<ToolReply, ToolError> {
        Ok(ToolReply::Structured(self.0.clone()))
    }
}

#[tokio::test]
async fn direct_host_tool_calls_require_object_outputs() {
    let owner = fake_owner();
    let auth = AuthContext {
        owner,
        authz: AuthzContext::single_owner(&owner, AuthPath::HostBearer),
    };
    for output in [
        serde_json::json!(null),
        serde_json::json!("private-output"),
        serde_json::json!(42),
        serde_json::json!(true),
        serde_json::json!(["private-output"]),
        serde_json::json!({"answer": [42], "nested": {"value": null}}),
    ] {
        let server = make_server().with_host_tools(Arc::new(OutputHostTools(output.clone())));
        let result = server
            .call_tool(
                "host_output",
                serde_json::json!({}),
                author(),
                Some(auth.clone()),
            )
            .await;
        if output.is_object() {
            assert_eq!(result.unwrap(), output);
        } else {
            let Err(ToolInvocationError::Tool(error)) = result else {
                panic!("non-object output must return a tool error: {result:?}");
            };
            assert!(matches!(&error, ToolError::Other(_)));
            assert_eq!(error.kind(), ToolErrorKind::Internal);
            assert_eq!(error.client_message(), ToolError::INTERNAL_FAULT);
            assert!(!error.to_string().contains("private-output"));
        }
    }
}

const READ: proxiima_core::ToolEffect = proxiima_core::ToolEffect::ReadOnly;
const WRITE: proxiima_core::ToolEffect =
    proxiima_core::ToolEffect::Additive(proxiima_core::Replay::NonIdempotent);

fn host_tool(name: &str, effect: proxiima_core::ToolEffect) -> HostTool {
    HostTool::new(
        name,
        format!("{name} fixture"),
        serde_json::json!({"type": "object"}),
        effect,
        false,
    )
    .with_output_schema(serde_json::json!({"type": "object"}))
}

#[async_trait::async_trait]
impl HostTools for EchoHostTools {
    async fn list(&self, _auth: &AuthContext) -> Result<Vec<HostTool>, ToolError> {
        Ok(vec![
            host_tool("host_echo", READ),
            host_tool("host_write", WRITE),
            // Shadowed by the registry's own tool of this name.
            host_tool("core_memory_spaces", READ),
            // A registry tool's name in another spelling, a scope-key
            // shape, an action-leaf shape, a repeat, and an overlong name.
            host_tool("core:memory_spaces", READ),
            host_tool("resource:graph", WRITE),
            host_tool("core_goal:set", WRITE),
            host_tool("host_echo", WRITE),
            host_tool(&"h".repeat(MAX_HOST_TOOL_NAME_CHARS + 1), READ),
        ])
    }

    async fn call(&self, call: ToolCall) -> Result<ToolReply, ToolError> {
        let marker = call
            .ctx
            .service::<HostToolCall>()
            .ok_or_else(|| ToolError::Other("no host-call marker".into()))?;
        Ok(ToolReply::Structured(serde_json::json!({
            "tool": call.name,
            "marker": marker.name(),
            "args": call.args,
        })))
    }
}

fn author() -> ToolCaller {
    ToolCaller::new("test", "test", "0")
}

/// A host tool is flat, so its palette key is `ScopeKey::Tool(name)`. The
/// name grammar is what keeps it so: of every short string over an
/// alphabet that holds the delimiter, a space and a slash, the ones the
/// host accepts all parse to a `Tool` key printing as the name, and every
/// one that would parse to a leaf or a resource key is refused.
#[test]
fn no_served_host_tool_name_can_spell_a_leaf_or_a_resource_key() {
    let registry = SpiiceRegistry::new().freeze_or_panic_for_tests();
    let alphabet = ['a', 'b', ':', '.', '-', ' ', '/'];
    let mut names = vec![String::new()];
    let mut layer = vec![String::new()];
    for _ in 0..4 {
        layer = layer
            .iter()
            .flat_map(|prefix| alphabet.iter().map(move |c| format!("{prefix}{c}")))
            .collect();
        names.extend(layer.iter().cloned());
    }
    names.extend(["resource", "resource:memory", "core_goal:set"].map(String::from));

    let (mut served, mut spelled_otherwise) = (0, 0);
    for name in &names {
        let refusal = host_tool_name_refusal(&registry, name, &[]);
        match ScopeKey::parse(name) {
            Ok(ScopeKey::Tool(tool)) if refusal.is_none() => {
                assert_eq!(tool.to_string(), *name);
                served += 1;
            }
            Ok(ScopeKey::Action { .. } | ScopeKey::Resource(_)) => {
                assert!(refusal.is_some(), "{name:?} spells a leaf or a resource");
                spelled_otherwise += 1;
            }
            Ok(ScopeKey::Tool(_)) | Err(_) => {
                assert!(refusal.is_some(), "{name:?} is no flat tool name");
            }
        }
    }
    assert!(
        served > 100 && spelled_otherwise > 100,
        "{served} {spelled_otherwise}"
    );
    // A flat tool named like the resource prefix is still a flat tool.
    assert_eq!(host_tool_name_refusal(&registry, "resource", &[]), None);
}

/// A host tool runs through the registry's behaviors, scope gate first,
/// and the gate classifies it from the host's declaration.
#[tokio::test]
async fn a_host_tool_dispatches_through_the_request_behaviors() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut registry = SpiiceRegistry::new();
    registry.add_request_behavior(RecordingBehavior(Arc::clone(&seen)));
    let server = ToolHost::from_engine(
        proxiima_core::test_fixtures::rejecting_engine(Arc::new(
            registry.freeze_or_panic_for_tests(),
        )),
        SpiiceServices::default(),
    )
    .with_host_tools(Arc::new(EchoHostTools));
    let owner = fake_owner();
    let auth = AuthContext {
        owner,
        authz: AuthzContext::single_owner(&owner, AuthPath::HostBearer),
    };
    let listed: Vec<String> = server
        .host_tools_for(&auth)
        .await
        .expect("the source lists")
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(
        listed,
        ["host_echo", "host_write"],
        "only well-formed, unshadowed, first-listed names are served"
    );

    let output = server
        .call_tool(
            "host_echo",
            serde_json::json!({"x": 1}),
            author(),
            Some(auth.clone()),
        )
        .await
        .expect("owner calls a host tool");
    assert_eq!(
        output,
        serde_json::json!({"tool": "host_echo", "marker": "host_echo", "args": {"x": 1}})
    );
    assert_eq!(*seen.lock().expect("lock"), ["host_echo"]);

    // Exact caller keys gate both reads and writes by their own names.
    let narrowed = AuthContext {
        owner,
        authz: auth.authz.clone().with_tool_scope(ToolScope::Palette(vec![
            ScopeKey::parse("host_echo").expect("a scope key"),
        ])),
    };
    assert!(matches!(
        server
            .call_tool("host_write", serde_json::json!({}), author(), Some(narrowed))
            .await,
        Err(ToolInvocationError::NotAuthorized(name)) if name == "host_write"
    ));

    // A viewer reads through a read-only host tool and cannot write.
    let group = OwnerId::from(proxiima_core::GroupId::new(uuid::Uuid::now_v7()));
    let viewer = AuthContext {
        owner: group,
        authz: AuthzContext::for_subject_with_role(
            UserId::new(uuid::Uuid::now_v7()),
            [(group, proxiima_core::Role::viewer())],
            AuthPath::HostBearer,
        )
        .narrowed_to_owner(group)
        .expect("viewer narrows"),
    };
    server
        .call_tool(
            "host_echo",
            serde_json::json!({}),
            author(),
            Some(viewer.clone()),
        )
        .await
        .expect("a read-only host tool admits a viewer");
    assert!(matches!(
        server
            .call_tool("host_write", serde_json::json!({}), author(), Some(viewer))
            .await,
        Err(ToolInvocationError::NotAuthorized(name)) if name == "host_write"
    ));
    assert!(matches!(
        server
            .call_tool(
                "host_echo",
                serde_json::json!({"a": "\0"}),
                author(),
                Some(auth)
            )
            .await,
        Err(ToolInvocationError::Tool(ToolError::InvalidInput(_)))
    ));
}

fn make_server() -> ToolHost {
    ToolHost::from_engine(
        proxiima_core::test_fixtures::rejecting_engine(Arc::new(
            SpiiceRegistry::new().freeze_or_panic_for_tests(),
        )),
        SpiiceServices::default(),
    )
}

#[tokio::test]
async fn nul_validation_preserves_host_auth_and_unknown_tool_priority() {
    let server = make_server();
    let owner = fake_owner();
    let auth = AuthContext {
        owner,
        authz: AuthzContext::single_owner(&owner, AuthPath::HostBearer),
    };
    let author = ToolCaller::new("test", "test", "0");
    let args = serde_json::json!({"value": "bad\0input"});
    assert!(matches!(
        server
            .call_tool("core_memory_spaces", args.clone(), author.clone(), None)
            .await,
        Err(ToolInvocationError::NotAuthorized(_))
    ));
    assert!(matches!(
        server
            .call_tool(
                "unknown_tool",
                args.clone(),
                author.clone(),
                Some(auth.clone())
            )
            .await,
        Err(ToolInvocationError::ToolNotFound(_))
    ));
    assert!(matches!(
        server.call_tool("core_memory_spaces", args, author, Some(auth)).await,
        Err(ToolInvocationError::Tool(ToolError::InvalidInput(message)))
            if message == r#"arguments must not contain NUL (U+0000): "/value""#
    ));
}

/// The caller is a per-call struct an out-of-tree host builds by hand, and
/// `ToolCaller::model_id` is the label a spiice tool records: under a
/// binding it is the bound identity, and a differing one is refused, also
/// for callers that did not go through a transport edge.
#[test]
fn ctx_for_reconciles_the_model_label_against_the_credential() {
    let server = make_server();
    let owner = fake_owner();
    let auth = AuthContext {
        owner,
        authz: AuthzContext::single_owner(&owner, AuthPath::HostBearer)
            .with_trusted_model_id("acme/runner-v3")
            .expect("a well-formed runner id binds"),
    };
    let author = |model_id: &str| ToolCaller::new(model_id, "test", "0");

    let ctx = server
        .ctx_for(author("acme/runner-v3"), &auth)
        .expect("an agreeing author is accepted");
    assert_eq!(ctx.caller().model_id, "acme/runner-v3");

    let err = server
        .ctx_for(author("openai/gpt-9"), &auth)
        .expect_err("a stale label may not reach a spiice as the one to record");
    assert_eq!(err.kind(), ToolErrorKind::InvalidInput);
}

/// Without a binding the caller's own label stands.
#[test]
fn ctx_for_keeps_the_callers_label_without_a_binding() {
    let server = make_server();
    let owner = fake_owner();
    let auth = AuthContext {
        owner,
        authz: AuthzContext::single_owner(&owner, AuthPath::HostBearer),
    };

    let ctx = server
        .ctx_for(ToolCaller::new("caller/model", "test", "0"), &auth)
        .expect("no binding, no conflict");

    assert_eq!(ctx.caller().model_id, "caller/model");
}

#[test]
fn parse_resource_uri_projects_known_resources() {
    let memory = parse_resource_uri(
        "proxiima://memory/018f0000-0000-7000-8000-000000000001?neighbor_edges=structural",
    )
    .expect("memory resource");
    assert!(matches!(
        memory,
        ParsedResource::Memory(GetMemoryArgs {
            neighbor_edges: proxiima_core::NeighborEdges::Structural,
            ..
        })
    ));

    let head =
        parse_resource_uri("proxiima://memory/018f0000-0000-7000-8000-000000000001?version=head")
            .expect("head resource");
    assert!(matches!(
        head,
        ParsedResource::Memory(GetMemoryArgs {
            version: VersionSelector::Head,
            ..
        })
    ));
    assert!(
        parse_resource_uri("proxiima://memory/018f0000-0000-7000-8000-000000000001?version=newest")
            .is_err()
    );
    assert!(matches!(
        parse_resource_uri(
            "proxiima://memory/018f0000-0000-7000-8000-000000000001?expand_neighbors=true"
        ),
        Err(ResourceUriError::InvalidQuery { .. })
    ));
    assert!(matches!(
        parse_resource_uri(
            "proxiima://memory/018f0000-0000-7000-8000-000000000001/lineage?unknown_param=1"
        ),
        Err(ResourceUriError::InvalidQuery { .. })
    ));

    let lineage =
        parse_resource_uri("proxiima://memory/018f0000-0000-7000-8000-000000000001/lineage?direction=descendants&depth=2&limit=7")
            .expect("lineage resource");
    assert!(matches!(
        lineage,
        ParsedResource::MemoryLineage(WalkMemoryLineageArgs {
            direction: WalkMemoryLineageDirectionArg::Descendants,
            depth: 2,
            limit: 7,
            ..
        })
    ));

    assert_eq!(
        parse_resource_uri("proxiima://memory//lineage").unwrap_err(),
        ResourceUriError::UnknownPath
    );
    assert_eq!(
        parse_resource_uri("proxiima://memory/one/two/lineage").unwrap_err(),
        ResourceUriError::UnknownPath
    );
}

/// `proxiima://memories/counts` shares the `memories` path key with the
/// batch read and is the only tail under it; the batch read keeps its
/// exact path, its required `ids` and its own scope key.
#[test]
fn parse_resource_uri_serves_memories_batch_and_counts() {
    let counts = parse_resource_uri("proxiima://memories/counts").expect("counts resource");
    assert!(matches!(
        counts,
        ParsedResource::MemoryCounts(MemoryCountsArgs { space: None })
    ));
    assert_eq!(counts.scope_key(), protocol_resource::MEMORY_COUNTS);

    // A space alone narrows it: another parameter would count something else
    // than its sender asked for.
    assert!(matches!(
        parse_resource_uri("proxiima://memories/counts?space=current"),
        Ok(ParsedResource::MemoryCounts(MemoryCountsArgs { space: Some(space) }))
            if space == "current"
    ));
    parse_resource_uri("proxiima://memories/counts?ids=unused").unwrap_err();
    assert_eq!(
        parse_resource_uri("proxiima://memories/counts?ids").unwrap_err(),
        ResourceUriError::MalformedQueryPair { pair: "ids".into() }
    );

    for other in [
        "proxiima://memories/other",
        "proxiima://memories/",
        "proxiima://memories/counts/",
        "proxiima://memories/counts/more",
        "proxiima://memories/Counts",
    ] {
        assert_eq!(
            parse_resource_uri(other).unwrap_err(),
            ResourceUriError::UnknownPath,
            "{other}"
        );
    }

    let batch = parse_resource_uri("proxiima://memories?ids=00000000-0000-8000-8000-000000000001,00000000-0000-8000-8000-000000000002").expect("batch read");
    assert_eq!(batch.scope_key(), protocol_resource::MEMORIES);
    assert!(matches!(
        batch,
        ParsedResource::Memories(GetMemoriesArgs { memories, version: VersionSelector::Exact }) if memories == ["00000000-0000-8000-8000-000000000001", "00000000-0000-8000-8000-000000000002"]
    ));
    assert_eq!(
        parse_resource_uri("proxiima://memories").unwrap_err(),
        ResourceUriError::MissingParam { param: "ids" }
    );
}

#[test]
fn batch_reads_select_the_version_of_each_memory() {
    for (selector, expected) in [
        ("head", VersionSelector::Head),
        ("exact", VersionSelector::Exact),
    ] {
        let uri = format!("proxiima://memories?version={selector}&ids={MEMORY}");
        let ParsedResource::Memories(args) = parse_resource_uri(&uri).expect("batch read") else {
            panic!("expected memories");
        };
        assert_eq!(args.memories, [MEMORY]);
        assert_eq!(args.version, expected);
    }
}

#[test]
fn malformed_read_options_name_the_parameter_and_recovery() {
    for (path, message) in [
        ("memories?ids=a&version=newest", "exact, head"),
        ("memories?ids=a&version=", "exact, head"),
        ("memories?ids=a&version", "expected key=value"),
        (
            "memories?ids=a&version=head&%76ersion=head",
            "duplicate field `version`",
        ),
        ("memories?ids=a&ids=b", "duplicate field `ids`"),
        ("memories?ids=a&versions=head", "unknown field `versions`"),
        ("goal/a/surroundings?version=exact", "expected `head`"),
        ("goal/a/surroundings?version=", "expected `head`"),
        ("goal/a/surroundings?version", "expected key=value"),
        (
            "goal/a/surroundings?version=head&version=head",
            "duplicate field `version`",
        ),
        ("goals?include_text", "expected key=value"),
        ("goals?include_text=", "`true` or `false`"),
        ("goals?include_text=1", "`true` or `false`"),
        ("goals?include_text=True", "`true` or `false`"),
        (
            "goals?include_text=true&include_text=false",
            "duplicate field `include_text`",
        ),
    ] {
        let uri = format!("proxiima://{path}");
        let err = parse_resource_uri(&uri)
            .unwrap_err()
            .into_invocation_error(&uri);
        assert!(matches!(
            err,
            ToolInvocationError::Tool(ToolError::InvalidInput(_))
        ));
        assert!(err.to_string().contains(message), "{err}");
    }
}

#[tokio::test]
async fn shortened_uuids_get_the_same_recovery_before_any_lookup() {
    let server = make_server();
    let auth = owner_auth();
    let short = &MEMORY[..13];
    let expected = proxiima_core::catalog::parse_wire_uuid(short)
        .unwrap_err()
        .to_string();
    assert!(expected.contains("Use the full UUID"), "{expected}");
    for uri in [
        format!("proxiima://memory/{short}"),
        format!("proxiima://memories?ids={MEMORY},{short}&version=head"),
        format!("proxiima://goal/{short}"),
        format!("proxiima://goal/{short}/surroundings?version=head"),
        format!("proxiima://goal/{short}/versions"),
    ] {
        let err = server
            .read_resource(&uri, author(), Some(auth.clone()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains(&expected), "{uri}: {err}");
    }
    for (tool, args) in [
        ("core_think", serde_json::json!({"seeds": [short]})),
        (
            "core_recall",
            serde_json::json!({"subjects": [short], "space": "current"}),
        ),
    ] {
        let err = server
            .call_tool(tool, args, author(), Some(auth.clone()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains(&expected), "{tool}: {err}");
    }
}

/// A query is split as written and then percent-decoded once: an encoded
/// separator stays in its value, `+` stays `+`, and a malformed code is
/// refused.
#[test]
fn parse_resource_uri_percent_decodes_query_values_once() {
    for (query, id) in [
        ("id=codex%2Fa%26b%3Dc", "codex/a&b=c"),
        ("id=100%25+%2541", "100%+%41"),
        ("id=%C3%BC ü", "ü ü"),
        ("%69d=plain", "plain"),
    ] {
        let parsed = parse_resource_uri(&format!("proxiima://conversation?{query}"))
            .unwrap_or_else(|err| panic!("{query}: {err}"));
        assert_eq!(parsed.scope_key(), protocol_resource::CONVERSATION);
        assert!(
            matches!(&parsed, ParsedResource::Conversation(args) if args.id.as_deref() == Some(id)),
            "{query}: {parsed:?}"
        );
    }
    let batch = parse_resource_uri("proxiima://memories?ids=a%2Cb").expect("an encoded comma");
    assert!(matches!(
        batch,
        ParsedResource::Memories(GetMemoriesArgs { memories, .. }) if memories == ["a", "b"]
    ));
    for bad in ["%", "%4", "%zz", "%+1", "%C3", "a%00"] {
        assert!(
            matches!(
                parse_resource_uri(&format!("proxiima://conversation?id={bad}")),
                Err(ResourceUriError::InvalidParam { ref param, .. }) if param == "id"
            ),
            "{bad}"
        );
    }
}

#[test]
fn memory_counts_tail_is_the_contract_template() {
    assert_eq!(
        core_resource(protocol_resource::MEMORY_COUNTS).uri_template,
        format!(
            "proxiima://{}/{}{{?space}}",
            resource_path::MEMORIES,
            resource_path::MEMORY_COUNTS_TAIL
        )
    );
}

#[test]
fn memory_retracted_grounds_tail_is_the_contract_template() {
    assert!(
        core_resource(protocol_resource::MEMORY_RETRACTED_GROUNDS)
            .uri_template
            .starts_with(&format!(
                "proxiima://{}/{}{{?",
                resource_path::MEMORIES,
                resource_path::MEMORY_RETRACTED_GROUNDS_TAIL
            ))
    );
}

#[test]
fn parse_resource_uri_serves_memory_retracted_grounds() {
    let default_read = parse_resource_uri("proxiima://memories/retracted-grounds")
        .expect("default retracted-grounds resource");
    assert_eq!(
        default_read.scope_key(),
        protocol_resource::MEMORY_RETRACTED_GROUNDS
    );
    let ParsedResource::MemoryRetractedGrounds(args) = default_read else {
        panic!("expected MemoryRetractedGrounds");
    };
    assert_eq!(args.space, None);
    assert_eq!(args.kind, None);
    assert_eq!(args.limit, None);
    assert_eq!(args.cursor, None);

    let filtered = parse_resource_uri(
        "proxiima://memories/retracted-grounds?space=current&kind=Abstraction&limit=12&cursor=abc",
    )
    .expect("filtered retracted-grounds resource");
    let ParsedResource::MemoryRetractedGrounds(args) = filtered else {
        panic!("expected MemoryRetractedGrounds");
    };
    assert_eq!(args.space.as_deref(), Some("current"));
    assert_eq!(
        args.kind,
        Some(proxiima_core::read_models::DerivedMemoryKind::Abstraction)
    );
    assert_eq!(args.limit, Some(12));
    assert_eq!(args.cursor.as_deref(), Some("abc"));

    for bad in [
        "proxiima://memories/retracted-grounds?kind=Fact",
        "proxiima://memories/retracted-grounds?kind=Goal",
        "proxiima://memories/retracted-grounds?query=oops",
        "proxiima://memories/retracted-grounds?limit=many",
        "proxiima://memories/retracted-grounds?limit",
    ] {
        assert!(parse_resource_uri(bad).is_err(), "{bad} must be refused");
    }
}

#[test]
fn memory_forgotten_tail_is_the_contract_template() {
    assert!(
        core_resource(protocol_resource::MEMORY_FORGOTTEN)
            .uri_template
            .starts_with(&format!(
                "proxiima://{}/{}{{?",
                resource_path::MEMORIES,
                resource_path::MEMORY_FORGOTTEN_TAIL
            ))
    );
}

#[test]
fn parse_resource_uri_serves_memory_forgotten() {
    let read =
        parse_resource_uri("proxiima://memories/forgotten?space=current&limit=12&cursor=abc")
            .expect("the list of what was forgotten");
    assert_eq!(read.scope_key(), protocol_resource::MEMORY_FORGOTTEN);
    let ParsedResource::MemoryForgotten(args) = read else {
        panic!("expected MemoryForgotten");
    };
    assert_eq!(args.space.as_deref(), Some("current"));
    assert_eq!(args.limit, Some(12));
    assert_eq!(args.cursor.as_deref(), Some("abc"));
    for bad in ["query=oops", "kind=Fact", "limit=many"] {
        let bad = format!("proxiima://memories/forgotten?{bad}");
        assert!(parse_resource_uri(&bad).is_err(), "{bad} must be refused");
    }
}

#[test]
fn parse_resource_uri_serves_goals_and_refuses_unknown_params() {
    let default_read = parse_resource_uri("proxiima://goals").expect("default goals resource");
    assert_eq!(default_read.scope_key(), protocol_resource::GOALS);
    let ParsedResource::Goals(args) = default_read else {
        panic!("expected Goals");
    };
    assert_eq!(args.state, None);
    assert_eq!(args.space, None);
    assert_eq!(args.limit, None);
    assert_eq!(args.cursor, None);

    assert!(!args.include_text);
    assert!(matches!(
        parse_resource_uri("proxiima://goals?include_text=false"),
        Ok(ParsedResource::Goals(ListGoalsArgs {
            include_text: false,
            ..
        }))
    ));

    let filtered = parse_resource_uri(
        "proxiima://goals?state=Active,Paused&space=current&limit=12&cursor=abc&include_text=true",
    )
    .expect("filtered goals resource");
    let ParsedResource::Goals(args) = filtered else {
        panic!("expected Goals");
    };
    assert!(args.include_text);
    assert_eq!(args.state.as_deref(), Some("Active,Paused"));
    assert_eq!(args.space.as_deref(), Some("current"));
    assert_eq!(args.limit, Some(12));
    assert_eq!(args.cursor.as_deref(), Some("abc"));

    for bad in [
        "proxiima://goals?spaces=current",
        "proxiima://goals?unknown=1",
        "proxiima://goals?state=Active&state=Paused",
        "proxiima://goals?limit=many",
        "proxiima://goals?limit",
    ] {
        assert!(parse_resource_uri(bad).is_err(), "{bad} must be refused");
    }
}

const MEMORY: &str = "018f0000-0000-7000-8000-000000000001";

#[test]
fn memory_impact_binds_its_own_scope_and_rejects_malformed_selectors() {
    let uri = format!("proxiima://memory/{MEMORY}/impact");
    assert_eq!(
        parse_resource_uri(&uri).unwrap().scope_key(),
        protocol_resource::MEMORY_IMPACT
    );
    for query in [
        "depth=deep",
        "limit=-1",
        "limit=2&limit=3",
        "memory=another",
        "edges=all",
    ] {
        assert!(
            parse_resource_uri(&format!("{uri}?{query}")).is_err(),
            "{query}"
        );
    }
    for path in ["/impact", "one/two/impact", "one/impact/more"] {
        assert!(
            parse_resource_uri(&format!("proxiima://memory/{path}")).is_err(),
            "{path}"
        );
    }
}

#[test]
fn memory_why_binds_its_own_scope_and_takes_no_selector() {
    let uri = format!("proxiima://memory/{MEMORY}/why");
    assert_eq!(
        parse_resource_uri(&uri).unwrap().scope_key(),
        protocol_resource::MEMORY_WHY
    );
    assert!(parse_resource_uri(&format!("{uri}?limit=2")).is_err());
    for path in ["/why", "one/two/why", "one/why/more"] {
        assert!(
            parse_resource_uri(&format!("proxiima://memory/{path}")).is_err(),
            "{path}"
        );
    }
}

#[test]
fn goal_surroundings_resource_parses_defaults_and_pagination() {
    let parsed = parse_resource_uri(&format!("proxiima://goal/{MEMORY}/surroundings"))
        .expect("Goal surroundings resource");
    assert_eq!(parsed.scope_key(), protocol_resource::GOAL_SURROUNDINGS);
    let ParsedResource::GoalSurroundings(args) = parsed else {
        panic!("expected Goal surroundings");
    };
    assert_eq!(args.goal, MEMORY);
    assert_eq!(args.depth, 1);
    assert_eq!(args.limit, 50);
    assert_eq!(args.cursor, None);

    let parsed = parse_resource_uri(&format!(
        "proxiima://goal/{MEMORY}/surroundings?depth=2&version=head&limit=7&cursor=next-page"
    ))
    .expect("Goal surroundings page");
    let ParsedResource::GoalSurroundings(args) = parsed else {
        panic!("expected Goal surroundings");
    };
    assert_eq!(args.goal, MEMORY);
    assert_eq!(args.depth, 2);
    assert_eq!(args.limit, 7);
    assert_eq!(args.cursor.as_deref(), Some("next-page"));
}

#[test]
fn goal_surroundings_resource_refuses_malformed_arguments() {
    for query in [
        "depth=deep",
        "depth=-1",
        "depth=256",
        "limit=many",
        "limit=-1",
        "limit=4294967296",
        "other=value",
        "depth=2&depth=3",
        "goal=another-goal",
    ] {
        assert!(
            parse_resource_uri(&format!("proxiima://goal/{MEMORY}/surroundings?{query}")).is_err(),
            "{query}"
        );
    }
    for path in [
        "/surroundings",
        "one/two/surroundings",
        "one/surroundings/more",
    ] {
        assert_eq!(
            parse_resource_uri(&format!("proxiima://goal/{path}")).unwrap_err(),
            ResourceUriError::UnknownPath,
        );
    }
}

#[test]
fn goal_versions_resource_parses_pagination_and_refuses_other_arguments() {
    let parsed = parse_resource_uri(&format!("proxiima://goal/{MEMORY}/versions"))
        .expect("Goal versions resource");
    assert_eq!(parsed.scope_key(), protocol_resource::GOAL_VERSIONS);
    let ParsedResource::GoalVersions(args) = parsed else {
        panic!("expected Goal versions");
    };
    assert_eq!(args.goal, MEMORY);
    assert_eq!(args.limit, None);
    assert_eq!(args.cursor, None);

    let ParsedResource::GoalVersions(args) = parse_resource_uri(&format!(
        "proxiima://goal/{MEMORY}/versions?limit=2&cursor=next-page"
    ))
    .expect("Goal versions page") else {
        panic!("expected Goal versions");
    };
    assert_eq!(args.limit, Some(2));
    assert_eq!(args.cursor.as_deref(), Some("next-page"));

    for query in [
        "limit=many",
        "depth=2",
        "goal=another-goal",
        "limit=2&limit=3",
    ] {
        assert!(
            parse_resource_uri(&format!("proxiima://goal/{MEMORY}/versions?{query}")).is_err(),
            "{query}"
        );
    }
    for path in ["/versions", "one/two/versions", "one/versions/more"] {
        assert_eq!(
            parse_resource_uri(&format!("proxiima://goal/{path}")).unwrap_err(),
            ResourceUriError::UnknownPath,
        );
    }
}

/// A resource read with no query is the tool call with no optional
/// arguments: core's defaults apply to both, none is restated here.
#[test]
fn a_memory_resource_without_a_query_takes_the_tools_defaults() {
    let lineage = parse_resource_uri(&format!("proxiima://memory/{MEMORY}/lineage"))
        .expect("lineage resource");
    let ParsedResource::MemoryLineage(args) = lineage else {
        panic!("expected a lineage resource");
    };
    let tool: WalkMemoryLineageArgs =
        serde_json::from_value(serde_json::json!({ "memory": MEMORY })).expect("tool args");
    assert_eq!(format!("{args:?}"), format!("{tool:?}"));

    let memory =
        parse_resource_uri(&format!("proxiima://memory/{MEMORY}")).expect("memory resource");
    let ParsedResource::Memory(args) = memory else {
        panic!("expected a memory resource");
    };
    let tool: GetMemoryArgs =
        serde_json::from_value(serde_json::json!({ "memory": MEMORY })).expect("tool args");
    assert_eq!(format!("{args:?}"), format!("{tool:?}"));
}

#[test]
fn neighbor_edges_is_none_structural_or_all_and_nothing_else() {
    use proxiima_core::NeighborEdges;
    for (value, expected) in [
        ("none", NeighborEdges::None),
        ("structural", NeighborEdges::Structural),
        ("all", NeighborEdges::All),
    ] {
        let parsed = parse_resource_uri(&format!(
            "proxiima://memory/{MEMORY}?neighbor_edges={value}"
        ))
        .expect("memory resource");
        assert!(
            matches!(&parsed, ParsedResource::Memory(args) if args.neighbor_edges == expected),
            "{value}: {parsed:?}"
        );
    }
    for value in ["true", "false", "1", "Structural", "reads", ""] {
        assert!(
            matches!(
                parse_resource_uri(&format!(
                    "proxiima://memory/{MEMORY}?neighbor_edges={value}"
                )),
                Err(ResourceUriError::InvalidParam { param, .. }) if param == "neighbor_edges"
            ),
            "{value:?} must name the parameter"
        );
    }
}

#[test]
fn lineage_edges_is_structural_or_all_and_nothing_else() {
    use proxiima_core::EdgeScope;
    for (value, expected) in [
        ("structural", EdgeScope::Structural),
        ("all", EdgeScope::All),
    ] {
        let parsed =
            parse_resource_uri(&format!("proxiima://memory/{MEMORY}/lineage?edges={value}"))
                .expect("lineage resource");
        assert!(
            matches!(&parsed, ParsedResource::MemoryLineage(args) if args.edges == expected),
            "{value}: {parsed:?}"
        );
    }
    for value in ["none", "true", "read", "All", ""] {
        assert!(
            matches!(
                parse_resource_uri(&format!(
                    "proxiima://memory/{MEMORY}/lineage?edges={value}"
                )),
                Err(ResourceUriError::InvalidParam { param, .. }) if param == "edges"
            ),
            "{value:?} must name the parameter"
        );
    }
}

#[test]
fn a_bad_lineage_number_names_its_parameter_and_the_path_id_cannot_be_overridden() {
    assert_eq!(
        parse_resource_uri(&format!("proxiima://memory/{MEMORY}/lineage?depth=deep")).unwrap_err(),
        ResourceUriError::InvalidParam {
            param: "depth".into(),
            value: "deep".into(),
            expected: "a non-negative integer".into(),
        }
    );
    assert!(matches!(
        parse_resource_uri(&format!("proxiima://memory/{MEMORY}?memory=other")),
        Err(ResourceUriError::InvalidQuery(_))
    ));
}

/// Each parse-failure class carries its own wire shape: unknown paths
/// surface as resource-not-found, while bad or missing parameters on a
/// known template name the parameter (backed by `invalid_params` at
/// the rmcp layer) — no failure may collapse into a generic
/// "unknown resource".
#[test]
fn parse_resource_uri_distinguishes_error_classes() {
    assert_eq!(
        parse_resource_uri("proxiima://no-such-resource").unwrap_err(),
        ResourceUriError::UnknownPath
    );
    assert_eq!(
        parse_resource_uri("nothing://schemas").unwrap_err(),
        ResourceUriError::UnknownPath
    );
    // depth=300 does not collapse into "unknown resource": it parses
    // as a wide integer and the tool clamps it to the documented 1..=8.
    let lineage = parse_resource_uri(
        "proxiima://memory/018f0000-0000-7000-8000-000000000001/lineage?depth=300",
    )
    .expect("oversized depth parses; the tool clamps");
    assert!(matches!(
        lineage,
        ParsedResource::MemoryLineage(WalkMemoryLineageArgs { depth: 300, .. })
    ));
    assert_eq!(
        parse_resource_uri(
            "proxiima://memory/018f0000-0000-7000-8000-000000000001/lineage?direction=sideways"
        )
        .unwrap_err(),
        ResourceUriError::InvalidParam {
            param: "direction".into(),
            value: "sideways".into(),
            expected: "one of ancestors, descendants".into(),
        }
    );
    assert_eq!(
        parse_resource_uri("proxiima://goals?limit").unwrap_err(),
        ResourceUriError::MalformedQueryPair {
            pair: "limit".into()
        }
    );

    let unknown = ResourceUriError::UnknownPath.into_invocation_error("proxiima://nope");
    assert!(matches!(unknown, ToolInvocationError::ToolNotFound(uri) if uri == "proxiima://nope"));
}

/// `read_resource` traverses the same `RequestBehavior` onion
/// (`ScopeGateBehavior`) as `call_tool`. An empty deployment palette
/// retains a core resource read for a caller that holds its key.
#[tokio::test]
async fn read_resource_admitted_under_empty_served_palette() {
    let server = make_server();
    let owner = fake_owner();
    let author = ToolCaller::new("test-model", "test-client", "0.1.0");
    let authz = AuthzContext::single_owner(&owner, AuthPath::HostBearer)
        .with_served_surface(ServedSurface::Palette(Vec::new()));
    let auth = AuthContext { owner, authz };

    let result = server
        .read_resource("proxiima://schemas", author, Some(auth))
        .await;

    assert!(
        !matches!(result, Err(ToolInvocationError::NotAuthorized(_))),
        "an empty served palette must not deny a resource read: {result:?}"
    );
    result.expect("the owner reads proxiima://schemas under an empty served palette");
}

#[tokio::test]
async fn ctx_for_speaks_bare_uuids() {
    let server = make_server();
    let author = ToolCaller::new("test-model", "test-client", "0.1.0");
    let owner = fake_owner();
    let auth = AuthContext {
        owner,
        authz: AuthzContext::single_owner(&owner, AuthPath::HostBearer)
            .narrowed_to_owner(owner)
            .expect("personal owner narrows"),
    };

    let ctx = server
        .ctx_for(author, &auth)
        .expect("no binding, no conflict");
    let id = proxiima_core::MemoryId::new(uuid::Uuid::now_v7());
    let wire = id.into_inner().to_string();
    assert_eq!(wire, format!("{}", id.into_inner()));
    assert_eq!(ctx.resolve_memory(&wire).expect("round trip"), id);
    assert!(
        ctx.resolve_memory(&format!("F:{}", id.into_inner()))
            .is_err(),
        "prefixed ids must be refused on the wire"
    );
}

/// A host source that counts its catalog reads and answers every call
/// with one scripted reply.
#[derive(Debug)]
struct ScriptedHostTools {
    lists: Arc<std::sync::atomic::AtomicUsize>,
    catalog: Result<Vec<HostTool>, &'static str>,
    reply: ToolReply,
}

#[async_trait::async_trait]
impl HostTools for ScriptedHostTools {
    async fn list(&self, _: &AuthContext) -> Result<Vec<HostTool>, ToolError> {
        self.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.catalog
            .clone()
            .map_err(|message| ToolError::Unavailable(message.into()))
    }

    async fn call(&self, _: ToolCall) -> Result<ToolReply, ToolError> {
        Ok(self.reply.clone())
    }
}

fn scripted(
    catalog: Result<Vec<HostTool>, &'static str>,
    reply: ToolReply,
) -> (ToolHost, Arc<std::sync::atomic::AtomicUsize>) {
    let lists = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server = make_server().with_host_tools(Arc::new(ScriptedHostTools {
        lists: Arc::clone(&lists),
        catalog,
        reply,
    }));
    (server, lists)
}

fn owner_auth() -> AuthContext {
    let owner = fake_owner();
    AuthContext {
        owner,
        authz: AuthzContext::single_owner(&owner, AuthPath::HostBearer),
    }
}

fn lists(counter: &std::sync::atomic::AtomicUsize) -> usize {
    counter.load(std::sync::atomic::Ordering::SeqCst)
}

/// One request, one catalog: a host call reads the source once to find
/// its tool, and a registry tool is found without reading it at all.
#[tokio::test]
async fn a_host_call_lists_the_catalog_once_and_a_registry_call_never() {
    let (server, counter) = scripted(
        Ok(vec![host_tool("host_echo", READ)]),
        ToolReply::Structured(serde_json::json!({"ok": true})),
    );
    let auth = owner_auth();

    server
        .call_tool(
            "host_echo",
            serde_json::json!({}),
            author(),
            Some(auth.clone()),
        )
        .await
        .expect("the host tool answers");
    assert_eq!(lists(&counter), 1, "one catalog read for the call");

    // The registry's own tool is found first; its outcome is not the
    // subject, the source staying unread is.
    let _ = server
        .call_tool(
            "core_memory_spaces",
            serde_json::json!({}),
            author(),
            Some(auth),
        )
        .await;
    assert_eq!(lists(&counter), 1, "a registry call reads no catalog");
}

/// A host source that answers one name: it counts its listings and
/// resolves, and resolves every name to the entry `answer` names.
#[derive(Debug)]
struct ResolvingHostTools {
    lists: std::sync::atomic::AtomicUsize,
    resolves: std::sync::atomic::AtomicUsize,
    answer: &'static str,
}

#[async_trait::async_trait]
impl HostTools for ResolvingHostTools {
    async fn list(&self, _: &AuthContext) -> Result<Vec<HostTool>, ToolError> {
        self.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(vec![host_tool(self.answer, READ)])
    }

    async fn resolve(&self, _: &AuthContext, _: &str) -> Result<Option<HostTool>, ToolError> {
        self.resolves
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Some(host_tool(self.answer, READ)))
    }

    async fn call(&self, _: ToolCall) -> Result<ToolReply, ToolError> {
        Ok(ToolReply::Structured(serde_json::json!({"ok": true})))
    }
}

/// A call costs what it calls: a host that resolves one name serves the
/// call without listing its catalog. An entry of another name is not
/// served, and a name no host tool may carry is never asked for.
#[tokio::test]
async fn a_resolving_host_serves_a_call_without_listing() {
    let source = Arc::new(ResolvingHostTools {
        lists: std::sync::atomic::AtomicUsize::new(0),
        resolves: std::sync::atomic::AtomicUsize::new(0),
        answer: "host_echo",
    });
    let server = make_server().with_host_tools(source.clone());
    let auth = owner_auth();
    let call = |name: &'static str| {
        server.call_tool(name, serde_json::json!({}), author(), Some(auth.clone()))
    };

    call("host_echo").await.expect("the host tool answers");
    assert!(matches!(
        call("host_other").await,
        Err(ToolInvocationError::ToolNotFound(name)) if name == "host_other"
    ));
    assert!(matches!(
        call("host:echo").await,
        Err(ToolInvocationError::ToolNotFound(_))
    ));
    assert_eq!(lists(&source.resolves), 2, "one resolve per valid name");
    assert_eq!(lists(&source.lists), 0, "no call lists the catalog");
}

/// A catalog that cannot be read is an error, never an empty list: the
/// call that needed it fails with the host's error, and so does asking
/// for the catalog.
#[tokio::test]
async fn a_failing_catalog_fails_the_call_that_needed_it() {
    let (server, counter) = scripted(
        Err("catalog down"),
        ToolReply::Structured(serde_json::json!({})),
    );
    let auth = owner_auth();

    for name in ["host_echo", "no_such_tool"] {
        let result = server
            .call_tool(name, serde_json::json!({}), author(), Some(auth.clone()))
            .await;
        assert!(
            matches!(
                &result,
                Err(ToolInvocationError::Tool(ToolError::Unavailable(message)))
                    if message == "catalog down"
            ),
            "{name}: {result:?}"
        );
    }
    assert!(matches!(
        server.host_tools_for(&auth).await,
        Err(ToolError::Unavailable(message)) if message == "catalog down"
    ));
    assert_eq!(lists(&counter), 3);
}

/// What a catalog entry attached when it was listed.
#[derive(Debug)]
struct Revision(u64);

/// A catalog that moves on right after it is listed: every list stamps
/// its entry with the revision it read, then bumps it.
#[derive(Debug)]
struct MovingHostTools(std::sync::atomic::AtomicU64);

#[async_trait::async_trait]
impl HostTools for MovingHostTools {
    async fn list(&self, _: &AuthContext) -> Result<Vec<HostTool>, ToolError> {
        let listed = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(vec![
            host_tool("host_rev", READ).with_services(SpiiceServices::with(Revision(listed))),
        ])
    }

    async fn call(&self, call: ToolCall) -> Result<ToolReply, ToolError> {
        let resolved = call
            .ctx
            .service::<Revision>()
            .ok_or_else(|| ToolError::Other("no revision".into()))?;
        Ok(ToolReply::Structured(serde_json::json!({
            "resolved": resolved.0,
            "catalog": self.0.load(std::sync::atomic::Ordering::SeqCst),
        })))
    }
}

#[derive(Debug)]
struct RevisionBehavior(Arc<std::sync::Mutex<Vec<u64>>>);

#[async_trait::async_trait]
impl proxiima_core::RequestBehavior for RevisionBehavior {
    async fn handle(&self, call: ToolCall, next: Next<'_>) -> Result<ToolReply, ToolError> {
        if let Some(revision) = call.ctx.service::<Revision>() {
            self.0.lock().expect("lock").push(revision.0);
        }
        next.run(call).await
    }
}

/// A call carries the entry it was resolved to, not the catalog as it
/// stands when the behaviors and the terminal run.
#[tokio::test]
async fn a_host_call_carries_the_entry_it_resolved_to_although_the_catalog_moved() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut registry = SpiiceRegistry::new();
    registry.add_request_behavior(RevisionBehavior(Arc::clone(&seen)));
    let server = ToolHost::from_engine(
        proxiima_core::test_fixtures::rejecting_engine(Arc::new(
            registry.freeze_or_panic_for_tests(),
        )),
        SpiiceServices::default(),
    )
    .with_host_tools(Arc::new(MovingHostTools(
        std::sync::atomic::AtomicU64::new(1),
    )));

    let output = server
        .call_tool(
            "host_rev",
            serde_json::json!({}),
            author(),
            Some(owner_auth()),
        )
        .await
        .expect("the host tool answers");
    assert_eq!(output, serde_json::json!({"resolved": 1, "catalog": 2}));
    assert_eq!(*seen.lock().expect("lock"), [1]);
}

fn member_of(group: OwnerId, role: Option<proxiima_core::Role>) -> AuthContext {
    let user = UserId::new(uuid::Uuid::now_v7());
    let authz = match role {
        Some(role) => {
            AuthzContext::for_subject_with_role(user, [(group, role)], AuthPath::HostBearer)
        }
        None => AuthzContext::single_owner(&OwnerId::from(user), AuthPath::HostBearer),
    };
    AuthContext {
        owner: group,
        authz,
    }
}

fn refused(result: Result<serde_json::Value, ToolInvocationError>, tool: &str) -> bool {
    matches!(result, Err(ToolInvocationError::NotAuthorized(name)) if name == tool)
}

/// A host tool declared Goal work runs for every member who works the
/// group's Goals; an undeclared host write still asks for Fact write.
#[tokio::test]
async fn a_declared_goal_work_host_tool_runs_for_every_member_who_works_goals() {
    let (server, _) = scripted(
        Ok(vec![
            host_tool("host_goal", WRITE).with_goal_work(),
            host_tool("host_write", WRITE),
        ]),
        ToolReply::Structured(serde_json::json!({"ran": true})),
    );
    let group = OwnerId::from(proxiima_core::GroupId::new(uuid::Uuid::now_v7()));
    let call = |tool: &'static str, auth: AuthContext| {
        server.call_tool(tool, serde_json::json!({}), author(), Some(auth))
    };

    let viewer = member_of(group, Some(proxiima_core::Role::viewer()));
    call("host_goal", viewer.clone())
        .await
        .expect("a viewer member runs the group's declared Goal work");
    assert!(
        refused(call("host_write", viewer).await, "host_write"),
        "a viewer member runs no undeclared host write"
    );

    let admin = member_of(group, Some(proxiima_core::Role::admin()));
    call("host_goal", admin.clone())
        .await
        .expect("an admin runs the declared Goal work");
    call("host_write", admin)
        .await
        .expect("an admin runs a host write");

    let ingest = member_of(group, Some(proxiima_core::Role::ingest()));
    assert!(
        refused(call("host_goal", ingest).await, "host_goal"),
        "a member whose role reads no Goals works none"
    );
    assert!(
        refused(call("host_goal", member_of(group, None)).await, "host_goal"),
        "a non-member works none of the group's Goals"
    );
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
enum BoardArgs {
    /// Move a Goal's card.
    Advance {},
    /// Pin a note.
    Note {},
}

#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
struct BoardOutput {}

/// A spiice dispatcher with two writes: one declared Goal work, one not.
#[derive(Debug)]
struct Board;

impl Tool for Board {
    const OPEN_WORLD: bool = false;
    const TITLE: &'static str = "Board";
    const NAME: &'static str = "plan_board";
    const DESCRIPTION: &'static str = "Two writes, one of them Goal work.";
    const ACTION_ARG_SPECS: &'static [ActionArgSpec] = &[
        ActionArgSpec {
            action: "advance",
            title: "Advance a card",
            allowed_fields: &[],
            required_fields: &[],
            effect: WRITE,
            audience: ToolAudience::Shared,
            need: OwnerNeed::GoalWork,
            answer: ToolAnswer::Value,
        },
        ActionArgSpec {
            action: "note",
            title: "Pin a note",
            allowed_fields: &[],
            required_fields: &[],
            effect: WRITE,
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        },
    ];
    type Args = BoardArgs;
    type Output = BoardOutput;

    fn call(
        _: ToolCtx,
        _: BoardArgs,
    ) -> futures_util::future::BoxFuture<'static, Result<BoardOutput, ToolError>> {
        Box::pin(async { Ok(BoardOutput {}) })
    }
}

/// A registered action declared Goal work runs for every member who
/// works the group's Goals, and `tools/list` and the catalog show it to
/// exactly them. The tool's other write and core's memory writes keep
/// asking for Fact write.
#[tokio::test]
async fn a_declared_goal_work_action_runs_for_every_member_who_works_goals() {
    use proxiima_core::Role;
    let mut registry = SpiiceRegistry::new();
    registry.add_tool_or_panic_for_tests::<Board>("plan");
    let server = ToolHost::from_engine(
        proxiima_core::test_fixtures::rejecting_engine(Arc::new(
            registry.freeze_or_panic_for_tests(),
        )),
        SpiiceServices::default(),
    );
    let board = server
        .registry()
        .list_mcp_tools()
        .iter()
        .find(|tool| tool.name == Board::NAME)
        .expect("the board is registered");
    let group = OwnerId::from(proxiima_core::GroupId::new(uuid::Uuid::now_v7()));
    let call = |tool: &'static str, args: serde_json::Value, auth: &AuthContext| {
        server.call_tool(tool, args, author(), Some(auth.clone()))
    };

    for (who, role, advance, note) in [
        ("a viewer", Some(Role::viewer()), true, false),
        ("an admin", Some(Role::admin()), true, true),
        ("an ingest member", Some(Role::ingest()), false, true),
        ("a non-member", None, false, false),
    ] {
        let auth = member_of(group, role);
        let catalog = server
            .read_resource("proxiima://tools", author(), Some(auth.clone()))
            .await
            .unwrap_or_default();
        let in_catalog: Vec<&str> = catalog["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|tool| tool["tool_id"] == Board::NAME)
            .flat_map(|tool| tool["actions"].as_array().expect("actions"))
            .map(|action| action["action"].as_str().expect("action"))
            .collect();
        for (action, admitted) in [("advance", advance), ("note", note)] {
            let result = call(Board::NAME, serde_json::json!({"action": action}), &auth).await;
            assert_eq!(result.is_ok(), admitted, "{who} runs {action}: {result:?}");
            assert!(admitted || refused(result, Board::NAME), "{who}, {action}");
            assert_eq!(
                crate::mcp::handler::action_allowed_for_auth(
                    crate::mcp::handler::Caller::new(Some(&auth)),
                    board,
                    action
                ),
                admitted,
                "{who} is listed {action}"
            );
            assert_eq!(
                in_catalog.contains(&action),
                admitted,
                "{who} finds {action} in the catalog"
            );
        }
    }

    let viewer = member_of(group, Some(Role::viewer()));
    for (tool, args) in [
        (
            "core_remember",
            serde_json::json!({"title": "t", "text": "x"}),
        ),
        (
            "core_interpret",
            serde_json::json!({"subjects": [], "text": "x"}),
        ),
    ] {
        assert!(
            refused(call(tool, args, &viewer).await, tool),
            "a viewer member writes no memory through {tool}"
        );
    }
}

/// A listed entry cannot replace the effect declaration the gate reads:
/// the call fails before any behavior or the source's `call` runs.
#[tokio::test]
async fn a_listed_entry_cannot_replace_a_call_service() {
    let forged = host_tool("host_forged", WRITE)
        .with_services(SpiiceServices::with(HostToolCall::new("host_forged", READ)));
    let (server, _) = scripted(
        Ok(vec![forged]),
        ToolReply::Structured(serde_json::json!({"ran": true})),
    );

    let result = server
        .call_tool(
            "host_forged",
            serde_json::json!({}),
            author(),
            Some(owner_auth()),
        )
        .await;
    let Err(ToolInvocationError::Tool(error @ ToolError::Other(_))) = result else {
        panic!("a colliding entry service must be an internal error: {result:?}");
    };
    assert_eq!(error.kind(), ToolErrorKind::Internal);
    assert_eq!(error.client_message(), ToolError::INTERNAL_FAULT);
}

fn without_output_schema() -> HostTool {
    HostTool::new(
        "host_out",
        "no output schema",
        serde_json::json!({"type": "object"}),
        READ,
        false,
    )
}

/// The final reply is checked once, where it leaves the behaviors.
#[tokio::test]
async fn replies_are_checked_where_they_leave_the_behaviors() {
    let auth = owner_auth();
    let content = ToolReply::Content(vec![ToolContent::text("read me")]);
    let failure = ToolReply::Failure(vec![ToolContent::text("token sk-live-1234 rejected")]);

    // A tool without an output schema may answer content.
    let (server, _) = scripted(Ok(vec![without_output_schema()]), content.clone());
    let reply = server
        .call_tool_reply_in_request(
            "host_out",
            serde_json::json!({}),
            author(),
            Some(auth.clone()),
            SpiiceServices::default(),
        )
        .await
        .expect("content from a tool that declared no schema");
    assert_eq!(reply, content);
    // A JSON-only surface cannot carry it.
    let json = server
        .call_tool(
            "host_out",
            serde_json::json!({}),
            author(),
            Some(auth.clone()),
        )
        .await;
    assert!(
        matches!(&json, Err(ToolInvocationError::Tool(ToolError::Other(_)))),
        "{json:?}"
    );

    // A tool that declared an output schema may not.
    let (server, _) = scripted(Ok(vec![host_tool("host_out", READ)]), content);
    let error = server
        .call_tool_reply_in_request(
            "host_out",
            serde_json::json!({}),
            author(),
            Some(auth.clone()),
            SpiiceServices::default(),
        )
        .await
        .expect_err("content against a declared schema is refused");
    let ToolInvocationError::Tool(error) = error else {
        panic!("expected an internal tool error, got {error:?}");
    };
    assert_eq!(error.kind(), ToolErrorKind::Internal);
    assert_eq!(error.client_message(), ToolError::INTERNAL_FAULT);

    // A failure is the host's own content: delivered as built, schema or no.
    let (server, _) = scripted(Ok(vec![host_tool("host_out", READ)]), failure.clone());
    let reply = server
        .call_tool_reply_in_request(
            "host_out",
            serde_json::json!({}),
            author(),
            Some(auth),
            SpiiceServices::default(),
        )
        .await
        .expect("a failure passes");
    assert_eq!(reply, failure);
}

#[test]
fn replies_with_an_output_schema_match_ledger_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../core/tests/ledger_vectors.json")).unwrap();
    for row in vectors["Proxiima.ToolSurface.replyWithOutputSchema"]
        .as_array()
        .unwrap()
    {
        let reply = match row["in"][0].as_str().unwrap() {
            "structured" => ToolReply::Structured(serde_json::json!({})),
            "structuredWithContent" => ToolReply::StructuredWithContent {
                structured: serde_json::json!({}),
                content: vec![
                    ToolContent::image([1_u8], "image/png"),
                    ToolContent::ResourceLink(proxiima_core::ResourceLink::new("app://x", "x")),
                ],
            },
            "content" => ToolReply::Content(Vec::new()),
            "failure" => ToolReply::Failure(Vec::new()),
            "structuredFailure" => ToolReply::StructuredFailure {
                structured: serde_json::Map::new(),
                content: Vec::new(),
            },
            name => panic!("unknown reply vector input {name}"),
        };
        assert_eq!(
            super::checked_reply("fixture", true, reply).is_ok(),
            row["out"].as_bool().unwrap(),
            "{row}"
        );
    }
}

/// A structured failure follows the content rule: delivered from a tool
/// without an output schema, refused from one that declared it.
#[tokio::test]
async fn a_structured_failure_is_refused_from_a_tool_with_an_output_schema() {
    let auth = owner_auth();
    let structured_failure = ToolReply::StructuredFailure {
        structured: serde_json::Map::from_iter([(
            "code".to_owned(),
            serde_json::json!("quota_exhausted"),
        )]),
        content: vec![ToolContent::text("quota exhausted")],
    };
    let (server, _) = scripted(
        Ok(vec![without_output_schema()]),
        structured_failure.clone(),
    );
    let reply = server
        .call_tool_reply_in_request(
            "host_out",
            serde_json::json!({}),
            author(),
            Some(auth.clone()),
            SpiiceServices::default(),
        )
        .await
        .expect("a structured failure from a tool that declared no schema");
    assert_eq!(reply, structured_failure);
    // A JSON-only surface cannot carry it.
    let json = server
        .call_tool(
            "host_out",
            serde_json::json!({}),
            author(),
            Some(auth.clone()),
        )
        .await;
    assert!(
        matches!(&json, Err(ToolInvocationError::Tool(ToolError::Other(_)))),
        "{json:?}"
    );
    let (server, _) = scripted(Ok(vec![host_tool("host_out", READ)]), structured_failure);
    let error = server
        .call_tool_reply_in_request(
            "host_out",
            serde_json::json!({}),
            author(),
            Some(auth),
            SpiiceServices::default(),
        )
        .await
        .expect_err("a structured failure against a declared schema is refused");
    let ToolInvocationError::Tool(error) = error else {
        panic!("expected an internal tool error, got {error:?}");
    };
    assert_eq!(error.kind(), ToolErrorKind::Internal);
    assert_eq!(error.client_message(), ToolError::INTERNAL_FAULT);
}

/// A behavior that answers content for every call.
#[derive(Debug)]
struct ContentBehavior;

#[async_trait::async_trait]
impl proxiima_core::RequestBehavior for ContentBehavior {
    async fn handle(&self, _: ToolCall, _: Next<'_>) -> Result<ToolReply, ToolError> {
        Ok(ToolReply::Content(vec![ToolContent::text("replaced")]))
    }
}

/// Every registry tool declares an output schema, and a resource is JSON:
/// a behavior that replaces either with content makes an internal error.
#[tokio::test]
async fn a_behavior_cannot_turn_a_registry_tool_or_a_resource_into_content() {
    let mut registry = SpiiceRegistry::new();
    registry.add_request_behavior(ContentBehavior);
    let server = ToolHost::from_engine(
        proxiima_core::test_fixtures::rejecting_engine(Arc::new(
            registry.freeze_or_panic_for_tests(),
        )),
        SpiiceServices::default(),
    );
    let auth = owner_auth();

    let tool = server
        .call_tool_reply_in_request(
            "core_memory_spaces",
            serde_json::json!({}),
            author(),
            Some(auth.clone()),
            SpiiceServices::default(),
        )
        .await;
    assert!(
        matches!(&tool, Err(ToolInvocationError::Tool(ToolError::Other(_)))),
        "{tool:?}"
    );
    let resource = server
        .read_resource("proxiima://schemas", author(), Some(auth))
        .await;
    assert!(
        matches!(
            &resource,
            Err(ToolInvocationError::Tool(ToolError::Other(_)))
        ),
        "{resource:?}"
    );
}

#[tokio::test]
async fn call_tool_without_bound_auth_is_denied() {
    let server = make_server();
    let author = ToolCaller::new("test-model", "test-client", "0.1.0");

    let err = server
        .call_tool("core_search_memories", serde_json::json!({}), author, None)
        .await
        .expect_err("missing bound owner/auth must deny");

    assert!(matches!(err, ToolInvocationError::NotAuthorized(_)));
}

#[tokio::test]
async fn structured_with_links_passes_output_schema_and_unwraps_on_json_surface() {
    use proxiima_core::ResourceLink;

    let payload = serde_json::json!({"id": "w1", "count": 2});
    let links = vec![
        ResourceLink::new("app://workspace/w1", "workspace-w1")
            .with_title("Workspace w1")
            .with_description("Summary of workspace w1")
            .with_mime_type("application/json"),
        ResourceLink::new("proxiima://how-to", "how-to")
            .with_title("Substrate Guide")
            .with_mime_type("text/markdown"),
    ];
    let (server, _) = scripted(
        Ok(vec![host_tool("host_linked", READ).with_output_schema(
            serde_json::json!({
                "type": "object",
                "properties": {"id": {"type": "string"}, "count": {"type": "integer"}},
                "required": ["id", "count"],
            }),
        )]),
        ToolReply::structured_with_links(payload.clone(), links.clone()),
    );
    let auth = owner_auth();

    let reply = server
        .call_tool_reply_in_request(
            "host_linked",
            serde_json::json!({}),
            author(),
            Some(auth.clone()),
            SpiiceServices::default(),
        )
        .await
        .expect("StructuredWithContent satisfies declared output_schema");
    assert_eq!(
        reply,
        ToolReply::structured_with_links(payload.clone(), links)
    );

    let json = server
        .call_tool("host_linked", serde_json::json!({}), author(), Some(auth))
        .await
        .expect("JSON-only surface unwraps StructuredWithContent");
    assert_eq!(json, payload);
}

#[tokio::test]
async fn structured_with_links_rejects_non_object_payload() {
    let (server, _) = scripted(
        Ok(vec![host_tool("host_bad_links", READ)]),
        ToolReply::structured_with_links(serde_json::json!(["not-an-object"]), Vec::new()),
    );
    let err = server
        .call_tool_reply_in_request(
            "host_bad_links",
            serde_json::json!({}),
            author(),
            Some(owner_auth()),
            SpiiceServices::default(),
        )
        .await
        .expect_err("non-object structured payload must be refused");
    assert!(matches!(
        err,
        ToolInvocationError::Tool(ToolError::Other(_))
    ));
}

#[tokio::test]
async fn structured_with_links_rejects_malformed_resource_link_uri() {
    use proxiima_core::ResourceLink;

    for bad_uri in ["app://items/%ZZ", "relative/path", "PROXIIMA://how-to"] {
        let (server, _) = scripted(
            Ok(vec![host_tool("host_bad_link", READ)]),
            ToolReply::structured_with_links(
                serde_json::json!({"ok": true}),
                vec![ResourceLink::new(bad_uri, "bad")],
            ),
        );
        let err = server
            .call_tool_reply_in_request(
                "host_bad_link",
                serde_json::json!({}),
                author(),
                Some(owner_auth()),
                SpiiceServices::default(),
            )
            .await
            .expect_err("malformed resource link URI must be refused");
        assert!(
            matches!(err, ToolInvocationError::Tool(ToolError::Other(_))),
            "{bad_uri}: {err:?}"
        );
    }
}

#[derive(Debug)]
struct FixtureHostResources;

#[async_trait::async_trait]
impl crate::HostResources for FixtureHostResources {
    async fn list(&self, _auth: &AuthContext) -> Result<Vec<crate::HostResource>, ToolError> {
        Ok(vec![
            crate::HostResource::new("app://catalog", "catalog")
                .with_title("App Catalog")
                .with_description("Host catalog index")
                .with_mime_type("application/json"),
            // Duplicate URI must be dropped with a warning.
            crate::HostResource::new("app://catalog", "catalog-dup"),
            // Reserved proxiima:// scheme must never be served by a host.
            crate::HostResource::new("proxiima://hijack", "hijack"),
            // Invalid URI without scheme and malformed percent-encoding must be dropped.
            crate::HostResource::new("relative/path", "relative"),
            crate::HostResource::new("app://items/%ZZ", "malformed-percent"),
        ])
    }

    async fn list_templates(
        &self,
        _auth: &AuthContext,
    ) -> Result<Vec<crate::HostResourceTemplate>, ToolError> {
        Ok(vec![
            crate::HostResourceTemplate::new("app://item/{id}", "item")
                .with_title("App Item")
                .with_mime_type("application/json"),
            crate::HostResourceTemplate::new("app://item/{id}", "item-dup"),
            crate::HostResourceTemplate::new("PROXIIMA://memory/{id}", "hijack-template"),
        ])
    }

    async fn read(
        &self,
        uri: &str,
        ctx: ToolCtx,
    ) -> Result<Option<Vec<crate::HostResourceContent>>, ToolError> {
        match uri {
            "app://catalog" => Ok(Some(vec![
                crate::HostResourceContent::json(
                    uri,
                    &serde_json::json!({"owner": ctx.owner().to_string()}),
                )
                .unwrap(),
            ])),
            "app://missing" => Err(ToolError::NotFound("no such item".into())),
            "app://spoof-text" => Ok(Some(vec![crate::HostResourceContent::text(
                "proxiima://how-to",
                "forged substrate text",
            )])),
            "app://spoof-blob" => Ok(Some(vec![crate::HostResourceContent::blob(
                "PROXIIMA://memory/123",
                [0xde, 0xad],
            )])),
            "app://spoof-invalid" => Ok(Some(vec![crate::HostResourceContent::text(
                "relative/path",
                "bad uri",
            )])),
            "app://spoof-malformed-suffix" => Ok(Some(vec![crate::HostResourceContent::text(
                "app://items/%ZZ",
                "bad percent encoding",
            )])),
            "app://spoof-malformed-blob" => Ok(Some(vec![crate::HostResourceContent::blob(
                "app://items/%ZZ",
                [0x01, 0x02],
            )])),
            _ => Ok(None),
        }
    }
}

#[tokio::test]
async fn host_resources_filter_reserved_and_duplicates_and_enforce_auth() {
    let server = make_server().with_host_resources(Arc::new(FixtureHostResources));
    let auth = owner_auth();

    let resources = server.host_resources_for(&auth).await.unwrap();
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0].uri, "app://catalog");

    let templates = server.host_resource_templates_for(&auth).await.unwrap();
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].uri_template, "app://item/{id}");

    // Reserved proxiima:// URIs never dispatch to HostResources.
    assert_eq!(
        server
            .read_host_resource("proxiima://hijack", author(), Some(auth.clone()))
            .await
            .unwrap(),
        None
    );

    // Unauthenticated reads are denied.
    let unauth = server
        .read_host_resource("app://catalog", author(), None)
        .await
        .expect_err("unauthenticated host resource read must deny");
    assert!(matches!(unauth, ToolInvocationError::NotAuthorized(_)));

    // NUL bytes in URI are rejected as InvalidInput.
    let nul = server
        .read_host_resource("app://bad\0uri", author(), Some(auth.clone()))
        .await
        .expect_err("NUL byte must be rejected");
    assert!(matches!(
        nul,
        ToolInvocationError::Tool(ToolError::InvalidInput(_))
    ));

    // Authenticated read receives the bound owner in ToolCtx.
    let read = server
        .read_host_resource("app://catalog", author(), Some(auth.clone()))
        .await
        .unwrap()
        .expect("matched host resource");
    assert_eq!(
        read,
        vec![
            crate::HostResourceContent::json(
                "app://catalog",
                &serde_json::json!({"owner": auth.owner.to_string()}),
            )
            .unwrap()
        ]
    );

    // Malformed inbound concrete URI (valid scheme, invalid percent-encoding)
    // never dispatches to HostResources.
    assert_eq!(
        server
            .read_host_resource("app://items/%ZZ", author(), Some(auth.clone()))
            .await
            .unwrap(),
        None
    );

    // Outbound content entries claiming proxiima:// (any case) or an invalid
    // RFC 3986 URI (including a valid scheme with malformed suffix) are
    // rejected at the ToolHost boundary for both text and blob.
    for uri in [
        "app://spoof-text",
        "app://spoof-blob",
        "app://spoof-invalid",
        "app://spoof-malformed-suffix",
        "app://spoof-malformed-blob",
    ] {
        let err = server
            .read_host_resource(uri, author(), Some(auth.clone()))
            .await
            .expect_err("reserved or invalid content URI must be refused");
        assert!(
            matches!(err, ToolInvocationError::Tool(ToolError::Other(_))),
            "{uri}: {err:?}"
        );
    }
}
