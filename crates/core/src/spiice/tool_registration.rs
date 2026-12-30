use super::{
    CallFn, SpiiceRegistry, SpiiceRegistryError, Tool, ToolDescriptor, ToolOrigin,
    mcp_output_schema, mcp_tool_schema,
};
use crate::ToolError;
use crate::catalog::prepare_flat_tool_args;
use crate::catalog::schema::undescribed_property_names;
use crate::catalog::tool::{RegisteredInput, ResolvedToolInput};
use futures::future::BoxFuture;

/// Top-level property names advertised by the flat tool's `Args` schema. This
/// is the single source of truth for the unknown-field guard (no hardcoded
/// field list to drift from the struct).
fn flat_tool_property_names(args_schema: &serde_json::Value) -> std::sync::Arc<[String]> {
    args_schema
        .get("properties")
        .and_then(serde_json::Value::as_object)
        .map(|properties| properties.keys().cloned().collect::<Vec<_>>().into())
        .unwrap_or_default()
}

/// Warn (never fail) on MCP tool properties that ship without a description.
/// Downstream spiices must not be hard-blocked by this lint, so it only logs.
fn warn_undescribed_properties(tool_name: &str, args_schema: &serde_json::Value) {
    for field in undescribed_property_names(args_schema) {
        tracing::warn!(
            tool = tool_name,
            field = %field,
            "MCP tool property has no description",
        );
    }
}

fn serialize_tool_output<T: serde::Serialize>(output: T) -> Result<serde_json::Value, ToolError> {
    let value = serde_json::to_value(output)
        .map_err(|err| ToolError::Other(format!("serialize tool output: {err}")))?;
    if !value.is_object() {
        return Err(ToolError::Other(
            "tool output must serialize to a JSON object".to_owned(),
        ));
    }
    Ok(value)
}

/// Name the argument keys an
/// [`IgnoreAndReport`](crate::catalog::UnknownFieldPolicy::IgnoreAndReport)
/// tool dropped back to the caller, on the tool's own result, so tolerating
/// them stays observable rather than silent.
///
/// Nothing is added when nothing was dropped. Serialization has already
/// required the result to be a JSON object.
fn report_ignored_fields(result: &mut serde_json::Value, ignored: Vec<String>) {
    if ignored.is_empty() {
        return;
    }
    let Some(object) = result.as_object_mut() else {
        return;
    };
    object.insert(
        "ignored_fields".to_string(),
        ignored.into_iter().map(serde_json::Value::String).collect(),
    );
}

impl SpiiceRegistry {
    /// Register a substrate or spiice-shipped [`Tool`] under
    /// `expected_prefix`: the one registration path.
    ///
    /// # Errors
    ///
    /// Returns `InvalidToolName` for invalid names, `ConflictingActionVocabularies`
    /// for a tool declaring both action vocabularies,
    /// `InvalidUnknownFieldPolicy` for tolerance on a tool other than a flat read, or
    /// `InvalidToolOutputSchema` when the output type does not describe an
    /// object root.
    pub fn try_add_tool<T: Tool>(
        &mut self,
        expected_prefix: &str,
    ) -> Result<(), SpiiceRegistryError> {
        let slash = format!("{expected_prefix}/");
        let under = format!("{expected_prefix}_");
        validate_tool_name(T::NAME, expected_prefix, &slash, &under)?;
        validate_argument_policy::<T>()?;
        // `Proxiima.ToolSurface.schemaPreparation`.
        let crate::catalog::schema::ArgsSchema {
            schema: args_schema,
            dispatcher: dispatcher_schema,
        } = mcp_tool_schema::<T::Args>();
        let output_schema = mcp_output_schema::<T::Output>().map_err(|message| {
            SpiiceRegistryError::InvalidToolOutputSchema {
                name: T::NAME,
                message,
            }
        })?;
        warn_undescribed_properties(T::NAME, &args_schema);
        let properties: std::sync::Arc<[String]> = flat_tool_property_names(&args_schema)
            .iter()
            .cloned()
            .chain(
                <T as Tool>::CALLER_RENDERED_FIELDS
                    .iter()
                    .map(ToString::to_string),
            )
            .collect();
        // Tool registrations live for the process lifetime; leaking the
        // closure preserves the descriptor's copyable call-handle semantics.
        let call: CallFn = Box::leak(Box::new(move |ctx, args| -> BoxFuture<'static, _> {
            let properties = properties.clone();
            Box::pin(async move {
                let mut ctx: crate::ToolCtx = ctx;
                // Run the admitted input unchanged, resolve an explicit ungated call,
                // refuse anything else.
                let (resolved, mut args) = match std::mem::take(&mut ctx.registered_input) {
                    RegisteredInput::Admitted(input) => {
                        input.into_input(T::NAME, ctx.owner(), &args)?
                    }
                    RegisteredInput::Ungated => {
                        (ResolvedToolInput::resolve_ungated::<T>(&args)?, args)
                    }
                    RegisteredInput::Unadmitted | RegisteredInput::HandlerArgv(_) => {
                        return Err(ToolError::InputNotAdmitted);
                    }
                };
                let mut ignored = Vec::new();
                // `Proxiima.ToolSurface.actionArgumentSource`.
                let effect = match resolved {
                    ResolvedToolInput::Tagged(spec) => {
                        spec.validate_fields(T::NAME, &args)?;
                        Some(spec.effect)
                    }
                    ResolvedToolInput::Argv(spec) => {
                        // Resolution found the prefix in this same array.
                        let words = args["argv"]
                            .as_array_mut()
                            .ok_or(ToolError::InputNotAdmitted)?;
                        words.drain(..spec.argv_prefix.len());
                        ctx.registered_input = RegisteredInput::HandlerArgv(spec);
                        Some(spec.effect)
                    }
                    ResolvedToolInput::Flat(effect) => {
                        // `Proxiima.ToolSurface.flatArguments`.
                        ignored = prepare_flat_tool_args(
                            T::NAME,
                            &properties,
                            &mut args,
                            <T as Tool>::UNKNOWN_FIELD_POLICY,
                        )?;
                        effect
                    }
                };
                // Every transport reaches the handler through this closure,
                // so stamping here is what lets a verb ask which tool — and
                // which action's effect — is calling without trusting
                // anything the call carried.
                let authz = ctx.authz().clone().invoked_by_tool(crate::InvokingTool {
                    name: T::NAME,
                    effect,
                });
                let ctx = ctx.with_authz(authz);
                let typed: T::Args = decode_args(args)?;
                let output = T::call(ctx, typed).await?;
                let mut result = serialize_tool_output(output)?;
                // Only a flat IgnoreAndReport tool can have dropped anything;
                // every other path leaves the list empty and the result
                // untouched.
                report_ignored_fields(&mut result, ignored);
                Ok(result)
            })
        }));
        self.mcp_tools.push(ToolDescriptor {
            name: T::NAME,
            title: T::TITLE,
            description: T::DESCRIPTION,
            origin: if expected_prefix == "core" {
                ToolOrigin::Substrate
            } else {
                ToolOrigin::Spiice(expected_prefix.to_string())
            },
            produces_schema_ids: T::PRODUCES_SCHEMA_IDS,
            args_schema,
            dispatcher_schema,
            output_schema,
            action_arg_specs: T::ACTION_ARG_SPECS,
            argv_action_specs: T::ARGV_ACTION_SPECS,
            effect: <T as Tool>::EFFECT,
            audience: <T as Tool>::AUDIENCE,
            answer: <T as Tool>::ANSWER,
            omitted_space: <T as Tool>::OMITTED_SPACE,
            open_world: T::OPEN_WORLD,
            call,
        });
        Ok(())
    }
}

/// The tool's typed arguments, or why they do not fit. The refusal names the
/// argument, except where the arguments are an enum tagged by its action:
/// serde buffers those before it reads them.
fn decode_args<T: serde::de::DeserializeOwned>(args: serde_json::Value) -> Result<T, ToolError> {
    serde_path_to_error::deserialize(args)
        .map_err(|refused| ToolError::InvalidInput(refused.to_string()))
}

fn validate_argument_policy<T: Tool>() -> Result<(), SpiiceRegistryError> {
    let tagged = !T::ACTION_ARG_SPECS.is_empty();
    let argv = !T::ARGV_ACTION_SPECS.is_empty();
    // Registration fixes one action vocabulary for every call.
    if tagged && argv {
        return Err(SpiiceRegistryError::ConflictingActionVocabularies { name: T::NAME });
    }
    if T::UNKNOWN_FIELD_POLICY == crate::catalog::UnknownFieldPolicy::IgnoreAndReport
        && !tolerant_fields_allowed(tagged || argv, T::EFFECT)
    {
        return Err(SpiiceRegistryError::InvalidUnknownFieldPolicy { name: T::NAME });
    }
    Ok(())
}

fn tolerant_fields_allowed(dispatches: bool, effect: Option<crate::ToolEffect>) -> bool {
    // `Proxiima.ToolSurface.tolerantFieldsAllowed`.
    !dispatches && effect == Some(crate::ToolEffect::ReadOnly)
}

fn validate_tool_name(
    name: &'static str,
    expected_prefix: &str,
    slash: &str,
    under: &str,
) -> Result<(), SpiiceRegistryError> {
    if !(name.starts_with(slash) || name.starts_with(under)) {
        return Err(SpiiceRegistryError::InvalidToolName {
            name,
            expected_prefix: expected_prefix.to_string(),
            message: format!("expected prefix {slash:?} or {under:?}"),
        });
    }
    let provider_safe = crate::catalog::provider_safe_tool_name(name);
    if name != provider_safe {
        return Err(SpiiceRegistryError::InvalidToolName {
            name,
            expected_prefix: expected_prefix.to_string(),
            message: format!(
                "tool name must be provider-safe; normalized form is {provider_safe:?}"
            ),
        });
    }
    Ok(())
}

#[cfg(any(test, feature = "testkit"))]
impl SpiiceRegistry {
    #[doc(hidden)]
    pub fn add_tool_or_panic_for_tests<T: Tool>(&mut self, expected_prefix: &str) {
        self.try_add_tool::<T>(expected_prefix)
            .expect("tool registration must be valid");
    }
}

#[cfg(test)]
mod tests {
    use serde::Serializer;

    use super::serialize_tool_output;
    use crate::ToolError;
    use crate::catalog::ToolErrorKind;

    struct FailingOutput;

    impl serde::Serialize for FailingOutput {
        fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            Err(serde::ser::Error::custom(
                "fixture secret from output serializer",
            ))
        }
    }

    #[test]
    fn output_serialization_failure_is_internal_and_redacted() {
        let err = serialize_tool_output(FailingOutput)
            .expect_err("a failing output serializer must fail the tool call");
        assert!(
            matches!(
                &err,
                ToolError::Other(message)
                    if message == "serialize tool output: fixture secret from output serializer"
            ),
            "the internal diagnostic must retain enough context for server logs: {err:?}",
        );
        assert_eq!(err.kind(), ToolErrorKind::Internal);
        assert_eq!(err.client_message(), ToolError::INTERNAL_FAULT);
    }

    #[test]
    fn nonobject_serialized_outputs_are_internal_and_redacted() {
        for output in [
            serde_json::json!(null),
            serde_json::json!([]),
            serde_json::json!("fixture secret scalar"),
        ] {
            let error = serialize_tool_output(output)
                .expect_err("a typed output cannot emit a nonobject structured result");
            assert_eq!(error.kind(), ToolErrorKind::Internal);
            assert_eq!(error.client_message(), ToolError::INTERNAL_FAULT);
            assert!(matches!(error, ToolError::Other(ref message)
                if message == "tool output must serialize to a JSON object"));
        }
    }
}

#[cfg(test)]
mod action_vocabulary_tests {
    use std::sync::Arc;

    use futures::future::BoxFuture;

    use crate::catalog::{
        ActionArgSpec, ArgvActionSpec, OwnerNeed, Replay, ToolAnswer, ToolAudience, ToolEffect,
        ToolErrorKind,
    };
    use crate::{AuthPath, AuthzContext, OwnerId, SpiiceRegistry, SpiiceRegistryError, UserId};
    use crate::{Tool, ToolCtx, ToolError};

    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    struct ArgvArgs {
        #[schemars(description = "command words followed by flags")]
        argv: Vec<String>,
    }

    #[derive(serde::Serialize, schemars::JsonSchema)]
    struct ArgvOutput {
        argv: Vec<String>,
    }

    #[derive(serde::Serialize, schemars::JsonSchema)]
    struct EmptyOutput {}

    const ARGV_SPECS: &[ArgvActionSpec] = &[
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
            audience: ToolAudience::Owner,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
            title: "Test action",
        },
    ];

    /// An argv-keyed dispatcher: CLI-grammar args, actions derived from
    /// `argv` by longest-prefix match.
    struct ArgvTool;

    impl Tool for ArgvTool {
        const OPEN_WORLD: bool = false;
        const TITLE: &'static str = "Test tool";
        const NAME: &'static str = "proxiima-stub_cli";
        const DESCRIPTION: &'static str = "An argv-keyed fixture dispatcher.";
        const ARGV_ACTION_SPECS: &'static [ArgvActionSpec] = ARGV_SPECS;
        type Args = ArgvArgs;
        type Output = ArgvOutput;
        fn call(
            _ctx: ToolCtx,
            args: Self::Args,
        ) -> BoxFuture<'static, Result<Self::Output, ToolError>> {
            Box::pin(async move { Ok(ArgvOutput { argv: args.argv }) })
        }
    }

    /// A tool claiming both vocabularies at once.
    struct BothVocabularies;

    impl Tool for BothVocabularies {
        const OPEN_WORLD: bool = false;
        const TITLE: &'static str = "Test tool";
        const NAME: &'static str = "proxiima-stub_both";
        const DESCRIPTION: &'static str = "A fixture declaring both spec kinds.";
        const ACTION_ARG_SPECS: &'static [ActionArgSpec] = &[ActionArgSpec {
            action: "look",
            allowed_fields: &["id"],
            required_fields: &["id"],
            effect: ToolEffect::ReadOnly,
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
            title: "Test action",
        }];
        const ARGV_ACTION_SPECS: &'static [ArgvActionSpec] = &[ArgvActionSpec {
            action: "look",
            argv_prefix: &["look"],
            effect: ToolEffect::Additive(Replay::NonIdempotent),
            audience: ToolAudience::Shared,
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
            title: "Test action",
        }];
        type Args = ArgvArgs;
        type Output = EmptyOutput;
        fn call(_: ToolCtx, _: Self::Args) -> BoxFuture<'static, Result<Self::Output, ToolError>> {
            Box::pin(async { Ok(EmptyOutput {}) })
        }
    }

    /// [`ArgvTool`]'s actions under a tool-level credential mark.
    struct CredentialArgvTool;

    impl Tool for CredentialArgvTool {
        const OPEN_WORLD: bool = false;
        const TITLE: &'static str = "Test tool";
        const NAME: &'static str = "proxiima-stub_link";
        const DESCRIPTION: &'static str = "An argv-keyed fixture whose every answer is a link.";
        const ARGV_ACTION_SPECS: &'static [ArgvActionSpec] = ARGV_SPECS;
        const ANSWER: ToolAnswer = ToolAnswer::Credential;
        type Args = ArgvArgs;
        type Output = EmptyOutput;
        fn call(_: ToolCtx, _: Self::Args) -> BoxFuture<'static, Result<Self::Output, ToolError>> {
            Box::pin(async { Ok(EmptyOutput {}) })
        }
    }

    /// A flat tool declaring the tool-level owner-only class.
    struct OwnerOnlyFlatTool;

    impl crate::Tool for OwnerOnlyFlatTool {
        const OPEN_WORLD: bool = false;
        const TITLE: &'static str = "Test tool";
        const NAME: &'static str = "proxiima-stub_admin";
        const DESCRIPTION: &'static str = "A flat fixture in the owner-only class.";
        const AUDIENCE: ToolAudience = ToolAudience::Owner;
        const EFFECT: Option<ToolEffect> = Some(ToolEffect::Additive(Replay::NonIdempotent));
        type Args = ArgvArgs;
        type Output = EmptyOutput;
        fn call(
            _: crate::ToolCtx,
            _: Self::Args,
        ) -> BoxFuture<'static, Result<Self::Output, crate::ToolError>> {
            Box::pin(async { Ok(EmptyOutput {}) })
        }
    }

    /// A tool-level credential mark covers every key of the tool, however
    /// its actions are marked; an unmarked tool answers what its actions do.
    #[test]
    fn a_tool_level_credential_mark_covers_every_key() {
        let mut registry = SpiiceRegistry::new();
        registry.add_tool_or_panic_for_tests::<ArgvTool>("proxiima-stub");
        registry.add_tool_or_panic_for_tests::<CredentialArgvTool>("proxiima-stub");
        let frozen = registry.freeze_or_panic_for_tests();
        for (name, answer) in [
            (ArgvTool::NAME, ToolAnswer::Value),
            (CredentialArgvTool::NAME, ToolAnswer::Credential),
        ] {
            let tool = frozen.mcp_tool(name).expect("registered");
            assert_eq!(
                tool.answers_a_credential(),
                answer == ToolAnswer::Credential,
                "{name}"
            );
            for action in [None, Some("approval"), Some("approval-decide")] {
                assert_eq!(tool.declaration(action).answer, answer, "{name} {action:?}");
            }
        }
    }

    /// Declaring both spec kinds is refused at registration, where the
    /// author reads the error — not at the first call that has to guess
    /// which vocabulary names an action.
    #[test]
    fn registration_rejects_a_tool_declaring_both_spec_kinds() {
        let mut registry = SpiiceRegistry::new();
        let err = registry
            .try_add_tool::<BothVocabularies>("proxiima-stub")
            .expect_err("both vocabularies must not register");
        assert!(
            matches!(
                err,
                SpiiceRegistryError::ConflictingActionVocabularies {
                    name: "proxiima-stub_both"
                }
            ),
            "got {err:?}",
        );
        // Positive control: the same grammar under one vocabulary registers.
        registry
            .try_add_tool::<ArgvTool>("proxiima-stub")
            .expect("an argv-only tool registers");
    }

    /// One definition of a tool's palette keys, argv actions included: the
    /// gate judges an argv dispatcher by `tool:action`, so a palette that
    /// listed only the bare name denied every call to it.
    #[test]
    fn palette_keys_cover_argv_actions_and_owner_only_keys_follow_the_audience() {
        let mut registry = SpiiceRegistry::new();
        registry.add_tool_or_panic_for_tests::<ArgvTool>("proxiima-stub");
        registry.add_tool_or_panic_for_tests::<OwnerOnlyFlatTool>("proxiima-stub");
        let frozen = registry.freeze_or_panic_for_tests();

        // The canonical external spelling of a key is the string it parsed
        // from, so the typed keys print as the strings palettes held.
        let spelled = |keys: Vec<crate::ScopeKey>| -> Vec<String> {
            keys.iter().map(ToString::to_string).collect()
        };
        let argv_tool = frozen.mcp_tool(ArgvTool::NAME).expect("argv tool");
        assert_eq!(
            spelled(argv_tool.palette_keys()),
            [
                format!("{}:approval", ArgvTool::NAME),
                format!("{}:approval-decide", ArgvTool::NAME),
            ]
        );
        assert_eq!(
            spelled(argv_tool.owner_only_keys()),
            [format!("{}:approval-decide", ArgvTool::NAME)]
        );
        let flat = frozen.mcp_tool(OwnerOnlyFlatTool::NAME).expect("flat");
        assert_eq!(spelled(flat.palette_keys()), [OwnerOnlyFlatTool::NAME]);
        assert_eq!(spelled(flat.owner_only_keys()), [OwnerOnlyFlatTool::NAME]);
        // An owner-only tool makes every action key owner-only.
        let membership = frozen
            .mcp_tool(crate::protocol::tool::CORE_MEMBERSHIP)
            .expect("core_membership");
        assert!(!membership.palette_keys().is_empty());
        assert_eq!(membership.owner_only_keys(), membership.palette_keys());

        // The canonical palette is built from the same definition, so every
        // argv leaf is in it and the gate admits a call the palette names.
        let canonical = crate::catalog::canonical_scope_keys(&frozen);
        for key in argv_tool.palette_keys() {
            assert!(canonical.contains(&key), "{key} missing from {canonical:?}");
        }
        let bare = crate::ScopeKey::parse(ArgvTool::NAME).expect("a tool name");
        assert!(!canonical.contains(&bare));
    }

    /// The substrate's own membership dispatcher declares the owner
    /// audience — the descriptor statement hosts partition on instead of
    /// hardcoding the tool's name.
    #[test]
    fn core_membership_declares_the_owner_audience() {
        let frozen = SpiiceRegistry::new().freeze_or_panic_for_tests();
        let membership = frozen
            .mcp_tool(crate::protocol::tool::CORE_MEMBERSHIP)
            .expect("core_membership is registered");
        assert_eq!(membership.audience, ToolAudience::Owner);
        let listed = frozen
            .mcp_tool(crate::protocol::tool::CORE_LIST_MEMBERS)
            .expect("core_list_members is registered");
        assert_eq!(listed.audience, ToolAudience::Owner);
        assert_eq!(listed.effect, Some(crate::catalog::ToolEffect::ReadOnly));
    }

    pub(super) fn test_ctx() -> ToolCtx {
        let owner = OwnerId::from(UserId::new(uuid::Uuid::now_v7()));
        crate::test_fixtures::tool_ctx(
            owner,
            AuthzContext::single_owner(&owner, AuthPath::HostBearer),
            Arc::new(SpiiceRegistry::new().freeze_or_panic_for_tests()),
        )
    }

    /// The registered call handle runs the same closed-set resolution the
    /// scope gate does: matched argv reaches the tool, unmatched argv is a
    /// validation error before decode.
    #[tokio::test]
    async fn dispatch_validates_argv_against_the_declared_commands() {
        let mut registry = SpiiceRegistry::new();
        registry.add_tool_or_panic_for_tests::<ArgvTool>("proxiima-stub");
        let frozen = registry.freeze_or_panic_for_tests();
        let descriptor = frozen.mcp_tool(ArgvTool::NAME).expect("registered");

        let output = descriptor
            .call_ungated(
                test_ctx(),
                serde_json::json!({ "argv": ["approval", "decide", "--id", "7"] }),
            )
            .await
            .expect("declared command dispatches");
        assert_eq!(output, serde_json::json!({ "argv": ["--id", "7"] }));

        let err = descriptor
            .call_ungated(test_ctx(), serde_json::json!({ "argv": ["unknown"] }))
            .await
            .expect_err("unmatched argv is refused before the tool runs");
        assert_eq!(err.kind(), ToolErrorKind::InvalidInput);
    }
}

#[cfg(test)]
mod unknown_field_policy_tests {
    use futures::future::BoxFuture;

    use super::action_vocabulary_tests::test_ctx;
    use crate::catalog::{ToolEffect, ToolErrorKind, UnknownFieldPolicy};
    use crate::{SpiiceRegistry, Tool, ToolCtx, ToolError};

    const READ_ONLY: Option<ToolEffect> = Some(ToolEffect::ReadOnly);

    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    struct EchoArgs {
        #[schemars(description = "text the tool echoes back")]
        text: String,
    }

    #[derive(serde::Serialize, schemars::JsonSchema)]
    struct EchoOutput {
        #[schemars(description = "the text the caller sent")]
        text: String,
    }

    /// A flat tool that tolerates the fields a model copies out of
    /// a previous result into the next call.
    struct TolerantEcho<const READ_ONLY: bool>;

    impl<const READ_ONLY_TOOL: bool> Tool for TolerantEcho<READ_ONLY_TOOL> {
        const OPEN_WORLD: bool = false;
        const TITLE: &'static str = "Test tool";
        const NAME: &'static str = "proxiima-stub_tolerant";
        const DESCRIPTION: &'static str = "A flat fixture tolerating unknown argument fields.";
        const EFFECT: Option<ToolEffect> = if READ_ONLY_TOOL {
            READ_ONLY
        } else {
            Some(ToolEffect::Additive(crate::Replay::NonIdempotent))
        };
        const UNKNOWN_FIELD_POLICY: UnknownFieldPolicy = UnknownFieldPolicy::IgnoreAndReport;
        type Args = EchoArgs;
        type Output = EchoOutput;
        fn call(_: ToolCtx, args: Self::Args) -> BoxFuture<'static, Result<EchoOutput, ToolError>> {
            Box::pin(async move { Ok(EchoOutput { text: args.text }) })
        }
    }

    #[test]
    fn tolerant_field_eligibility_matches_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json")).unwrap();
        for row in vectors["Proxiima.ToolSurface.tolerantFieldsAllowed"]
            .as_array()
            .unwrap()
        {
            let dispatches = row["in"][0] != "flat";
            let read_only = row["in"][1].as_bool().unwrap();
            let effect = read_only.then_some(ToolEffect::ReadOnly);
            assert_eq!(
                super::tolerant_fields_allowed(dispatches, effect),
                row["out"].as_bool().unwrap(),
                "{row}"
            );
        }
    }

    #[test]
    fn a_write_tool_cannot_register_with_tolerant_fields() {
        let result = SpiiceRegistry::new().try_add_tool::<TolerantEcho<false>>("proxiima-stub");
        assert!(matches!(
            result,
            Err(crate::SpiiceRegistryError::InvalidUnknownFieldPolicy { name })
                if name == TolerantEcho::<false>::NAME
        ));
    }

    /// The same tool answering with a bare scalar: there is no object to
    /// carry the report.
    struct TolerantScalar;

    impl Tool for TolerantScalar {
        const OPEN_WORLD: bool = false;
        const TITLE: &'static str = "Test tool";
        const NAME: &'static str = "proxiima-stub_tolerant_scalar";
        const DESCRIPTION: &'static str = "A tolerating flat fixture answering with a scalar.";
        const EFFECT: Option<ToolEffect> = READ_ONLY;
        const UNKNOWN_FIELD_POLICY: UnknownFieldPolicy = UnknownFieldPolicy::IgnoreAndReport;
        type Args = EchoArgs;
        type Output = String;
        fn call(_: ToolCtx, args: Self::Args) -> BoxFuture<'static, Result<String, ToolError>> {
            Box::pin(async move { Ok(args.text) })
        }
    }

    /// Positive control: the same shape declaring nothing.
    struct StrictEcho;

    impl Tool for StrictEcho {
        const OPEN_WORLD: bool = false;
        const TITLE: &'static str = "Test tool";
        const NAME: &'static str = "proxiima-stub_strict";
        const DESCRIPTION: &'static str = "A flat fixture keeping the default guard.";
        const EFFECT: Option<ToolEffect> = READ_ONLY;
        type Args = EchoArgs;
        type Output = EchoOutput;
        fn call(_: ToolCtx, args: Self::Args) -> BoxFuture<'static, Result<EchoOutput, ToolError>> {
            Box::pin(async move { Ok(EchoOutput { text: args.text }) })
        }
    }

    fn registry() -> crate::SpiiceRegistryFrozen {
        let mut registry = SpiiceRegistry::new();
        registry.add_tool_or_panic_for_tests::<TolerantEcho<true>>("proxiima-stub");
        registry.add_tool_or_panic_for_tests::<StrictEcho>("proxiima-stub");
        registry.freeze_or_panic_for_tests()
    }

    async fn call(
        tool: &'static str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, ToolError> {
        let frozen = registry();
        let descriptor = frozen.mcp_tool(tool).expect("fixture registered");
        descriptor.call_ungated(test_ctx(), args).await
    }

    /// The whole point of the opt-in: the echoed-back keys neither reach the
    /// tool nor cost the caller a round trip, and the drop is named.
    #[tokio::test]
    async fn tolerated_fields_are_dropped_and_named_in_the_result() {
        let output = call(
            TolerantEcho::<true>::NAME,
            serde_json::json!({ "text": "x", "has_more": true, "provenance": { "id": 1 } }),
        )
        .await
        .expect("undeclared fields do not fail the call");
        assert_eq!(
            output,
            serde_json::json!({ "text": "x", "ignored_fields": ["has_more", "provenance"] }),
        );
    }

    /// A clean call is not annotated: `ignored_fields` must read as an event,
    /// not as a permanent part of the reply.
    #[tokio::test]
    async fn nothing_is_reported_when_nothing_was_dropped() {
        let output = call(
            TolerantEcho::<true>::NAME,
            serde_json::json!({ "text": "x" }),
        )
        .await
        .expect("declared fields dispatch");
        assert_eq!(output, serde_json::json!({ "text": "x" }));
    }

    #[test]
    fn a_scalar_output_is_refused_even_when_unknown_fields_are_tolerated() {
        let error = SpiiceRegistry::new()
            .try_add_tool::<TolerantScalar>("proxiima-stub")
            .expect_err("unknown-field tolerance cannot admit a nonobject output schema");
        assert!(matches!(
            error,
            crate::SpiiceRegistryError::InvalidToolOutputSchema {
                name: TolerantScalar::NAME,
                ..
            }
        ));
    }

    /// Silence still refuses, at the dispatch path a real call takes.
    #[tokio::test]
    async fn a_tool_declaring_nothing_still_refuses() {
        let err = call(
            StrictEcho::NAME,
            serde_json::json!({ "text": "x", "has_more": true }),
        )
        .await
        .expect_err("the default guard refuses an undeclared field");
        assert_eq!(err.kind(), ToolErrorKind::InvalidInput);
        assert!(
            matches!(err, ToolError::InvalidInput(ref message)
                if message.contains("does not accept field(s): has_more; it accepts: text")),
            "got {err:?}",
        );
    }

    /// A refused value names the argument it stands in; what no single
    /// argument is at fault for names none.
    #[tokio::test]
    async fn a_refused_value_names_its_argument() {
        for (args, said) in [
            (
                serde_json::json!({ "text": 5 }),
                "text: invalid type: integer `5`, expected a string",
            ),
            (serde_json::json!({}), "missing field `text`"),
        ] {
            let err = call(StrictEcho::NAME, args).await.expect_err(said);
            assert_eq!(err.to_string(), format!("invalid input: {said}"));
        }
    }
}
