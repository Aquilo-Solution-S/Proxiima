use std::borrow::Cow;
use std::sync::Arc;

#[cfg(test)]
use proxiima_core::AuthPath;
use proxiima_core::catalog::core_tools::{
    forgotten::{ForgottenArgs, forgotten},
    get_conversation::{ConversationArgs, get_conversation},
    get_graph::{GetGraphArgs, get_graph},
    get_memories::{GetMemoriesArgs, get_memories},
    get_memory::{GetMemoryArgs, VersionSelector, get_memory},
    goal_reads::{GoalVersionsArgs, ListGoalsArgs, get_goal, goal_versions, list_goals},
    goal_surroundings::{GoalSurroundingsArgs, goal_surroundings},
    list_schemas::{ListSchemasArgs, get_schema, list_schemas},
    list_substrate_tools::{ListSubstrateToolsArgs, list_substrate_tools},
    memory_counts::{MemoryCountsArgs, memory_counts},
    memory_impact::{MemoryImpactArgs, memory_impact},
    memory_why::{MemoryWhyArgs, memory_why},
    retracted_grounds::{RetractedGroundsArgs, retracted_grounds},
    walk_memory_lineage::{WalkMemoryLineageArgs, walk_memory_lineage},
};
use proxiima_core::catalog::{
    Next, TerminalDispatch, ToolCall, ToolContent, ToolDescriptor, ToolErrorKind, ToolReply,
    resolve_operator_label, tool_name_matches,
};
use proxiima_core::protocol::resource as protocol_resource;
use proxiima_core::spiice::spiice0::resource as core_resource;
use proxiima_core::{
    Engine, ScopeKey, SpiiceRegistryFrozen, SpiiceServices, ToolCaller, ToolCtx, ToolError,
};
use serde::Serialize;

use crate::auth::AuthContext;
use crate::host_resources::{
    HostResource, HostResourceContent, HostResourceTemplate, HostResources, ResourceSchemeClass,
    classify_concrete_resource_uri, host_resource_refusal, host_resource_template_refusal,
    resource_link_refusal,
};
use crate::host_tools::{HostTool, HostTools};
use crate::mcp::tool_list::ToolListNotifier;
use crate::request_scope::RequestHeaderAllowlist;

#[derive(Clone)]
pub struct ToolHost {
    services: SpiiceServices,
    engine: Arc<Engine>,
    request_headers: RequestHeaderAllowlist,
    host_tools: Option<Arc<dyn HostTools>>,
    host_resources: Option<Arc<dyn HostResources>>,
    tool_list: Option<ToolListNotifier>,
}

/// Longest host tool name served.
pub const MAX_HOST_TOOL_NAME_CHARS: usize =
    proxiima_core::ledger!(Proxiima.ToolSurface.maxHostToolNameChars);

impl std::fmt::Debug for ToolHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolHost")
            .field("host_tools", &self.host_tools)
            .field("host_resources", &self.host_resources)
            .field("tool_list_notifications", &self.tool_list.is_some())
            .finish_non_exhaustive()
    }
}

impl ToolHost {
    /// Serve `engine`'s registry, running every tool against `engine`.
    #[must_use]
    pub fn from_engine(engine: Arc<Engine>, services: SpiiceServices) -> Self {
        Self {
            services,
            engine,
            request_headers: RequestHeaderAllowlist::default(),
            host_tools: None,
            host_resources: None,
            tool_list: None,
        }
    }

    /// Serve `tools` beside the registry's (see [`HostTools`]).
    #[must_use]
    pub fn with_host_tools(mut self, tools: Arc<dyn HostTools>) -> Self {
        self.host_tools = Some(tools);
        self
    }

    /// Serve `resources` beside Proxiima's `proxiima://` resources (see
    /// [`HostResources`]).
    #[must_use]
    pub fn with_host_resources(mut self, resources: Arc<dyn HostResources>) -> Self {
        self.host_resources = Some(resources);
        self
    }

    /// Advertise `tools.listChanged` and register every caller with
    /// `notifier` under its owner, so [`ToolListNotifier::notify`] reaches
    /// that owner's connected clients. A host attaches one only if it calls
    /// `notify` whenever an owner's tool list changes: the capability is a
    /// promise to. Default: none.
    #[must_use]
    pub fn with_tool_list_notifier(mut self, notifier: ToolListNotifier) -> Self {
        self.tool_list = Some(notifier);
        self
    }

    pub(crate) const fn tool_list_notifier(&self) -> Option<&ToolListNotifier> {
        self.tool_list.as_ref()
    }

    /// The engine tools run against.
    #[must_use]
    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// The host tools `auth` may be shown, before palette, owner-role and
    /// behavior filtering: [`HostTools::list`] minus every name that is not
    /// 1..=[`MAX_HOST_TOOL_NAME_CHARS`] characters of `[A-Za-z0-9_.-]`
    /// (so its wire name is itself, and it can be neither a `tool:action`
    /// leaf nor a `resource:` key), that a registry tool serves under its
    /// canonical or wire name, or that the list already named. One call
    /// reads the source once: a request that needs the catalog holds it.
    ///
    /// # Errors
    ///
    /// The source's [`ToolError`], unchanged; no host source means an
    /// empty catalog, a failing one never does.
    pub async fn host_tools_for(&self, auth: &AuthContext) -> Result<Vec<HostTool>, ToolError> {
        // `Proxiima.ToolSurface.mcpCatalogSources`.
        let Some(source) = &self.host_tools else {
            return Ok(Vec::new());
        };
        let mut served: Vec<HostTool> = Vec::new();
        for tool in source.list(auth).await? {
            match host_tool_name_refusal(self.registry(), &tool.name, &served) {
                Some(reason) => tracing::warn!(tool = %tool.name, reason, "host tool not served"),
                None => served.push(tool),
            }
        }
        Ok(served)
    }

    /// The host's contribution to the `instructions` served to `auth`
    /// ([`HostTools::instructions`]); `None` without a host source.
    pub(crate) async fn host_instructions(&self, auth: &AuthContext) -> Option<String> {
        self.host_tools.as_ref()?.instructions(auth).await
    }

    /// The static host resources `auth` may be shown: [`HostResources::list`]
    /// minus invalid, reserved (`proxiima://`), or duplicate URIs.
    ///
    /// # Errors
    ///
    /// The source's [`ToolError`], unchanged; no host resource source means an
    /// empty list.
    pub async fn host_resources_for(
        &self,
        auth: &AuthContext,
    ) -> Result<Vec<HostResource>, ToolError> {
        let Some(source) = &self.host_resources else {
            return Ok(Vec::new());
        };
        let mut served: Vec<HostResource> = Vec::new();
        for resource in source.list(auth).await? {
            if let Some(reason) = host_resource_refusal(&resource.uri, &resource.name) {
                tracing::warn!(uri = %resource.uri, reason, "host resource not served");
            } else if served.iter().any(|existing| existing.uri == resource.uri) {
                tracing::warn!(
                    uri = %resource.uri,
                    reason = "the host listed this resource URI twice",
                    "host resource not served"
                );
            } else {
                served.push(resource);
            }
        }
        Ok(served)
    }

    /// The host resource templates `auth` may be shown:
    /// [`HostResources::list_templates`] minus invalid, reserved
    /// (`proxiima://`), or duplicate templates.
    ///
    /// # Errors
    ///
    /// The source's [`ToolError`], unchanged; no host resource source means an
    /// empty list.
    pub async fn host_resource_templates_for(
        &self,
        auth: &AuthContext,
    ) -> Result<Vec<HostResourceTemplate>, ToolError> {
        let Some(source) = &self.host_resources else {
            return Ok(Vec::new());
        };
        let mut served: Vec<HostResourceTemplate> = Vec::new();
        for template in source.list_templates(auth).await? {
            if let Some(reason) =
                host_resource_template_refusal(&template.uri_template, &template.name)
            {
                tracing::warn!(
                    uri_template = %template.uri_template,
                    reason,
                    "host resource template not served"
                );
            } else if served
                .iter()
                .any(|existing| existing.uri_template == template.uri_template)
            {
                tracing::warn!(
                    uri_template = %template.uri_template,
                    reason = "the host listed this resource template twice",
                    "host resource template not served"
                );
            } else {
                served.push(template);
            }
        }
        Ok(served)
    }

    /// Copy the allowlisted inbound headers of each served call into its
    /// [`RequestHeaders`](proxiima_core::RequestHeaders) service. Default:
    /// none.
    #[must_use]
    pub fn with_request_headers(mut self, allowlist: RequestHeaderAllowlist) -> Self {
        self.request_headers = allowlist;
        self
    }

    /// The per-request service set of one served call: the
    /// [`SpiiceServices`] a host middleware placed in the request's
    /// extensions, plus the allowlisted headers. Merged onto the boot set by
    /// [`Self::call_tool_in_request`] / [`Self::read_resource_in_request`].
    ///
    /// # Errors
    ///
    /// [`ToolError::InvalidInput`] for a repeated or non-ASCII allowlisted
    /// header; [`ToolError::Other`] when the extension bag carries a
    /// `RequestHeaders` of its own.
    pub fn request_services(
        &self,
        headers: &http::HeaderMap,
        extensions: &http::Extensions,
    ) -> Result<SpiiceServices, ToolError> {
        crate::request_scope::request_services(&self.request_headers, headers, extensions)
    }

    #[must_use]
    pub fn registry(&self) -> &SpiiceRegistryFrozen {
        self.engine.registry()
    }

    /// Build a per-call [`ToolCtx`] derived from the auth regime.
    ///
    /// All entity references cross the wire as bare UUIDs.
    ///
    /// The caller's `model_id` is re-reconciled against the authenticated
    /// identity rather than trusted as given, because a host builds the
    /// [`ToolCaller`] by hand and `model_id` is the label a tool records:
    /// [`ToolCtx::new`] makes it the bound identity when the credential binds
    /// one, and a differing claim is refused here.
    ///
    /// # Errors
    ///
    /// [`ToolError::InvalidInput`] when the caller names a model other
    /// than the one the authenticated token binds. In-tree transports
    /// resolved that at the edge already, so reaching this is a host
    /// assembling a caller the credential does not support.
    pub fn ctx_for(&self, caller: ToolCaller, auth: &AuthContext) -> Result<ToolCtx, ToolError> {
        self.ctx_for_request(caller, auth, SpiiceServices::default())
    }

    /// [`Self::ctx_for`] with a per-request service set merged onto the boot
    /// set ([`SpiiceServices::try_extend`]).
    ///
    /// # Errors
    ///
    /// As [`Self::ctx_for`], and [`ToolError::Other`] when `request`
    /// repeats a type the boot set already holds — a host wiring fault, never
    /// a caller one, so a request can never replace a boot service.
    pub fn ctx_for_request(
        &self,
        mut caller: ToolCaller,
        auth: &AuthContext,
        request: SpiiceServices,
    ) -> Result<ToolCtx, ToolError> {
        let mut services = self.services.clone();
        services
            .try_extend(request)
            .map_err(|err| ToolError::Other(format!("request services: {err}")))?;
        caller.model_id =
            resolve_operator_label(auth.authz.trusted_model_id(), Some(&caller.model_id))
                .map_err(|conflict| ToolError::InvalidInput(conflict.detail("model_id")))?;
        Ok(ToolCtx::new(
            auth.owner,
            auth.authz.clone(),
            services,
            caller,
            self.engine.clone(),
        ))
    }

    /// # Errors
    ///
    /// Returns `ToolNotFound`, the called tool error, a failure of one text
    /// block as [`ToolError::Failure`] with that text, or an internal
    /// error when the final reply after request behaviors is anything else
    /// but a JSON object.
    pub async fn call_tool(
        &self,
        name: &str,
        args: serde_json::Value,
        caller: ToolCaller,
        auth: Option<AuthContext>,
    ) -> Result<serde_json::Value, ToolInvocationError> {
        self.call_tool_in_request(name, args, caller, auth, SpiiceServices::default())
            .await
    }

    /// [`Self::call_tool`] with a per-request service set (see
    /// [`Self::request_services`]) merged onto the boot set.
    ///
    /// # Errors
    ///
    /// As [`Self::call_tool`] and [`Self::ctx_for_request`].
    pub async fn call_tool_in_request(
        &self,
        name: &str,
        args: serde_json::Value,
        caller: ToolCaller,
        auth: Option<AuthContext>,
        request: SpiiceServices,
    ) -> Result<serde_json::Value, ToolInvocationError> {
        let reply = self
            .call_tool_reply_in_request(name, args, caller, auth, request)
            .await?;
        Ok(json_reply(name, reply)?)
    }

    /// [`Self::call_tool_in_request`] with the tool's whole [`ToolReply`]: a
    /// host tool may answer content blocks or a failure, which a JSON-only
    /// surface cannot carry.
    ///
    /// Resolves `name` once: a registry tool without asking the host
    /// source, any other name with one [`HostTools::resolve`].
    ///
    /// # Errors
    ///
    /// As [`Self::call_tool_in_request`], and the host source's resolve
    /// error for a name the registry does not serve. A [`ToolReply::Structured`]
    /// that is not an object, or a [`ToolReply::Content`] or
    /// [`ToolReply::StructuredFailure`] from a tool that declared an output
    /// schema, is an internal error.
    pub async fn call_tool_reply_in_request(
        &self,
        name: &str,
        args: serde_json::Value,
        caller: ToolCaller,
        auth: Option<AuthContext>,
        request: SpiiceServices,
    ) -> Result<ToolReply, ToolInvocationError> {
        self.call_tool_reply_observed_in_request(name, args, caller, auth, request)
            .await
            .1
    }

    /// [`Self::call_tool_reply_in_request`], answering also the key the scope
    /// gate judged the call by ([`ToolCtx::judged`]), after success or
    /// refusal. `None` when the call failed before its context existed or the
    /// gate derived no key.
    ///
    /// # Errors
    ///
    /// The result holds the same errors as [`Self::call_tool_reply_in_request`].
    pub fn call_tool_reply_observed_in_request<'a>(
        &'a self,
        name: &'a str,
        args: serde_json::Value,
        caller: ToolCaller,
        auth: Option<AuthContext>,
        request: SpiiceServices,
    ) -> impl Future<Output = (Option<ScopeKey>, Result<ToolReply, ToolInvocationError>)> + Send + use<'a>
    {
        Box::pin(async move {
            let Some(auth) = auth else {
                return (
                    None,
                    Err(ToolInvocationError::NotAuthorized(name.to_string())),
                );
            };
            match self.resolve_tool(&auth, name).await {
                Ok(target) => {
                    self.call_resolved(target, args, caller, auth, request)
                        .await
                }
                Err(err) => (None, Err(err)),
            }
        })
    }

    /// The tool `name` calls for `auth`: the registry's, else the host
    /// source's, resolving that one name. A name [`Self::host_tools_for`]
    /// would not serve is not asked for, and an entry of another name is
    /// not served.
    pub(crate) async fn resolve_tool(
        &self,
        auth: &AuthContext,
        name: &str,
    ) -> Result<ToolTarget<'_>, ToolInvocationError> {
        if let Some(descriptor) = self
            .registry()
            .list_mcp_tools()
            .iter()
            .find(|d| tool_name_matches(d.name, name))
        {
            return Ok(ToolTarget::Registry(descriptor));
        }
        let not_found = || ToolInvocationError::ToolNotFound(name.to_string());
        let Some(source) = &self.host_tools else {
            return Err(not_found());
        };
        if host_tool_name_refusal(self.registry(), name, &[]).is_some() {
            return Err(not_found());
        }
        match source.resolve(auth, name).await? {
            Some(tool) if tool.name == name => Ok(ToolTarget::Host(Box::new(tool))),
            Some(tool) => {
                tracing::warn!(tool = %tool.name, asked = %name, "host resolved another name");
                Err(not_found())
            }
            None => Err(not_found()),
        }
    }

    /// Run a [`Self::resolve_tool`] result through the request behaviors,
    /// answering also the key the scope gate judged it by (see
    /// [`Self::call_tool_reply_observed_in_request`]). A host tool's call
    /// services are the request's, the call's [`HostToolCall`] and the
    /// `services` of the entry it resolved to; a type any of them already
    /// holds is an internal error.
    pub(crate) async fn call_resolved(
        &self,
        target: ToolTarget<'_>,
        args: serde_json::Value,
        caller: ToolCaller,
        auth: AuthContext,
        mut request: SpiiceServices,
    ) -> (Option<ScopeKey>, Result<ToolReply, ToolInvocationError>) {
        let declares_output_schema = target.declares_output_schema();
        let (name, terminal): (String, TerminalDispatch<'_>) = match target {
            ToolTarget::Registry(descriptor) => {
                let call_fn = descriptor.call;
                (
                    descriptor.name.to_string(),
                    Box::new(move |call| {
                        let ToolCall { args, ctx, .. } = call;
                        Box::pin(async move {
                            tool_failure_as_reply(
                                call_fn(ctx, args).await.map(ToolReply::Structured),
                            )
                        })
                    }),
                )
            }
            ToolTarget::Host(tool) => {
                let marker = tool.call_marker();
                let HostTool { name, services, .. } = *tool;
                let Some(source) = &self.host_tools else {
                    // A host tool only exists in a source's list.
                    return (None, Err(ToolInvocationError::ToolNotFound(name)));
                };
                if let Err(err) = request.try_insert(marker) {
                    return (
                        None,
                        Err(ToolError::Other(format!("request services: {err}")).into()),
                    );
                }
                // After the call marker, so an entry cannot replace it.
                if let Err(err) = request.try_extend(services) {
                    return (
                        None,
                        Err(ToolError::Other(format!("host tool services: {err}")).into()),
                    );
                }
                let source = Arc::clone(source);
                let admitted_name = name.clone();
                let admitted_args = args.clone();
                let admitted_owner = auth.owner;
                (
                    name,
                    Box::new(move |call| {
                        Box::pin(async move {
                            if call.name != admitted_name
                                || call.ctx.owner() != admitted_owner
                                || call.args != admitted_args
                            {
                                return Err(ToolError::InputNotAdmitted);
                            }
                            tool_failure_as_reply(source.call(call).await)
                        })
                    }),
                )
            }
        };
        let ctx = match self.ctx_for_request(caller, &auth, request) {
            Ok(ctx) => ctx,
            Err(err) => return (None, Err(err.into())),
        };
        // Clones share the judged key, so this one reads what the gate
        // recorded on the context the behaviors receive.
        let observer = ctx.clone();
        let reply = async {
            // `Proxiima.ToolSurface.callChecks`.
            // Refuse NUL before a behavior can log it or a tool can pass it to storage.
            reject_nul_in_args(&args)?;
            let reply = self
                .dispatch_through_behaviors(name.clone(), args, ctx, terminal)
                .await?;
            Ok(checked_reply(&name, declares_output_schema, reply)?)
        }
        .await;
        (observer.judged(), reply)
    }

    /// # Errors
    ///
    /// Returns `NotAuthorized` or the resource body error.
    pub async fn read_resource(
        &self,
        uri: &str,
        caller: ToolCaller,
        auth: Option<AuthContext>,
    ) -> Result<serde_json::Value, ToolInvocationError> {
        self.read_resource_in_request(uri, caller, auth, SpiiceServices::default())
            .await
    }

    /// [`Self::read_resource`] with a per-request service set merged onto
    /// the boot set, so request behaviors see the same values on both paths.
    ///
    /// # Errors
    ///
    /// As [`Self::read_resource`] and [`Self::ctx_for_request`]; a resource
    /// is JSON, so a request behavior that answers anything but
    /// [`ToolReply::Structured`] makes it an internal error.
    pub async fn read_resource_in_request(
        &self,
        uri: &str,
        caller: ToolCaller,
        auth: Option<AuthContext>,
        request: SpiiceServices,
    ) -> Result<serde_json::Value, ToolInvocationError> {
        let parsed = parse_resource_uri(uri).map_err(|err| err.into_invocation_error(uri))?;
        let auth =
            auth.ok_or_else(|| ToolInvocationError::NotAuthorized(parsed.scope_key().to_string()))?;
        let ctx = self.ctx_for_request(caller, &auth, request)?;
        let scope_key = parsed.scope_key();

        let terminal: TerminalDispatch<'_> = Box::new(move |call| {
            Box::pin(async move {
                dispatch_resource(parsed, call.ctx)
                    .await
                    .map(ToolReply::Structured)
            })
        });
        let reply = self
            .dispatch_through_behaviors(
                scope_key.to_string(),
                serde_json::json!({ "uri": uri }),
                ctx,
                terminal,
            )
            .await?;
        Ok(json_reply(scope_key, reply)?)
    }

    /// Read one host-served non-`proxiima://` resource URI
    /// ([`HostResources::read`]).
    ///
    /// # Errors
    ///
    /// Returns [`ToolInvocationError::NotAuthorized`] without an authenticated
    /// caller, [`ToolError::InvalidInput`] for a NUL byte in `uri`,
    /// [`ToolError::Other`] when any returned content entry carries a reserved
    /// (`proxiima://`) or invalid URI, or the host source's [`ToolError`].
    pub async fn read_host_resource(
        &self,
        uri: &str,
        caller: ToolCaller,
        auth: Option<AuthContext>,
    ) -> Result<Option<Vec<HostResourceContent>>, ToolInvocationError> {
        self.read_host_resource_in_request(uri, caller, auth, SpiiceServices::default())
            .await
    }

    /// [`Self::read_host_resource`] with a per-request service set merged onto
    /// the boot set.
    ///
    /// # Errors
    ///
    /// As [`Self::read_host_resource`] and [`Self::ctx_for_request`].
    pub async fn read_host_resource_in_request(
        &self,
        uri: &str,
        caller: ToolCaller,
        auth: Option<AuthContext>,
        request: SpiiceServices,
    ) -> Result<Option<Vec<HostResourceContent>>, ToolInvocationError> {
        if uri.contains('\0') {
            return Err(ToolError::InvalidInput(
                "resource URI must not contain NUL (U+0000)".to_string(),
            )
            .into());
        }
        let Some(source) = &self.host_resources else {
            return Ok(None);
        };
        // `Proxiima.ToolSurface.hostResourceSchemeAdmitted`.
        if classify_concrete_resource_uri(uri) != ResourceSchemeClass::HostDefined {
            return Ok(None);
        }
        let auth = auth.ok_or_else(|| ToolInvocationError::NotAuthorized(uri.to_owned()))?;
        let ctx = self.ctx_for_request(caller, &auth, request)?;
        let Some(contents) = source
            .read(uri, ctx)
            .await
            .map_err(ToolInvocationError::from)?
        else {
            return Ok(None);
        };
        for entry in &contents {
            if classify_concrete_resource_uri(entry.uri()) != ResourceSchemeClass::HostDefined {
                tracing::error!(
                    requested_uri = %uri,
                    content_uri = %entry.uri(),
                    "host resource content URI must be a valid non-proxiima:// RFC 3986 URI"
                );
                return Err(ToolError::Other(
                    "host resource content URI must be a valid non-proxiima:// RFC 3986 URI"
                        .to_owned(),
                )
                .into());
            }
        }
        Ok(Some(contents))
    }

    /// Run `terminal` inside the registry's `RequestBehavior` onion (scope
    /// gate first), as `call_tool` and `read_resource` do. `name` is the
    /// scope key the gate judges; `ctx` comes from [`Self::ctx_for_request`].
    ///
    /// # Errors
    ///
    /// A behavior's refusal or the terminal's error.
    pub async fn dispatch_through_behaviors<'a>(
        &'a self,
        name: String,
        args: serde_json::Value,
        ctx: ToolCtx,
        terminal: TerminalDispatch<'a>,
    ) -> Result<ToolReply, ToolInvocationError> {
        Next::new(self.registry().request_behaviors(), terminal)
            .run(ToolCall { name, args, ctx })
            .await
            .map_err(Into::into)
    }
}

/// What a `tools/call` name resolved to.
pub(crate) enum ToolTarget<'a> {
    Registry(&'a ToolDescriptor),
    Host(Box<HostTool>),
}

impl ToolTarget<'_> {
    /// Every registry tool declares an output schema; a host tool may not.
    const fn declares_output_schema(&self) -> bool {
        match self {
            Self::Registry(_) => true,
            Self::Host(tool) => tool.output_schema.is_some(),
        }
    }
}

/// A tool's own failure ([`ToolError::Failure`]) is a result the caller
/// reads, `isError: true` with the tool's text unchanged. Every other error
/// stays an error here, refused arguments too: the behaviors see a refusal,
/// and REST its status. Applied at the terminal, so the behaviors see the
/// failure as the reply it is.
fn tool_failure_as_reply(result: Result<ToolReply, ToolError>) -> Result<ToolReply, ToolError> {
    match result {
        Err(ToolError::Failure(text)) => Ok(ToolReply::Failure(vec![ToolContent::Text(text)])),
        other => other,
    }
}

/// The final reply of a tool call, checked where it leaves the behaviors: a
/// structured answer is a JSON object, and only a tool that declared no
/// output schema answers content or a structured failure, which a
/// schema-validating client could not check. A plain failure carries content
/// by definition and is not held to either.
fn checked_reply(
    tool: &str,
    declares_output_schema: bool,
    reply: ToolReply,
) -> Result<ToolReply, ToolError> {
    // `Proxiima.ToolSurface.replyWithOutputSchema`, and what follows from it:
    // `Proxiima.ToolSurface.an_output_schema_admits_structured_successes_and_plain_failures`.
    match &reply {
        ToolReply::Structured(output)
        | ToolReply::StructuredWithContent {
            structured: output, ..
        } if !output.is_object() => {
            tracing::error!(tool = %tool, "tool output after request behaviors must be a JSON object");
            Err(ToolError::Other("tool output must be a JSON object".into()))
        }
        ToolReply::Content(_) if declares_output_schema => {
            tracing::error!(tool = %tool, "a tool that declares an output schema must answer structured content");
            Err(ToolError::Other(
                "tool output must be structured content".into(),
            ))
        }
        ToolReply::StructuredFailure { .. } if declares_output_schema => {
            tracing::error!(tool = %tool, "a tool that declares an output schema must not answer a structured failure");
            Err(ToolError::Other(
                "a structured failure needs a tool without an output schema".into(),
            ))
        }
        ToolReply::Structured(_)
        | ToolReply::Content(_)
        | ToolReply::Failure(_)
        | ToolReply::StructuredFailure { .. } => Ok(reply),
        ToolReply::StructuredWithContent { content, .. } => {
            for block in content {
                let ToolContent::ResourceLink(link) = block else {
                    continue;
                };
                if let Some(reason) = resource_link_refusal(&link.uri, &link.name) {
                    tracing::error!(
                        tool = %tool,
                        uri = %link.uri,
                        reason,
                        "tool reply resource link is invalid"
                    );
                    return Err(ToolError::Other(reason.to_owned()));
                }
            }
            Ok(reply)
        }
    }
}

/// The JSON of a reply for a surface that carries nothing else (a resource
/// read, the REST surface, `CoreMcpTools`). A failure of one text block, the
/// shape [`tool_failure_as_reply`] builds, is that tool failure again, its
/// text unchanged.
fn json_reply(name: &str, reply: ToolReply) -> Result<serde_json::Value, ToolError> {
    let not_json = || {
        tracing::error!(tool = %name, "this surface carries JSON; the tool answered content");
        ToolError::Other("tool reply must be a JSON object".into())
    };
    match reply.into_structured() {
        Ok(value) => Ok(value),
        Err(ToolReply::Failure(content)) => match <[ToolContent; 1]>::try_from(content) {
            Ok([ToolContent::Text(text)]) => Err(ToolError::Failure(text)),
            _ => Err(not_json()),
        },
        Err(_) => Err(not_json()),
    }
}

fn host_tool_name_refusal(
    registry: &SpiiceRegistryFrozen,
    name: &str,
    served: &[HostTool],
) -> Option<&'static str> {
    // A host tool is flat: its palette key is `ScopeKey::Tool(name)`, and a
    // `ToolName` is what makes that so. The grammar has no `:`, so the name
    // is never the spelling of a `tool:action` leaf or a `resource:` key.
    if name.chars().count() > MAX_HOST_TOOL_NAME_CHARS
        || proxiima_core::ToolName::parse(name).is_err()
    {
        return Some("a host tool name is 1..=128 characters of [A-Za-z0-9_.-]");
    }
    if registry.list_mcp_tools().iter().any(|descriptor| {
        descriptor.name == name || proxiima_core::provider_safe_tool_name(descriptor.name) == name
    }) {
        return Some("a registry tool serves this name");
    }
    if served.iter().any(|tool| tool.name == name) {
        return Some("the host listed this name twice");
    }
    None
}

/// Reject NUL in the entire argument tree before behaviors or tool code.
/// `PostgreSQL` text cannot store U+0000, though JSON can encode it. Treat it
/// as the existing caller-input error instead of a later database fault.
/// Rejection preserves the request; silently stripping the character would
/// execute a different query. The same rule applies to object keys.
///
/// # Errors
///
/// [`ToolError::InvalidInput`] naming whether a value or a key held NUL, and
/// where: an RFC 6901 JSON Pointer into the arguments, JSON-quoted so a NUL
/// in a key prints as `\u0000` and cannot be confused with literal text.
pub fn reject_nul_in_args(args: &serde_json::Value) -> Result<(), ToolError> {
    fn child(pointer: &str, segment: &str) -> String {
        format!(
            "{pointer}/{}",
            segment.replace('~', "~0").replace('/', "~1")
        )
    }
    fn refused(what: &str, pointer: &str) -> ToolError {
        let quoted = serde_json::Value::String(pointer.to_owned()).to_string();
        ToolError::InvalidInput(format!("{what} must not contain NUL (U+0000): {quoted}"))
    }
    // An explicit worklist keeps the validator stack-safe independently of
    // serde_json's parser depth limit, including direct host callers.
    let mut stack = vec![(args, String::new())];
    while let Some((value, pointer)) = stack.pop() {
        match value {
            serde_json::Value::String(text) => {
                if text.contains('\0') {
                    return Err(refused("arguments", &pointer));
                }
            }
            serde_json::Value::Array(items) => stack.extend(
                items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| (item, child(&pointer, &index.to_string()))),
            ),
            serde_json::Value::Object(map) => {
                for (key, item) in map {
                    let at = child(&pointer, key);
                    if key.contains('\0') {
                        return Err(refused("argument names", &at));
                    }
                    stack.push((item, at));
                }
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            }
        }
    }
    Ok(())
}

async fn dispatch_resource(
    parsed: ParsedResource,
    ctx: ToolCtx,
) -> Result<serde_json::Value, ToolError> {
    match parsed {
        ParsedResource::Schemas(args) => resource_output_value(list_schemas(ctx, args).await?),
        ParsedResource::Schema {
            schema_id,
            schema_version,
        } => resource_output_value(get_schema(ctx, &schema_id, schema_version).await?),
        ParsedResource::Tools(args) => {
            resource_output_value(list_substrate_tools(ctx, args).await?)
        }
        ParsedResource::Graph(args) => resource_output_value(get_graph(ctx, args).await?),
        ParsedResource::Memory(args) => resource_output_value(get_memory(ctx, args).await?),
        ParsedResource::Memories(args) => resource_output_value(get_memories(ctx, args).await?),
        ParsedResource::Conversation(args) => {
            resource_output_value(get_conversation(ctx, args).await?)
        }
        ParsedResource::MemoryCounts(args) => {
            resource_output_value(memory_counts(ctx, args).await?)
        }
        ParsedResource::MemoryRetractedGrounds(args) => {
            resource_output_value(retracted_grounds(ctx, args).await?)
        }
        ParsedResource::MemoryForgotten(args) => resource_output_value(forgotten(ctx, args).await?),
        ParsedResource::MemoryImpact(args) => {
            resource_output_value(memory_impact(ctx, args).await?)
        }
        ParsedResource::MemoryWhy(args) => resource_output_value(memory_why(ctx, args).await?),
        ParsedResource::MemoryLineage(args) => {
            resource_output_value(walk_memory_lineage(ctx, args).await?)
        }
        ParsedResource::Goals(args) => resource_output_value(list_goals(ctx, args).await?),
        ParsedResource::Goal(reference) => resource_output_value(get_goal(ctx, &reference).await?),
        ParsedResource::GoalSurroundings(args) => {
            resource_output_value(goal_surroundings(ctx, args).await?)
        }
        ParsedResource::GoalVersions(args) => {
            resource_output_value(goal_versions(ctx, args).await?)
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ToolInvocationError {
    #[error("tool not authorized: {0}")]
    NotAuthorized(String),
    #[error("tool not found: {0}")]
    ToolNotFound(String),
    #[error("tool error: {0}")]
    Tool(ToolError),
}

impl From<ToolError> for ToolInvocationError {
    fn from(err: ToolError) -> Self {
        match err {
            ToolError::NotAuthorized(tool) => Self::NotAuthorized(tool),
            err => Self::Tool(err),
        }
    }
}

impl ToolInvocationError {
    #[must_use]
    pub fn kind(&self) -> ToolErrorKind {
        match self {
            Self::NotAuthorized(_) => ToolErrorKind::InvalidRequest,
            Self::ToolNotFound(_) => ToolErrorKind::InvalidInput,
            Self::Tool(inner) => inner.kind(),
        }
    }
}

/// Why a `proxiima://` URI failed to parse into a resource read. Each
/// failure keeps its shape instead of collapsing into a generic "unknown
/// resource": an unmatched path is a JSON-RPC `resource_not_found`, while
/// a bad or missing query parameter on a known template is an
/// `invalid_params` naming the parameter.
#[derive(Debug, PartialEq, Eq)]
enum ResourceUriError {
    /// The URI matches no resource template.
    UnknownPath,
    /// A query pair without a `=` separator.
    MalformedQueryPair { pair: String },
    /// A required query parameter is absent or empty.
    MissingParam { param: &'static str },
    /// A query parameter failed to parse.
    InvalidParam {
        param: String,
        value: String,
        expected: String,
    },
    /// The query as a whole does not fit the resource's arguments (a
    /// repeated parameter, or one the path already supplies).
    InvalidQuery(String),
}

impl std::fmt::Display for ResourceUriError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for ResourceUriError {}

/// Lets core's argument types report their own deserialization failures
/// (a repeated field) through the resource error.
impl serde::de::Error for ResourceUriError {
    fn custom<T: std::fmt::Display>(message: T) -> Self {
        Self::InvalidQuery(message.to_string())
    }
}

impl ResourceUriError {
    fn into_invocation_error(self, uri: &str) -> ToolInvocationError {
        let invalid = |message: String| ToolInvocationError::Tool(ToolError::InvalidInput(message));
        match self {
            Self::UnknownPath => ToolInvocationError::ToolNotFound(uri.to_string()),
            Self::MalformedQueryPair { pair } => invalid(format!(
                "resource {uri}: malformed query parameter '{pair}': expected key=value"
            )),
            Self::MissingParam { param } => invalid(format!(
                "resource {uri}: missing required parameter `{param}`"
            )),
            Self::InvalidParam {
                param,
                value,
                expected,
            } => invalid(format!(
                "resource {uri}: invalid parameter `{param}`: expected {expected}, got '{value}'"
            )),
            Self::InvalidQuery(reason) => {
                invalid(format!("resource {uri}: invalid query: {reason}"))
            }
        }
    }
}

#[derive(Debug)]
enum ParsedResource {
    Schemas(ListSchemasArgs),
    Schema {
        schema_id: String,
        schema_version: u32,
    },
    Tools(ListSubstrateToolsArgs),
    Graph(GetGraphArgs),
    Memory(GetMemoryArgs),
    Memories(GetMemoriesArgs),
    Conversation(ConversationArgs),
    MemoryCounts(MemoryCountsArgs),
    MemoryRetractedGrounds(RetractedGroundsArgs),
    MemoryForgotten(ForgottenArgs),
    MemoryImpact(MemoryImpactArgs),
    MemoryWhy(MemoryWhyArgs),
    MemoryLineage(WalkMemoryLineageArgs),
    Goals(ListGoalsArgs),
    Goal(String),
    GoalSurroundings(GoalSurroundingsArgs),
    GoalVersions(GoalVersionsArgs),
}

impl ParsedResource {
    const fn scope_key(&self) -> &'static str {
        match self {
            Self::Schemas(_) => protocol_resource::SCHEMAS,
            Self::Schema { .. } => protocol_resource::SCHEMA,
            Self::Tools(_) => protocol_resource::TOOLS,
            Self::Graph(_) => protocol_resource::GRAPH,
            Self::Memory(_) => protocol_resource::MEMORY,
            Self::Memories(_) => protocol_resource::MEMORIES,
            Self::Conversation(_) => protocol_resource::CONVERSATION,
            Self::MemoryCounts(_) => protocol_resource::MEMORY_COUNTS,
            Self::MemoryRetractedGrounds(_) => protocol_resource::MEMORY_RETRACTED_GROUNDS,
            Self::MemoryForgotten(_) => protocol_resource::MEMORY_FORGOTTEN,
            Self::MemoryImpact(_) => protocol_resource::MEMORY_IMPACT,
            Self::MemoryWhy(_) => protocol_resource::MEMORY_WHY,
            Self::MemoryLineage(_) => protocol_resource::MEMORY_LINEAGE,
            Self::Goals(_) => protocol_resource::GOALS,
            Self::Goal(_) => protocol_resource::GOAL,
            Self::GoalSurroundings(_) => protocol_resource::GOAL_SURROUNDINGS,
            Self::GoalVersions(_) => protocol_resource::GOAL_VERSIONS,
        }
    }
}

/// The dispatch paths, read out of spiice #0's declaration at compile time.
///
/// A `match` arm needs a constant, so the paths are named here — but each
/// name is a projection of the same `ResourceContract` that supplies the
/// advertised URI template and the palette key, not a second table that has
/// to be kept in step with them.
mod resource_path {
    use super::{core_resource, protocol_resource};

    pub const SCHEMAS: &str = core_resource(protocol_resource::SCHEMAS).path;
    pub const SCHEMA: &str = core_resource(protocol_resource::SCHEMA).path;
    pub const TOOLS: &str = core_resource(protocol_resource::TOOLS).path;
    pub const GRAPH: &str = core_resource(protocol_resource::GRAPH).path;
    pub const MEMORIES: &str = core_resource(protocol_resource::MEMORIES).path;
    pub const CONVERSATION: &str = core_resource(protocol_resource::CONVERSATION).path;
    /// The segment after [`MEMORIES`] that names the counts resource, which
    /// shares its path key; pinned to the contract's template by
    /// `memory_counts_tail_is_the_contract_template`.
    pub const MEMORY_COUNTS_TAIL: &str = "counts";
    /// The segment after [`MEMORIES`] that names the retracted-grounds
    /// resource; pinned to the contract's template by
    /// `memory_retracted_grounds_tail_is_the_contract_template`.
    pub const MEMORY_RETRACTED_GROUNDS_TAIL: &str = "retracted-grounds";
    /// The segment after [`MEMORIES`] that names the forgotten resource; pinned
    /// to the contract's template by `memory_forgotten_tail_is_the_contract_template`.
    pub const MEMORY_FORGOTTEN_TAIL: &str = "forgotten";
    pub const MEMORY: &str = core_resource(protocol_resource::MEMORY).path;
    pub const GOALS: &str = core_resource(protocol_resource::GOALS).path;
    pub const GOAL: &str = core_resource(protocol_resource::GOAL).path;

    /// Everything after `<declared path>/`, or `None` when `path` is not
    /// that resource. The id-bearing resources match by prefix rather than
    /// by equality, and a declared `path` is a path — the separator belongs
    /// to the parser, not to the declaration.
    pub fn tail<'a>(path: &'a str, resource: &str) -> Option<&'a str> {
        path.strip_prefix(resource)
            .and_then(|rest| rest.strip_prefix('/'))
    }
}

/// What a caller with no role in the owner its request names is answered to a read of `uri`,
/// without asking the engine: the memory a read names is not found (as for a memory the caller
/// may not see), and any other resource is not authorized.
pub(crate) fn unreadable_resource_error(uri: &str) -> ToolInvocationError {
    match parse_resource_uri(uri) {
        Ok(ParsedResource::Memory(args)) => {
            ToolInvocationError::Tool(ToolError::memory_not_found(args.memory))
        }
        Ok(parsed) => ToolInvocationError::NotAuthorized(parsed.scope_key().to_string()),
        Err(err) => err.into_invocation_error(uri),
    }
}

fn parse_resource_uri(uri: &str) -> Result<ParsedResource, ResourceUriError> {
    let rest = uri
        .strip_prefix("proxiima://")
        .ok_or(ResourceUriError::UnknownPath)?;
    let (path, query) = rest
        .split_once('?')
        .map_or((rest, None), |(path, query)| (path, Some(query)));
    let decoded = parse_query(query)?;
    let query: Vec<(&str, &str)> = decoded
        .iter()
        .map(|(key, value)| (&**key, &**value))
        .collect();

    match path {
        resource_path::SCHEMAS => Ok(ParsedResource::Schemas(ListSchemasArgs {
            kind: query_parse(
                &query,
                "kind",
                "Fact, Abstraction, Perspective, Goal, or CitedObject",
            )?,
        })),
        resource_path::TOOLS => Ok(ParsedResource::Tools(ListSubstrateToolsArgs {})),
        resource_path::GRAPH => Ok(ParsedResource::Graph(GetGraphArgs {})),
        resource_path::MEMORIES => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct BatchQuery {
                ids: Option<String>,
                #[serde(default)]
                version: VersionSelector,
            }

            let BatchQuery { ids, version } = query_args_with_id(None, &query)?;
            let ids = ids
                .filter(|ids| !ids.is_empty())
                .ok_or(ResourceUriError::MissingParam { param: "ids" })?;
            Ok(ParsedResource::Memories(GetMemoriesArgs {
                memories: ids.split(',').map(ToOwned::to_owned).collect(),
                version,
            }))
        }
        path if resource_path::tail(path, resource_path::MEMORIES)
            == Some(resource_path::MEMORY_COUNTS_TAIL) =>
        {
            query_args_with_id(None, &query).map(ParsedResource::MemoryCounts)
        }
        path if resource_path::tail(path, resource_path::MEMORIES)
            == Some(resource_path::MEMORY_RETRACTED_GROUNDS_TAIL) =>
        {
            query_args_with_id(None, &query).map(ParsedResource::MemoryRetractedGrounds)
        }
        path if resource_path::tail(path, resource_path::MEMORIES)
            == Some(resource_path::MEMORY_FORGOTTEN_TAIL) =>
        {
            query_args_with_id(None, &query).map(ParsedResource::MemoryForgotten)
        }
        resource_path::GOALS => query_args_with_id(None, &query).map(ParsedResource::Goals),
        resource_path::CONVERSATION => {
            query_args_with_id(None, &query).map(ParsedResource::Conversation)
        }
        path => parse_id_resource(path, &query),
    }
}

/// The resources whose path carries an id after `<declared path>/`.
fn parse_id_resource(
    path: &str,
    query: &[(&str, &str)],
) -> Result<ParsedResource, ResourceUriError> {
    // A schema id carries its own `/` separators (`core/note`), so the
    // version is split off the END of the tail, not the start.
    if let Some(tail) = resource_path::tail(path, resource_path::SCHEMA) {
        let (schema_id, version) = tail
            .rsplit_once('/')
            .ok_or(ResourceUriError::MissingParam {
                param: "schema_version",
            })?;
        if schema_id.is_empty() {
            return Err(ResourceUriError::UnknownPath);
        }
        let schema_version =
            version
                .parse::<u32>()
                .map_err(|_| ResourceUriError::InvalidParam {
                    param: "schema_version".into(),
                    value: version.to_string(),
                    expected: "a non-negative integer".into(),
                })?;
        return Ok(ParsedResource::Schema {
            schema_id: schema_id.to_string(),
            schema_version,
        });
    }
    if let Some(rest) = resource_path::tail(path, resource_path::MEMORY) {
        return parse_memory_resource_path(rest, query);
    }
    if let Some(id) = resource_path::tail(path, resource_path::GOAL) {
        return match id.split_once('/') {
            None if !id.is_empty() => Ok(ParsedResource::Goal(id.to_string())),
            Some((goal, "surroundings")) if !goal.is_empty() => {
                parse_goal_surroundings(goal, query).map(ParsedResource::GoalSurroundings)
            }
            Some((goal, "versions")) if !goal.is_empty() => {
                query_args("goal", goal, query).map(ParsedResource::GoalVersions)
            }
            _ => Err(ResourceUriError::UnknownPath),
        };
    }
    Err(ResourceUriError::UnknownPath)
}

/// Surroundings always read the head. Accept an explicit `version=head`
/// without passing a choice of version to the walk.
fn parse_goal_surroundings(
    goal: &str,
    query: &[(&str, &str)],
) -> Result<GoalSurroundingsArgs, ResourceUriError> {
    let mut args = Vec::new();
    let mut head = false;
    for &(key, value) in query {
        match (key, value) {
            ("version", _) if head => {
                return Err(ResourceUriError::InvalidQuery(
                    "duplicate field `version`".into(),
                ));
            }
            ("version", "head") => head = true,
            ("version", _) => return Err(QueryValue { key, value }.invalid("`head`")),
            pair => args.push(pair),
        }
    }
    query_args("goal", goal, &args)
}

/// `rest` is the path after `<memory path>/`.
fn parse_memory_resource_path(
    rest: &str,
    query: &[(&str, &str)],
) -> Result<ParsedResource, ResourceUriError> {
    if let Some(id) = rest.strip_suffix("/impact") {
        if id.is_empty() || id.contains('/') {
            return Err(ResourceUriError::UnknownPath);
        }
        return query_args("memory", id, query).map(ParsedResource::MemoryImpact);
    }
    if let Some(id) = rest.strip_suffix("/why") {
        if id.is_empty() || id.contains('/') {
            return Err(ResourceUriError::UnknownPath);
        }
        return query_args("memory", id, query).map(ParsedResource::MemoryWhy);
    }
    if let Some(id) = rest.strip_suffix("/lineage") {
        if id.is_empty() || id.contains('/') {
            return Err(ResourceUriError::UnknownPath);
        }
        return query_args("memory", id, query).map(ParsedResource::MemoryLineage);
    }
    if rest.is_empty() || rest.contains('/') {
        return Err(ResourceUriError::UnknownPath);
    }
    query_args("memory", rest, query).map(ParsedResource::Memory)
}

/// One query pair, percent-decoded.
type QueryPair<'a> = (Cow<'a, str>, Cow<'a, str>);

/// The query's pairs, split on `&` and `=` as written and then percent-decoded
/// once, so an encoded separator is part of the value that holds it.
fn parse_query(query: Option<&str>) -> Result<Vec<QueryPair<'_>>, ResourceUriError> {
    let Some(query) = query else {
        return Ok(Vec::new());
    };
    if query.is_empty() {
        return Ok(Vec::new());
    }
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) =
                pair.split_once('=')
                    .ok_or_else(|| ResourceUriError::MalformedQueryPair {
                        pair: pair.to_string(),
                    })?;
            let decode = |raw| {
                percent_decode(raw).ok_or_else(|| ResourceUriError::InvalidParam {
                    param: key.into(),
                    value: value.to_string(),
                    expected: "percent-encoded UTF-8 without NUL".into(),
                })
            };
            Ok((decode(key)?, decode(value)?))
        })
        .collect()
}

/// `raw` with every `%XX` replaced by its byte; `+` stays `+`. `None` for a
/// `%` without two hex digits, and for bytes that are no UTF-8 or hold NUL,
/// which no stored text can hold.
fn percent_decode(raw: &str) -> Option<Cow<'_, str>> {
    let decoded = if raw.contains('%') {
        let mut bytes = raw.bytes();
        let mut out = Vec::with_capacity(raw.len());
        while let Some(byte) = bytes.next() {
            if byte != b'%' {
                out.push(byte);
                continue;
            }
            let mut digit = || char::from(bytes.next()?).to_digit(16);
            out.push(u8::try_from(digit()? * 16 + digit()?).ok()?);
        }
        Cow::Owned(String::from_utf8(out).ok()?)
    } else {
        Cow::Borrowed(raw)
    };
    (!decoded.contains('\0')).then_some(decoded)
}

fn query_value<'a>(query: &'a [(&str, &str)], key: &str) -> Option<&'a str> {
    query
        .iter()
        .find_map(|(candidate, value)| (*candidate == key).then_some(*value))
}

fn query_parse<T>(
    query: &[(&str, &str)],
    key: &'static str,
    expected: &'static str,
) -> Result<Option<T>, ResourceUriError>
where
    T: std::str::FromStr,
{
    query_value(query, key).map_or(Ok(None), |value| {
        value
            .parse::<T>()
            .map(Some)
            .map_err(|_| ResourceUriError::InvalidParam {
                param: key.into(),
                value: value.to_string(),
                expected: expected.into(),
            })
    })
}

/// The arguments of an id-bearing resource: its id from the path, then the query
/// pairs, deserialized into core's own argument type. Core owns the fields,
/// their defaults and enum spellings, so `resources/read` and `tools/call`
/// cannot disagree about any of them.
fn query_args<T: serde::de::DeserializeOwned>(
    id_key: &'static str,
    id: &str,
    query: &[(&str, &str)],
) -> Result<T, ResourceUriError> {
    query_args_with_id(Some((id_key, id)), query)
}

/// Deserialize a resource's optional path id plus query pairs directly into
/// core's own argument type so unknown fields and enum spellings share one
/// boundary.
fn query_args_with_id<T: serde::de::DeserializeOwned>(
    id: Option<(&'static str, &str)>,
    query: &[(&str, &str)],
) -> Result<T, ResourceUriError> {
    let pairs = id
        .into_iter()
        .chain(query.iter().copied())
        .map(|(key, value)| (key, QueryValue { key, value }));
    T::deserialize(serde::de::value::MapDeserializer::new(pairs))
}

/// One query value, read as the type the field asks for: a number is parsed,
/// a boolean is `true` or `false`, an enum names one of its variants. A value
/// of the wrong shape is an [`ResourceUriError::InvalidParam`] naming the
/// parameter, as every other bad parameter is.
struct QueryValue<'a> {
    key: &'a str,
    value: &'a str,
}

impl QueryValue<'_> {
    fn invalid(&self, expected: impl Into<String>) -> ResourceUriError {
        ResourceUriError::InvalidParam {
            param: self.key.to_owned(),
            value: self.value.to_owned(),
            expected: expected.into(),
        }
    }
}

impl serde::de::IntoDeserializer<'_, ResourceUriError> for QueryValue<'_> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

impl<'de> serde::de::Deserializer<'de> for QueryValue<'_> {
    type Error = ResourceUriError;

    fn deserialize_any<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_str(self.value)
    }

    fn deserialize_u8<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let number = self
            .value
            .parse()
            .map_err(|_| self.invalid("an integer from 0 through 255"))?;
        visitor.visit_u8(number)
    }

    fn deserialize_u32<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        let number = self
            .value
            .parse()
            .map_err(|_| self.invalid("a non-negative integer"))?;
        visitor.visit_u32(number)
    }

    fn deserialize_bool<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self.value {
            "true" => visitor.visit_bool(true),
            "false" => visitor.visit_bool(false),
            _ => Err(self.invalid("`true` or `false`")),
        }
    }

    fn deserialize_option<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_some(self)
    }

    fn deserialize_enum<V: serde::de::Visitor<'de>>(
        self,
        _name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        if !variants.contains(&self.value) {
            return Err(self.invalid(format!("one of {}", variants.join(", "))));
        }
        visitor.visit_enum(serde::de::IntoDeserializer::into_deserializer(self.value))
    }

    serde::forward_to_deserialize_any! {
        i8 i16 i32 i64 i128 u16 u64 u128 f32 f64 char str string bytes
        byte_buf unit unit_struct newtype_struct seq tuple tuple_struct map
        struct identifier ignored_any
    }
}

fn resource_output_value<T>(output: T) -> Result<serde_json::Value, ToolError>
where
    T: Serialize,
{
    serde_json::to_value(output)
        .map_err(|err| ToolError::Other(format!("serialize resource output: {err}")))
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
