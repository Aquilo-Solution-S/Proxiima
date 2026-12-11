use std::sync::Arc;

use futures::future::BoxFuture;

use super::{Next, RequestBehavior, ScopeGateBehavior, ToolCall};
use crate::catalog::{
    ArgvActionSpec, OwnerNeed, Replay, ToolAnswer, ToolAudience, ToolEffect, ToolErrorKind,
    ToolReply,
};
use crate::{AuthPath, AuthzContext, OwnerId, ScopeKey, SpiiceRegistry, ToolScope, UserId};
use crate::{Tool, ToolCtx, ToolError};

fn palette(ids: &[&str]) -> ToolScope {
    ToolScope::Palette(
        ids.iter()
            .map(|id| ScopeKey::parse(id).expect("a scope key"))
            .collect(),
    )
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct ArgvArgs {
    #[schemars(description = "command words followed by flags")]
    argv: Vec<String>,
    #[schemars(description = "space to use")]
    #[serde(rename = "space")]
    _space: Option<String>,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
struct ArgvOutput {
    action: &'static str,
    argv: Vec<String>,
}

/// An argv-keyed dispatcher with two commands sharing a first word, so
/// the gate's derivation has to pick by longest prefix.
///
/// Mixed on purpose, and in the shape the field exists for: the tool
/// is writable because one command writes, and the read command says
/// so itself; the sibling declares a write.
struct ArgvTool;

impl Tool for ArgvTool {
    const OPEN_WORLD: bool = false;
    const TITLE: &'static str = "Test tool";
    const NAME: &'static str = "proxiima-stub_cli";
    const DESCRIPTION: &'static str = "An argv-keyed fixture dispatcher.";
    const ARGV_ACTION_SPECS: &'static [ArgvActionSpec] = &[
        ArgvActionSpec {
            action: "approval",
            argv_prefix: &["approval"],
            effect: ToolEffect::ReadOnly,
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
            title: "Test action",
        },
        ArgvActionSpec {
            action: "approval-decide",
            argv_prefix: &["approval", "decide"],
            effect: ToolEffect::Additive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
            title: "Test action",
        },
        ArgvActionSpec {
            action: "plan",
            argv_prefix: &["plan"],
            effect: ToolEffect::Additive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::GoalWork,
            answer: ToolAnswer::Value,
            title: "Test action",
        },
    ];
    type Args = ArgvArgs;
    type Output = ArgvOutput;
    fn call(ctx: ToolCtx, args: Self::Args) -> BoxFuture<'static, Result<Self::Output, ToolError>> {
        Box::pin(async move {
            let spec = ctx.resolved_argv_action().expect("registered argv command");
            Ok(ArgvOutput {
                action: spec.action,
                argv: args.argv,
            })
        })
    }
}

/// A group viewer under `ToolScope::All`: may read, may not write, so
/// the owner-role half of the gate is the only thing that can deny.
fn argv_viewer_ctx() -> ToolCtx {
    let subject = UserId::new(uuid::Uuid::now_v7());
    let owner = OwnerId::from(crate::GroupId::new(uuid::Uuid::now_v7()));
    let authz = AuthzContext::for_subject_with_role(
        subject,
        [(owner, crate::access::Role::viewer())],
        AuthPath::HostBearer,
    )
    .with_tool_scope(ToolScope::All);
    argv_ctx_with_authz(owner, authz)
}

fn argv_ctx(tool_scope: ToolScope) -> ToolCtx {
    let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
    let authz =
        AuthzContext::single_owner(&owner, AuthPath::HostBearer).with_tool_scope(tool_scope);
    argv_ctx_with_authz(owner, authz)
}

fn argv_ctx_with_authz(owner: OwnerId, authz: AuthzContext) -> ToolCtx {
    let mut registry = SpiiceRegistry::new();
    registry.add_tool_or_panic_for_tests::<ArgvTool>("proxiima-stub");
    crate::test_fixtures::tool_ctx(owner, authz, Arc::new(registry.freeze_or_panic_for_tests()))
}

/// The gate judges the DERIVED key, so `tools/list` (which advertises
/// leaves from the same specs) and `tools/call` share one vocabulary: a
/// palette holding the leaf admits the call, and the same palette
/// without it denies the same argv.
#[test]
fn enforce_scope_gates_the_derived_argv_action() {
    let args = serde_json::json!({ "argv": ["approval", "decide", "--id", "7"] });

    // Positive control: the leaf in the palette admits the call.
    ScopeGateBehavior::enforce_scope(
        ArgvTool::NAME,
        &args,
        &argv_ctx(palette(&[&format!("{}:approval-decide", ArgvTool::NAME)])),
    )
    .expect("a palette holding the derived leaf admits the call");

    // A palette holding only the SIBLING command's leaf denies this
    // one — proof the gate derived `approval-decide` by longest prefix
    // rather than settling for the one-word match.
    let err = ScopeGateBehavior::enforce_scope(
        ArgvTool::NAME,
        &args,
        &argv_ctx(palette(&[&format!("{}:approval", ArgvTool::NAME)])),
    )
    .expect_err("the sibling leaf must not admit the longer command");
    assert!(
        matches!(err, ToolError::NotAuthorized(ref key)
            if key == &format!("{}:approval-decide", ArgvTool::NAME)),
        "got {err:?}",
    );
}

#[test]
fn title_lookup_matches_ledger_vectors() {
    let ctx = argv_ctx(ToolScope::All);
    let descriptor = ctx.registry().mcp_tool(ArgvTool::NAME).expect("registered");
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/ledger_vectors.json")).unwrap();
    for row in vectors["Proxiima.ToolSurface.titleKeyAdmitted"]
        .as_array()
        .unwrap()
    {
        let key = match row["in"][0].as_str().unwrap() {
            "ownTool" => ArgvTool::NAME.to_owned(),
            "declaredAction" => format!("{}:approval-decide", ArgvTool::NAME),
            "unknownAction" => format!("{}:unregistered", ArgvTool::NAME),
            "foreignTool" => "other_tool".to_owned(),
            "resource" => "resource:memory".to_owned(),
            other => panic!("unknown title vector input {other}"),
        };
        let key = ScopeKey::parse(&key).expect("valid key");
        assert_eq!(
            descriptor.title_of(&key).is_some(),
            row["out"].as_bool().unwrap(),
            "{row}"
        );
    }
    let key = ScopeKey::parse(&format!("{}:approval-decide", ArgvTool::NAME)).expect("a key");
    assert_eq!(descriptor.title_of(&key), Some("Test action"));
}

async fn through_registered_argv(
    behaviors: &[Arc<dyn RequestBehavior>],
) -> Result<ToolReply, ToolError> {
    let ctx = argv_ctx(ToolScope::All);
    let call = ctx
        .registry()
        .mcp_tool(ArgvTool::NAME)
        .expect("registered")
        .call;
    let next = Next::new(
        behaviors,
        Box::new(move |request| {
            Box::pin(async move {
                call(request.ctx, request.args)
                    .await
                    .map(ToolReply::Structured)
            })
        }),
    );
    ScopeGateBehavior.handle(
        ToolCall {
            name: ArgvTool::NAME.to_owned(),
            args: serde_json::json!({"argv": ["approval", "decide", "--id", "7"], "space": "current"}),
            ctx,
        },
        next,
    )
    .await
}

#[tokio::test]
async fn registered_argv_handler_receives_the_longest_prefix() {
    assert_eq!(
        through_registered_argv(&[]).await.unwrap(),
        ToolReply::Structured(
            serde_json::json!({ "action": "approval-decide", "argv": ["--id", "7"] })
        )
    );
}

#[derive(Debug)]
enum ChangeInput {
    Argv,
    Space,
    Owner,
    Context,
}

#[async_trait::async_trait]
impl RequestBehavior for ChangeInput {
    async fn handle(&self, mut call: ToolCall, next: Next<'_>) -> Result<ToolReply, ToolError> {
        match self {
            Self::Argv => call.args["argv"] = serde_json::json!(["approval"]),
            Self::Space => call.args["space"] = "self".into(),
            Self::Owner => {
                let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
                call.ctx = call.ctx.with_owner(owner);
            }
            Self::Context => {
                call.ctx = ToolCtx::new(
                    call.ctx.owner(),
                    call.ctx.authz().clone(),
                    crate::SpiiceServices::default(),
                    call.ctx.caller().clone(),
                    call.ctx.engine().clone(),
                );
            }
        }
        next.run(call).await
    }
}

#[tokio::test]
async fn registered_terminal_requires_the_admitted_input() {
    for change in [
        ChangeInput::Argv,
        ChangeInput::Space,
        ChangeInput::Owner,
        ChangeInput::Context,
    ] {
        let result = through_registered_argv(&[Arc::new(change)]).await;
        assert!(matches!(result, Err(ToolError::InputNotAdmitted)));
    }
}

/// The recorded key is the one the gate derived by longest prefix.
#[test]
fn the_gate_records_the_derived_argv_action() {
    let ctx = argv_ctx(ToolScope::All);
    ScopeGateBehavior::enforce_scope(
        ArgvTool::NAME,
        &serde_json::json!({ "argv": ["approval", "decide", "--id", "7"] }),
        &ctx,
    )
    .expect("admitted");
    assert_eq!(
        ctx.judged().map(|key| key.to_string()),
        Some(format!("{}:approval-decide", ArgvTool::NAME))
    );
}

#[test]
fn an_undisclosed_dispatcher_refuses_before_argv_diagnostics() {
    for args in [
        serde_json::json!({}),
        serde_json::json!({"argv": 7}),
        serde_json::json!({"argv": ["undeclared"]}),
    ] {
        for keys in [
            vec![],
            vec![ArgvTool::NAME],
            vec!["proxiima-stub_cli:undeclared"],
        ] {
            let result =
                ScopeGateBehavior::enforce_scope(ArgvTool::NAME, &args, &argv_ctx(palette(&keys)));
            assert!(
                matches!(result, Err(ToolError::NotAuthorized(_))),
                "{keys:?} {args}: {result:?}"
            );
        }
        let result = ScopeGateBehavior::enforce_scope(
            ArgvTool::NAME,
            &args,
            &argv_ctx(palette(&["proxiima-stub_cli:approval"])),
        );
        assert!(
            matches!(result, Err(ToolError::InvalidInput(_))),
            "admitted caller keeps useful diagnostics: {result:?}"
        );
    }
}

#[test]
fn argv_delegated_commands_require_registered_leaf_keys() {
    let ctx = argv_ctx(ToolScope::All);
    for leaf in ["approval", "approval-decide"] {
        let key = format!("{}:{leaf}", ArgvTool::NAME);
        let command = crate::DelegatedCommand::parse(&key, ctx.registry())
            .expect("a registered argv leaf can be delegated");
        assert_eq!(command.action().map(crate::ActionName::as_str), Some(leaf));
    }
    for invalid in [
        ArgvTool::NAME.to_owned(),
        format!("{}:unknown", ArgvTool::NAME),
    ] {
        assert!(crate::DelegatedCommand::parse(invalid, ctx.registry()).is_err());
    }
}

#[test]
fn argv_listing_and_calls_share_exact_caller_and_served_leaf_admission() {
    let read = format!("{}:approval", ArgvTool::NAME);
    let unknown = format!("{}:unknown", ArgvTool::NAME);
    for (scope, allowed) in [
        (ToolScope::All, true),
        (palette(&[&read]), true),
        (palette(&[ArgvTool::NAME]), false),
        (palette(&[&unknown]), false),
        (palette(&[]), false),
    ] {
        let mut ctx = argv_ctx(scope);
        let authz = ctx
            .authz()
            .clone()
            .with_served_surface(crate::ServedSurface::Palette(Vec::new()));
        ctx = ctx.with_authz(authz);
        let descriptor = ctx
            .registry()
            .mcp_tool(ArgvTool::NAME)
            .expect("registered argv tool");
        assert_eq!(
            descriptor.advertised_by(ctx.authz().capabilities()),
            allowed
        );
        assert_eq!(
            descriptor.action_advertised_by(ctx.authz().capabilities(), "approval"),
            allowed
        );
        assert!(!descriptor.action_advertised_by(ctx.authz().capabilities(), "approval-decide"));
        assert!(!descriptor.action_advertised_by(ctx.authz().capabilities(), "unknown"));
        let result = ScopeGateBehavior::enforce_scope(
            ArgvTool::NAME,
            &serde_json::json!({"argv":["approval"]}),
            &ctx,
        );
        assert_eq!(result.is_ok(), allowed, "{result:?}");
    }
}

/// A read-capable-only owner keeps the read commands of a writable argv
/// dispatcher.
///
/// Each command declares its own effect, so a dispatcher whose commands
/// are mostly reads keeps its read surface for a viewer. The writing
/// sibling is the negative control.
#[test]
fn a_viewer_keeps_the_read_command_of_a_writable_argv_dispatcher() {
    let ctx = argv_viewer_ctx();

    ScopeGateBehavior::enforce_scope(
        ArgvTool::NAME,
        &serde_json::json!({ "argv": ["approval", "--list"] }),
        &ctx,
    )
    .expect("an argv action that declares read_only is callable by a viewer");

    let err = ScopeGateBehavior::enforce_scope(
        ArgvTool::NAME,
        &serde_json::json!({ "argv": ["approval", "decide", "--id", "7"] }),
        &ctx,
    )
    .expect_err("an argv action that declares nothing stays a write");
    assert!(
        matches!(err, ToolError::NotAuthorized(ref key) if key == ArgvTool::NAME),
        "got {err:?}",
    );

    ScopeGateBehavior::enforce_scope(
        ArgvTool::NAME,
        &serde_json::json!({ "argv": ["plan", "--next"] }),
        &ctx,
    )
    .expect("an argv write declared Goal work is callable by a viewer member");
}

/// The closed set holds at the gate too: argv outside the declared
/// commands is a validation error, never a pass-through to the tool.
#[test]
fn enforce_scope_refuses_argv_outside_the_vocabulary() {
    let err = ScopeGateBehavior::enforce_scope(
        ArgvTool::NAME,
        &serde_json::json!({ "argv": ["unknown", "verb"] }),
        &argv_ctx(ToolScope::All),
    )
    .expect_err("unmatched argv is refused");
    assert_eq!(err.kind(), ToolErrorKind::InvalidInput);

    // Positive control: the same scope serves a declared command.
    ScopeGateBehavior::enforce_scope(
        ArgvTool::NAME,
        &serde_json::json!({ "argv": ["approval"] }),
        &argv_ctx(ToolScope::All),
    )
    .expect("a declared command passes under All");
}
