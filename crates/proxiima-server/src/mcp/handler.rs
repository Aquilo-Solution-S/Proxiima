//! rmcp dynamic tool projection.
//!
//! The SDK exposes dynamic tools through direct
//! `ServerHandler::list_tools` / `call_tool` overrides. This adapter
//! projects the frozen build-time `SpiiceRegistry` tool descriptors
//! into MCP tool metadata at request time.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use proxiima_core::catalog::core_tools::{MemorySpacesTool, RememberTool};
use proxiima_core::catalog::{
    ResourceLink, ToolAnnotations, ToolContent, ToolDescriptor, ToolDescriptorView, ToolEffect,
    ToolErrorKind, ToolReply, all_core_resources, core_action_meta, mcp_wire_output_schema,
    normalize_mcp_output_schema, provider_safe_tool_name, tool_name_matches,
};
use proxiima_core::error::ProtocolError;
use proxiima_core::{
    MemoryId, SpiiceRegistryFrozen, UNKNOWN_OPERATOR_LABEL, resolve_operator_label,
};
use proxiima_core::{ToolCaller, ToolCtx, ToolError};
use rmcp::ServerHandler;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
    DiscoverResult, ErrorData, Implementation, InitializeRequestParams, InitializeResult,
    JsonObject, ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, MetaObject,
    PaginatedRequestParams, ProgressNotificationParam, ProgressToken, ProtocolVersion,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, ResourceTemplate, ServerCapabilities, ServerConfig, SubscriptionFilter, Tool,
};
use rmcp::service::{MaybeSendFuture, Peer, RequestContext, RoleServer, SubscriptionContext};

use crate::selfdoc;

/// Product name reported to MCP clients on `initialize`.
const SERVER_NAME: &str = "proxiima";

/// `Proxiima.Transport.maxMcpRevision`; rmcp would otherwise admit every revision it knows.
const MAX_PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::V_2026_07_28;

/// SEP-2549 freshness of every list result, in milliseconds. Each list is
/// projected from the caller's token scope, so a grant or revocation must
/// show on the next list rather than after a cache expires.
const LIST_TTL_MS: u64 = proxiima_core::ledger!(Proxiima.Transport.listTtlMilliseconds);

/// SEP-2549 cache scope of every list result: per-caller, for the same
/// reason as [`LIST_TTL_MS`], so no shared cache may serve it to another
/// token.
const LIST_CACHE_SCOPE: CacheScope = CacheScope::Private;

use crate::auth::AuthContext;
use crate::host_resources::{
    HostResource, HostResourceBody, HostResourceContent, HostResourceTemplate,
    is_reserved_resource_uri,
};
use crate::host_tools::HostTool;
use crate::server::{ToolHost, ToolInvocationError};
use proxiima_core::{CapabilitySet, KeyDeclaration, OwnerAccess, ResourceKey, ScopeKey, ToolName};

#[derive(Clone, Debug)]
pub struct DynamicHandler {
    pub server: ToolHost,
    /// Interval of the `notifications/progress` heartbeat a running tool
    /// call sends when its request carries a progress token.
    pub progress_heartbeat: Duration,
}

impl DynamicHandler {
    /// A handler over `server` with [`crate::DEFAULT_PROGRESS_HEARTBEAT`].
    #[must_use]
    pub const fn new(server: ToolHost) -> Self {
        Self {
            server,
            progress_heartbeat: crate::DEFAULT_PROGRESS_HEARTBEAT,
        }
    }

    /// Set the progress heartbeat interval. The stock transport uses
    /// [`crate::McpTransportConfig::progress_heartbeat`].
    #[must_use]
    pub const fn with_progress_heartbeat(mut self, interval: Duration) -> Self {
        self.progress_heartbeat = interval;
        self
    }

    /// The ordinary tool call, answering also the key the scope gate judged
    /// it by ([`ToolCtx::judged`](proxiima_core::ToolCtx::judged)), after
    /// success or refusal. `None` when the request failed before its context
    /// existed or the gate derived no key.
    ///
    /// `Ok` is not success: a tool's failure and a refusal the caller can
    /// correct (`Proxiima.ToolSurface.callFailureAnswer`) are results with
    /// `is_error` set.
    ///
    /// # Errors
    ///
    /// The result holds the same errors as [`ServerHandler::call_tool`].
    pub fn call_tool_observed(
        &self,
        request: CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> impl Future<Output = (Option<ScopeKey>, Result<CallToolResponse, ErrorData>)>
    + MaybeSendFuture
    + use<> {
        let server = self.server.clone();
        let auth = auth_context(context);
        let (client_name, client_version) = peer_implementation(context);
        let request_services = request_services(&self.server, context);
        let heartbeat = context
            .meta
            .get_progress_token()
            .map(|token| (token, context.peer.clone(), self.progress_heartbeat));
        Box::pin(async move {
            let request_services = match request_services {
                Ok(services) => services,
                Err(err) => return (None, Err(err)),
            };
            let request_name = request.name.to_string();
            let mut args = request
                .arguments
                .map_or_else(|| serde_json::json!({}), serde_json::Value::Object);
            let error_auth = auth.clone();
            let call = async {
                let unresolved = |err| {
                    let auth = error_auth.as_ref();
                    tool_invocation_error_to_error_data(server.registry(), err, auth)
                };
                let Some(auth) = auth else {
                    let name = canonical_tool_name(&server, &request_name)
                        .unwrap_or_else(|| request_name.clone());
                    let err = ToolInvocationError::NotAuthorized(name);
                    return (None, Err(unresolved(err)));
                };
                let target = match server.resolve_tool(&auth, &request_name).await {
                    Ok(target) => target,
                    Err(err) => return (None, Err(unresolved(err))),
                };
                let caller =
                    match author_from_args(&args, Some(&auth), &client_name, &client_version) {
                        Ok(caller) => caller,
                        Err(err) => {
                            let auth = error_auth.as_ref();
                            return (None, failed_call(server.registry(), err.into(), auth));
                        }
                    };
                strip_call_context_args(&mut args);
                let (judged, reply) = server
                    .call_resolved(target, args, caller, auth, request_services)
                    .await;
                let outcome = match reply {
                    Ok(reply) => wire_reply(&request_name, reply),
                    Err(err) => failed_call(server.registry(), err, error_auth.as_ref()),
                };
                (judged, outcome)
            };
            let (judged, outcome) = with_progress_heartbeat(Box::pin(call), heartbeat).await;
            (judged, outcome.map(Into::into))
        })
    }

    /// [`ServerHandler::get_info`] plus `instructions` generated from the
    /// caller's admitted surface (exact token keys, deployment surface, and
    /// request behaviors' `visible`), the surface `list_tools`
    /// advertises, followed by the host's own contribution
    /// ([`HostTools::instructions`](crate::HostTools::instructions)). A
    /// `memory`-profile deployment thus omits guidance for tools it does not
    /// expose.
    fn info_for<'a>(
        &'a self,
        context: &RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ServerConfig, ErrorData>> + MaybeSendFuture + use<'a> {
        let auth = auth_context(context);
        let listing = listing_ctx(&self.server, auth.as_ref(), context);
        async move {
            let generated = {
                let ctx = listing?;
                let caller = Caller::listing(auth.as_ref(), ctx.as_ref());
                selfdoc::build_instructions(
                    &advertised_tool_ids(self.server.registry(), caller),
                    &advertised_resource_scope_keys(auth.as_ref()),
                )
            };
            let host = match &auth {
                Some(auth) => self.server.host_instructions(auth).await,
                None => None,
            };
            let mut info = self.get_info();
            info.instructions = selfdoc::compose_instructions(&generated, host.as_deref());
            Ok(info)
        }
    }
}

/// Canonical ids of the tools a listing shows `caller`, and the scope key of
/// each core dispatcher action it may run. The filters `list_tools` applies,
/// so self-documentation never references a tool or an action the caller
/// cannot see.
pub(crate) fn advertised_tool_ids(
    registry: &SpiiceRegistryFrozen,
    caller: Caller<'_>,
) -> BTreeSet<&'static str> {
    let mut ids = BTreeSet::new();
    for descriptor in registry
        .list_mcp_tools()
        .iter()
        .filter(|descriptor| tool_allowed_for_auth(caller, descriptor))
    {
        ids.insert(descriptor.name);
        ids.extend(
            descriptor
                .actions()
                .filter(|(action, _)| action_allowed_for_auth(caller, descriptor, action))
                .filter_map(|(action, _)| core_action_meta(descriptor.name, action))
                .map(|meta| meta.scope_key),
        );
    }
    ids
}

/// The tool context request behaviors judge one listing with: the caller's
/// own, built as [`ToolHost::read_resource_in_request`] builds its. `None`
/// without an authenticated caller, which a release build lists nothing to.
fn listing_ctx(
    server: &ToolHost,
    auth: Option<&AuthContext>,
    context: &RequestContext<RoleServer>,
) -> Result<Option<ToolCtx>, ErrorData> {
    let Some(auth) = auth else {
        return Ok(None);
    };
    let (client_name, client_version) = peer_implementation(context);
    let author = author_from_ctx(Some(auth), &client_name, &client_version);
    let request = request_services(server, context)?;
    server
        .ctx_for_request(author, auth, request)
        .map(Some)
        .map_err(|err| mcp_tool_error_to_error_data(&err))
}

impl ServerHandler for DynamicHandler {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        info.capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .build();
        if self.server.tool_list_notifier().is_some()
            && let Some(tools) = info.capabilities.tools.as_mut()
        {
            tools.list_changed = Some(true);
        }
        // NOT `Implementation::from_build_env()`: those `env!` macros expand
        // against rmcp's own manifest, so every Proxiima deployment introduced
        // itself as `rmcp 2.2.0` and no client or operator could tell which
        // release they were talking to.
        info.server_info = Implementation::new(SERVER_NAME, proxiima_core::RELEASE_VERSION);
        info
    }

    /// Every revision rmcp knows up to `2026-07-28` (`MAX_PROTOCOL_VERSION`).
    /// This bounds what `initialize` may agree to, what a per-request
    /// version may name, and what `server/discover` advertises. A host
    /// wrapping this handler in its own `ServerHandler` delegates here (and
    /// to `discover`, `accepted_subscription_filter` and `listen`), or rmcp's
    /// defaults apply instead.
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::known_up_to(&MAX_PROTOCOL_VERSION))
    }

    /// The `initialize` handshake (revisions up to `2025-11-25`), answered
    /// with per-caller instructions (`info_for`). Mirrors the SDK
    /// default's `set_peer_info` bookkeeping, and registers the session
    /// with the tool-list notifier when one is attached.
    fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<InitializeResult, ErrorData>> + MaybeSendFuture + '_ {
        if context.peer.peer_info().is_none() {
            context.peer.set_peer_info(request);
        }
        // `Proxiima.ToolSurface.listChangeListeners`.
        if let (Some(notifier), Some(auth)) =
            (self.server.tool_list_notifier(), auth_context(&context))
        {
            notifier.register_session(auth.owner, context.peer.clone());
        }
        self.info_for(&context)
    }

    /// `server/discover`, which replaces the handshake from `2026-07-28`:
    /// the same per-caller instructions `initialize` returns, never cached
    /// across callers (rmcp sets `ttlMs: 0`, `cacheScope: private`).
    fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<DiscoverResult, ErrorData>> + MaybeSendFuture + '_ {
        let info = self.info_for(&context);
        async move {
            Ok(DiscoverResult::from_server_info(
                self.supported_protocol_versions().into_owned(),
                info.await?,
            ))
        }
    }

    /// `subscriptions/listen` (`2026-07-28`) carries `toolsListChanged` and
    /// nothing else, and only with a tool-list notifier attached.
    fn accepted_subscription_filter(
        &self,
        _requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        self.server
            .tool_list_notifier()
            .map(|_| SubscriptionFilter::builder().tools_list_changed().build())
    }

    /// Holds one accepted subscription under the caller's owner until the
    /// client ends it.
    fn listen(
        &self,
        context: SubscriptionContext,
    ) -> impl Future<Output = Result<(), ErrorData>> + MaybeSendFuture + '_ {
        let registration = match (
            self.server.tool_list_notifier(),
            auth_context(context.request_context()),
        ) {
            (Some(notifier), Some(auth)) if context.accepted().tools_list_changed == Some(true) => {
                Some(notifier.register_subscription(auth.owner, context.sink().clone()))
            }
            _ => None,
        };
        async move {
            context.cancelled().await;
            drop(registration);
            Ok(())
        }
    }

    fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourcesResult, ErrorData>> + MaybeSendFuture + '_ {
        let auth = auth_context(&context);
        let server = self.server.clone();
        async move {
            let resource = Resource::new(selfdoc::HOW_TO_URI, selfdoc::HOW_TO_NAME)
                .with_title(selfdoc::HOW_TO_TITLE)
                .with_description(selfdoc::HOW_TO_DESCRIPTION)
                .with_mime_type(selfdoc::HOW_TO_MIME);
            let mut resources = Vec::new();
            if how_to_allowed_for_auth(auth.as_ref()) {
                resources.push(resource);
            }
            resources.extend(
                all_core_resources()
                    .filter(|resource| {
                        !resource.is_template && resource_allowed_for_auth(auth.as_ref(), resource)
                    })
                    .map(raw_resource_from_meta),
            );
            if let Some(auth) = &auth {
                let host_resources = server
                    .host_resources_for(auth)
                    .await
                    .map_err(|err| mcp_tool_error_to_error_data(&err))?;
                resources.extend(host_resources.into_iter().map(host_resource_entry));
            }
            Ok(ListResourcesResult::with_all_items(resources)
                .with_ttl_ms(LIST_TTL_MS)
                .with_cache_scope(LIST_CACHE_SCOPE))
        }
    }

    fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourceTemplatesResult, ErrorData>> + MaybeSendFuture + '_
    {
        let auth = auth_context(&context);
        let server = self.server.clone();
        async move {
            let mut resource_templates: Vec<ResourceTemplate> = all_core_resources()
                .filter(|resource| {
                    resource.is_template && resource_allowed_for_auth(auth.as_ref(), resource)
                })
                .map(raw_resource_template_from_meta)
                .collect();
            if let Some(auth) = &auth {
                let host_templates = server
                    .host_resource_templates_for(auth)
                    .await
                    .map_err(|err| mcp_tool_error_to_error_data(&err))?;
                resource_templates
                    .extend(host_templates.into_iter().map(host_resource_template_entry));
            }
            Ok(
                ListResourceTemplatesResult::with_all_items(resource_templates)
                    .with_ttl_ms(LIST_TTL_MS)
                    .with_cache_scope(LIST_CACHE_SCOPE),
            )
        }
    }

    /// Answers are always [`ReadResourceResponse::Complete`]. rmcp 3 widened
    /// this return type for MRTR (SEP-2322), whose other variant lets a server
    /// pause mid-request to ask the *client* for input. Proxiima resolves every
    /// resource from its own store under the caller's already-established
    /// scope, so there is nothing to ask back for — see [`call_tool`] for the
    /// same reasoning on the tool path.
    ///
    /// [`call_tool`]: DynamicHandler::call_tool
    fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ReadResourceResponse, ErrorData>> + MaybeSendFuture + '_ {
        let uri = request.uri;
        let auth = auth_context(&context);
        let (client_name, client_version) = peer_implementation(&context);
        let request_services = request_services(&self.server, &context);
        let how_to_ctx = if uri == selfdoc::HOW_TO_URI {
            listing_ctx(&self.server, auth.as_ref(), &context)
        } else {
            Ok(None)
        };
        let server = self.server.clone();
        async move {
            if uri == selfdoc::HOW_TO_URI {
                if !how_to_allowed_for_auth(auth.as_ref()) {
                    return Err(mcp_tool_error_to_error_data(&ToolError::NotAuthorized(
                        proxiima_core::protocol::resource::HOW_TO.into(),
                    )));
                }
                let ctx = how_to_ctx?;
                let caller = Caller::listing(auth.as_ref(), ctx.as_ref());
                let advertised = advertised_tool_ids(server.registry(), caller);
                let advertised_resources = advertised_resource_scope_keys(auth.as_ref());
                let body = selfdoc::how_to_markdown(&advertised, &advertised_resources);
                return Ok(ReadResourceResult::new(vec![
                    ResourceContents::text(body, selfdoc::HOW_TO_URI)
                        .with_mime_type(selfdoc::HOW_TO_MIME),
                ])
                .into());
            }
            if is_reserved_resource_uri(&uri) {
                if !uri.starts_with("proxiima://") {
                    return Err(ErrorData::resource_not_found(
                        format!("unknown resource {uri}"),
                        None,
                    ));
                }
                let author = author_from_ctx(auth.as_ref(), &client_name, &client_version);
                let request = request_services?;
                let value = server
                    .read_resource_in_request(&uri, author, auth, request)
                    .await
                    .map_err(resource_invocation_error_to_error_data)?;
                let text = serde_json::to_string(&value).map_err(generic_internal_error)?;
                return Ok(ReadResourceResult::new(vec![
                    ResourceContents::text(text, uri).with_mime_type("application/json"),
                ])
                .into());
            }
            let author = author_from_ctx(auth.as_ref(), &client_name, &client_version);
            let request = request_services?;
            let Some(contents) = server
                .read_host_resource_in_request(&uri, author, auth, request)
                .await
                .map_err(resource_invocation_error_to_error_data)?
            else {
                return Err(ErrorData::resource_not_found(
                    format!("unknown resource {uri}"),
                    None,
                ));
            };
            Ok(ReadResourceResult::new(
                contents
                    .into_iter()
                    .map(host_resource_content_block)
                    .collect(),
            )
            .into())
        }
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + MaybeSendFuture + '_ {
        let auth = auth_context(&context);
        let listing = listing_ctx(&self.server, auth.as_ref(), &context);
        async move {
            let ctx = listing?;
            let caller = Caller::listing(auth.as_ref(), ctx.as_ref());
            // `core_search_memories` names the caller's readable stores when
            // an other-stores port is wired; the port is asked once here
            // because the projection below is synchronous.
            let search_schema = match ctx.as_ref() {
                Some(ctx) => Some(
                    caller_search_input_schema(
                        ctx,
                        self.server
                            .registry()
                            .list_mcp_tools()
                            .iter()
                            .find(|d| d.name == proxiima_core::protocol::tool::CORE_SEARCH_MEMORIES)
                            .map(|d| project_dispatcher_actions_for_auth(caller, d))
                            .unwrap_or_default(),
                    )
                    .await?,
                ),
                None => None,
            };
            let mut tools: Vec<Tool> = self
                .server
                .registry()
                .list_mcp_tools()
                .iter()
                .filter(|descriptor| tool_allowed_for_auth(caller, descriptor))
                .map(|descriptor| {
                    let schema = match &search_schema {
                        Some(schema)
                            if descriptor.name
                                == proxiima_core::protocol::tool::CORE_SEARCH_MEMORIES =>
                        {
                            schema.clone()
                        }
                        _ => project_dispatcher_actions_for_auth(caller, descriptor),
                    };
                    titled(
                        Tool::new(
                            Cow::Owned(provider_safe_tool_name(descriptor.name)),
                            description_for_auth(self.server.registry(), caller, descriptor),
                            Arc::new(rmcp::model::object(schema)),
                        )
                        .with_raw_output_schema(Arc::new(wire_output_schema())),
                        descriptor.title,
                        annotations_for_auth(caller, descriptor),
                    )
                })
                .collect();
            if let Some(auth) = &auth {
                let host_tools = self
                    .server
                    .host_tools_for(auth)
                    .await
                    .map_err(|err| mcp_tool_error_to_error_data(&err))?;
                tools.extend(
                    host_tools
                        .into_iter()
                        .filter(|tool| host_tool_allowed_for_auth(caller, tool))
                        .filter_map(host_tool_metadata),
                );
            }
            Ok(ListToolsResult::with_all_items(tools)
                .with_ttl_ms(LIST_TTL_MS)
                .with_cache_scope(LIST_CACHE_SCOPE))
        }
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.server
            .registry()
            .list_mcp_tools()
            .iter()
            .find(|descriptor| tool_name_matches(descriptor.name, name))
            .map(|descriptor| {
                titled(
                    Tool::new(
                        Cow::Owned(provider_safe_tool_name(descriptor.name)),
                        Cow::Borrowed(descriptor.description),
                        Arc::new(rmcp::model::object(descriptor.args_schema.clone())),
                    )
                    .with_raw_output_schema(Arc::new(wire_output_schema())),
                    descriptor.title,
                    annotations_for_auth(Caller::new(None), descriptor),
                )
            })
    }

    /// Answers are always [`CallToolResponse::Complete`]. rmcp 3 widened this
    /// return type for two draft extensions Proxiima deliberately does not
    /// implement:
    ///
    /// - `InputRequired` (MRTR, SEP-2322) pauses a call to elicit input from
    ///   the client. Every Proxiima tool is a single authorized store
    ///   operation whose arguments arrive complete; a missing or malformed one
    ///   is a caller error, reported as such by
    ///   `tool_invocation_error_to_error_data`, not a prompt to fill in.
    /// - `Task` (SEP-2663) hands back a task id for the client to poll. That
    ///   is for long-running work; Proxiima answers inline.
    ///
    /// Neither is advertised in [`get_info`]'s capabilities, so a spec-abiding
    /// client never expects them.
    ///
    /// [`get_info`]: DynamicHandler::get_info
    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + MaybeSendFuture + '_ {
        let call = self.call_tool_observed(request, &context);
        async move { call.await.1 }
    }
}

/// Await `call`, sending `notifications/progress` for the request's token
/// every interval until it finishes.
///
/// The beats tell a waiting client that the call still runs. rmcp counts them
/// as session traffic. The beat count increases with each notification and
/// omits a total.
async fn with_progress_heartbeat<F: Future>(
    call: F,
    heartbeat: Option<(ProgressToken, Peer<RoleServer>, Duration)>,
) -> F::Output {
    let Some((token, peer, interval)) = heartbeat else {
        return call.await;
    };
    let mut call = std::pin::pin!(call);
    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    let mut beats = 0_u32;
    loop {
        tokio::select! {
            output = &mut call => return output,
            _ = ticks.tick() => {
                beats = beats.saturating_add(1);
                let beat = ProgressNotificationParam::new(token.clone(), f64::from(beats))
                    .with_message("tool call running");
                if let Err(err) = peer.notify_progress(beat).await {
                    tracing::debug!(error = %err, "progress heartbeat not delivered");
                }
            }
        }
    }
}

/// What `tools/call` answers when the call of a resolved tool fails: the
/// reason as a result the model reads for a refused argument, a reference to
/// nothing the caller can see and a [`mendable_refusal`], else a JSON-RPC
/// error.
fn failed_call(
    registry: &SpiiceRegistryFrozen,
    err: ToolInvocationError,
    auth: Option<&AuthContext>,
) -> Result<CallToolResult, ErrorData> {
    // `Proxiima.ToolSurface.callFailureAnswer`.
    match err {
        ToolInvocationError::Tool(inner) => match inner.kind() {
            // `Proxiima.ToolSurface.only_correctable_arguments_are_tool_errors`.
            ToolErrorKind::InvalidInput | ToolErrorKind::NotFound => Ok(refused_call(
                inner.client_message(),
                blob_too_large_data(&inner),
            )),
            ToolErrorKind::InvalidRequest => mendable_refusal(&inner)
                .map(|(text, data)| refused_call(text, Some(data)))
                .ok_or_else(|| mcp_tool_error_to_error_data(&inner)),
            ToolErrorKind::CapacityExhausted
            | ToolErrorKind::StoreUnavailable
            | ToolErrorKind::Internal => Err(mcp_tool_error_to_error_data(&inner)),
        },
        err @ (ToolInvocationError::NotAuthorized(_) | ToolInvocationError::ToolNotFound(_)) => {
            Err(tool_invocation_error_to_error_data(registry, err, auth))
        }
    }
}

/// A refusal the model reads: `text` as the result's content and `data` in
/// its `_meta`.
fn refused_call(text: String, data: Option<serde_json::Value>) -> CallToolResult {
    let mut result = CallToolResult::error(vec![ContentBlock::text(text)]);
    result.meta =
        data.map(|data| MetaObject(JsonObject::from_iter([(ERROR_META_KEY.to_owned(), data)])));
    result
}

/// The text and the details of an
/// [`InvalidRequest`](ToolErrorKind::InvalidRequest) the caller mends with
/// other arguments; `None` for every other one. The text says what to change.
/// A conflict's begins with its code, the word the tool descriptions and the
/// guide use for it.
fn mendable_refusal(err: &ToolError) -> Option<(String, serde_json::Value)> {
    match err {
        ToolError::LayeringViolation(_) => Some((
            err.client_message(),
            serde_json::json!({ "code": LAYERING_VIOLATION_CODE }),
        )),
        ToolError::SpacesUnsearched {
            unsearched_spaces,
            provider_failure,
        } => {
            let change = if provider_failure.is_some() {
                "a retry may succeed; `mode` lexical searches without the provider, and hybrid falls \
                 back to words"
            } else {
                "set `mode` to hybrid or lexical to search them by their words, or search only \
                 spaces that have an embedding route"
            };
            Some((
                format!("{}; {change}", err.client_message()),
                spaces_unsearched_data(unsearched_spaces, provider_failure.as_deref()),
            ))
        }
        ToolError::Protocol(_) | ToolError::Storage(_) => {
            let conflict = err.version_conflict()?;
            Some((
                format!("{}: {}", conflict.code.as_str(), conflict.message),
                version_conflict_data(&conflict),
            ))
        }
        ToolError::InputNotAdmitted
        | ToolError::InvalidInput(_)
        | ToolError::NotFound(_)
        | ToolError::NotAuthorized(_)
        | ToolError::Unavailable(_)
        | ToolError::StoreUnavailable { .. }
        | ToolError::Failure(_)
        | ToolError::Other(_) => None,
    }
}

/// Map a tool-invocation failure to a typed JSON-RPC error so external
/// agents can tell bad input from a server fault, instead of every failure
/// collapsing to `internal_error` (-32603). A not-authorized message lists
/// the caller's still-allowed actions. `tools/call` does not use it for what
/// the caller of a resolved tool can correct
/// (`Proxiima.ToolSurface.callFailureAnswer`): that goes out as a result.
#[must_use]
pub fn tool_invocation_error_to_error_data(
    registry: &SpiiceRegistryFrozen,
    err: ToolInvocationError,
    auth: Option<&AuthContext>,
) -> ErrorData {
    match err {
        ToolInvocationError::NotAuthorized(name) => {
            ErrorData::invalid_request(not_authorized_message(registry, &name, auth), None)
        }
        ToolInvocationError::ToolNotFound(name) => {
            ErrorData::invalid_params(format!("unknown tool: {name}"), None)
        }
        ToolInvocationError::Tool(inner) => mcp_tool_error_to_error_data(&inner),
    }
}

/// Build the not-authorized message, enriched with the caller's still-allowed
/// actions on the denied dispatcher tool so an agent can immediately retry with
/// a permitted action instead of guessing. `name` is either a tool id or a
/// `tool:action` leaf.
///
/// The candidate actions come off the descriptor's `action_arg_specs`, which
/// is the enumeration every other seam reads. Sourced from the substrate
/// `all_core_actions()` table, a denied *spiice* dispatcher listed nothing,
/// so the one caller who most needs the hint — someone holding a partial
/// palette on a tool the substrate has never heard of — got the bare message.
fn not_authorized_message(
    registry: &SpiiceRegistryFrozen,
    name: &str,
    auth: Option<&AuthContext>,
) -> String {
    let tool = name.split_once(':').map_or(name, |(tool, _)| tool);
    let allowed: Vec<&str> = auth.map_or_else(Vec::new, |auth| {
        registry.mcp_tool(tool).map_or_else(Vec::new, |descriptor| {
            descriptor
                .action_arg_specs
                .iter()
                .map(|spec| spec.action)
                .chain(descriptor.argv_action_specs.iter().map(|spec| spec.action))
                .filter(|action| {
                    action_allowed_for_auth(Caller::new(Some(auth)), descriptor, action)
                })
                .collect()
        })
    });
    if allowed.is_empty() {
        format!("tool {name} not authorized for this MCP token")
    } else {
        format!(
            "tool {name} not authorized for this MCP token; allowed {tool} actions: {}",
            allowed.join(", ")
        )
    }
}

/// The JSON-RPC refusal of `request`, a call or a read by a caller with no role in the owner it
/// names: what the engine answers a caller it does not authorize or a memory it does not find.
/// Any other request has no such answer.
pub(crate) fn unauthorized_owner_refusal(request: &serde_json::Value) -> Option<ErrorData> {
    let params = &request["params"];
    match request["method"].as_str()? {
        "resources/read" => Some(resource_invocation_error_to_error_data(
            crate::server::unreadable_resource_error(params["uri"].as_str()?),
        )),
        "tools/call" => Some(mcp_tool_error_to_error_data(&ToolError::NotAuthorized(
            params["name"].as_str()?.to_owned(),
        ))),
        _ => None,
    }
}

fn resource_invocation_error_to_error_data(err: ToolInvocationError) -> ErrorData {
    match err {
        ToolInvocationError::NotAuthorized(name) => ErrorData::invalid_request(
            format!("resource {name} not authorized for this MCP token"),
            None,
        ),
        ToolInvocationError::ToolNotFound(name) => {
            ErrorData::resource_not_found(format!("unknown resource: {name}"), None)
        }
        // A missing entity behind a well-formed resource URI is a
        // `resource_not_found` (-32002), unlike a tool call, which answers
        // the same fault as a result.
        ToolInvocationError::Tool(inner) if inner.kind() == ToolErrorKind::NotFound => {
            ErrorData::resource_not_found(inner.client_message(), None)
        }
        ToolInvocationError::Tool(inner) => mcp_tool_error_to_error_data(&inner),
    }
}

/// JSON-RPC "Server error", the implementation-defined range the spec
/// reserves at -32000..-32099. Declared backpressure has no code of its own
/// in either JSON-RPC or MCP, and the three standard ones all misdescribe
/// it: -32602/-32600 blame a request that was legal, and -32603 is the
/// generic internal fault this exists to stop being confused with.
const SERVER_ERROR: rmcp::model::ErrorCode = rmcp::model::ErrorCode(-32000);

/// The machine-readable discriminator carried in `error.data.code`, so a
/// client switches on a token rather than on the human message. Same slug
/// as the REST surface's problem `type` (`capacity-exhausted`), spelled in
/// the snake case the JSON-RPC payloads use.
const CAPACITY_EXHAUSTED_CODE: &str = "capacity_exhausted";

/// `error.data.code` for another store that did not answer: retryable, and
/// never -32602 (a client would read that as "no such memory").
const STORE_UNAVAILABLE_CODE: &str = "store_unavailable";
/// The `code` of a semantic search that could not search its spaces, with
/// their keys as `unsearched_spaces`, and, when the provider of the spaces it
/// kept failed on the query, the failure as `provider_failure`.
const SPACES_UNSEARCHED_CODE: &str = "spaces_unsearched";

/// `error.data.code` of a blob over the store's cap, with the cap in bytes as `data.max_bytes`.
const BLOB_TOO_LARGE_CODE: &str = "blob_too_large";

/// The `code` of a derivation from a kind the new memory may not be made
/// from, in a result's `_meta`.
const LAYERING_VIOLATION_CODE: &str = "layering_violation";

/// The `_meta` key under which a refusal answered as a result carries what
/// `error.data` carries on a JSON-RPC error. Not `structuredContent`, which
/// a client checks against the tool's output schema.
const ERROR_META_KEY: &str = "dev.proxiima/error";

/// Classify an [`ToolError`] by JSON-RPC code, for a listing, a resource
/// read and a tool call that is not answered as a result: caller-input
/// faults, including references to missing entities, → `invalid_params` (-32602);
/// well-formed-but-illegal requests → `invalid_request` (-32600), a semantic
/// search that could not search its spaces with `data.code`
/// `spaces_unsearched` and their keys as `data.unsearched_spaces`; declared
/// backpressure → server error (-32000) with `data.code`
/// `capacity_exhausted` and the message verbatim; another store that did
/// not answer → server error (-32000) with `data.code` `store_unavailable`
/// and `data.store`; infrastructure faults →
/// `internal_error` (-32603). Resource reads remap `NotFound` before
/// reaching here (resources map a missing entity to `resource_not_found`).
#[must_use]
pub fn mcp_tool_error_to_error_data(err: &ToolError) -> ErrorData {
    match err.kind() {
        ToolErrorKind::InvalidInput | ToolErrorKind::NotFound => {
            ErrorData::invalid_params(err.client_message(), blob_too_large_data(err))
        }
        ToolErrorKind::InvalidRequest => {
            let data = match err {
                ToolError::SpacesUnsearched {
                    unsearched_spaces,
                    provider_failure,
                } => Some(spaces_unsearched_data(
                    unsearched_spaces,
                    provider_failure.as_deref(),
                )),
                _ => err
                    .version_conflict()
                    .map(|conflict| version_conflict_data(&conflict))
                    .or_else(|| cap_data(err)),
            };
            ErrorData::invalid_request(err.client_message(), data)
        }
        ToolErrorKind::CapacityExhausted => ErrorData::new(
            SERVER_ERROR,
            err.client_message(),
            Some(serde_json::json!({ "code": CAPACITY_EXHAUSTED_CODE })),
        ),
        ToolErrorKind::StoreUnavailable => {
            let store = match err {
                ToolError::StoreUnavailable { store } => Some(*store),
                _ => None,
            };
            ErrorData::new(
                SERVER_ERROR,
                err.client_message(),
                Some(serde_json::json!({ "code": STORE_UNAVAILABLE_CODE, "store": store })),
            )
        }
        ToolErrorKind::Internal => generic_internal_error(err),
    }
}

/// `error.data.code` of a host's cap, `holder_cap_memories`,
/// `holder_cap_cited_bytes` or `space_cap_memories`, so a client tells the
/// caps apart.
fn cap_data(err: &ToolError) -> Option<serde_json::Value> {
    use proxiima_core::StorageRule;
    use proxiima_core::error::ErrorCode;
    let code = match err {
        ToolError::Protocol(inner)
            if matches!(
                inner.code,
                ErrorCode::HolderCapMemories
                    | ErrorCode::HolderCapCitedBytes
                    | ErrorCode::SpaceCapMemories
            ) =>
        {
            inner.code.as_str()
        }
        ToolError::Storage(proxiima_core::StorageError::Refused {
            rule:
                rule @ (StorageRule::HolderCapMemories
                | StorageRule::HolderCapCitedBytes
                | StorageRule::SpaceCapMemories),
            ..
        }) => rule.name(),
        _ => return None,
    };
    Some(serde_json::json!({ "code": code }))
}

fn spaces_unsearched_data(
    unsearched_spaces: &[String],
    provider_failure: Option<&str>,
) -> serde_json::Value {
    let mut data = serde_json::json!({
        "code": SPACES_UNSEARCHED_CODE,
        "unsearched_spaces": unsearched_spaces,
    });
    if let Some(failure) = provider_failure {
        data["provider_failure"] = failure.into();
    }
    data
}

fn blob_too_large_data(err: &ToolError) -> Option<serde_json::Value> {
    match err {
        ToolError::Storage(proxiima_core::StorageError::BlobTooLarge { max_bytes }) => {
            Some(serde_json::json!({ "code": BLOB_TOO_LARGE_CODE, "max_bytes": max_bytes }))
        }
        _ => None,
    }
}

/// The details of a write that met another version: `idempotency_conflict`
/// with the one its key already wrote, or `head_moved` with the head, as
/// `existing`.
fn version_conflict_data(conflict: &ProtocolError) -> serde_json::Value {
    let mut data = serde_json::json!({ "code": conflict.code.as_str() });
    if let Some(existing) = conflict.existing {
        data["existing"] = existing.to_string().into();
    }
    data
}

fn generic_internal_error(err: impl std::fmt::Display) -> ErrorData {
    tracing::error!(error = %err, "mcp internal error");
    ErrorData::internal_error("internal server error", None)
}

fn structured_tool_output(
    tool_name: &str,
    output: serde_json::Value,
) -> Result<(serde_json::Value, String), ErrorData> {
    if !output.is_object() {
        tracing::error!(tool = %tool_name, "mcp tool output must be a JSON object");
        return Err(ErrorData::internal_error("internal server error", None));
    }
    let text = serde_json::to_string(&output).map_err(generic_internal_error)?;
    Ok((output, text))
}

/// A tool's reply as the wire carries it.
fn wire_reply(tool: &str, reply: ToolReply) -> Result<CallToolResult, ErrorData> {
    match reply {
        ToolReply::Structured(output) => {
            let (output, text) = structured_tool_output(tool, output)?;
            let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
            result.structured_content = Some(output);
            Ok(result)
        }
        ToolReply::StructuredWithContent {
            structured,
            content,
        } => {
            let (output, text) = structured_tool_output(tool, structured)?;
            let mut blocks = Vec::with_capacity(1 + content.len());
            blocks.push(ContentBlock::text(text));
            blocks.extend(content.into_iter().map(content_block));
            let mut result = CallToolResult::success(blocks);
            result.structured_content = Some(output);
            Ok(result)
        }
        ToolReply::Content(content) => {
            let blocks: Vec<ContentBlock> = content.into_iter().map(content_block).collect();
            Ok(CallToolResult::success(blocks))
        }
        ToolReply::Failure(content) => Ok(CallToolResult::error(
            content.into_iter().map(content_block).collect(),
        )),
        ToolReply::StructuredFailure {
            structured,
            content,
        } => {
            let mut result =
                CallToolResult::error(content.into_iter().map(content_block).collect());
            result.structured_content = Some(serde_json::Value::Object(structured));
            Ok(result)
        }
    }
}

fn resource_link_block(link: ResourceLink) -> ContentBlock {
    let mut resource = Resource::new(link.uri, link.name);
    if let Some(title) = link.title {
        resource = resource.with_title(title);
    }
    if let Some(description) = link.description {
        resource = resource.with_description(description);
    }
    if let Some(mime_type) = link.mime_type {
        resource = resource.with_mime_type(mime_type);
    }
    ContentBlock::resource_link(resource)
}

fn host_resource_entry(resource: HostResource) -> Resource {
    let mut entry = Resource::new(resource.uri, resource.name);
    if let Some(title) = resource.title {
        entry = entry.with_title(title);
    }
    if let Some(description) = resource.description {
        entry = entry.with_description(description);
    }
    if let Some(mime_type) = resource.mime_type {
        entry = entry.with_mime_type(mime_type);
    }
    entry
}

fn host_resource_template_entry(template: HostResourceTemplate) -> ResourceTemplate {
    let mut entry = ResourceTemplate::new(template.uri_template, template.name);
    if let Some(title) = template.title {
        entry = entry.with_title(title);
    }
    if let Some(description) = template.description {
        entry = entry.with_description(description);
    }
    if let Some(mime_type) = template.mime_type {
        entry = entry.with_mime_type(mime_type);
    }
    entry
}

fn host_resource_content_block(content: HostResourceContent) -> ResourceContents {
    let (uri, mime_type, body) = content.into_parts();
    match body {
        HostResourceBody::Text(text) => {
            with_mime_type(ResourceContents::text(text, uri), mime_type)
        }
        HostResourceBody::Blob(blob) => {
            with_mime_type(ResourceContents::blob(blob, uri), mime_type)
        }
    }
}

/// The MCP content block of the same name. Matched variant by variant, so a
/// new [`ToolContent`] shape cannot ship without its wire form.
fn content_block(content: ToolContent) -> ContentBlock {
    match content {
        ToolContent::Text(text) => ContentBlock::text(text),
        ToolContent::Image { data, mime_type } => ContentBlock::image(data, mime_type),
        ToolContent::Audio { data, mime_type } => ContentBlock::audio(data, mime_type),
        ToolContent::ResourceLink(link) => resource_link_block(link),
        ToolContent::TextResource {
            uri,
            mime_type,
            text,
        } => ContentBlock::resource(with_mime_type(ResourceContents::text(text, uri), mime_type)),
        ToolContent::BlobResource {
            uri,
            mime_type,
            blob,
        } => ContentBlock::resource(with_mime_type(ResourceContents::blob(blob, uri), mime_type)),
    }
}

fn with_mime_type(contents: ResourceContents, mime_type: Option<String>) -> ResourceContents {
    match mime_type {
        Some(mime_type) => contents.with_mime_type(mime_type),
        None => contents,
    }
}

/// A dispatcher's `inputSchema` over the actions both policies admit,
/// so `tools/list` never advertises an action the caller cannot invoke.
/// Unrestricted (or absent) capabilities and flat tools get the full schema.
#[cfg(test)]
pub(crate) fn project_dispatcher_actions(
    descriptor: &ToolDescriptor,
    capabilities: Option<&CapabilitySet>,
) -> serde_json::Value {
    descriptor.input_schema(|action| {
        capabilities
            .is_none_or(|capabilities| descriptor.action_advertised_by(capabilities, action))
    })
}

/// A descriptor's `inputSchema` over the actions this caller can both name
/// and authorize. A viewer of a mixed dispatcher therefore sees its read
/// leaves — their fields, their prose — without being shown write leaves it
/// cannot invoke.
pub(crate) fn project_dispatcher_actions_for_auth(
    caller: Caller<'_>,
    descriptor: &ToolDescriptor,
) -> serde_json::Value {
    descriptor.input_schema(|action| {
        caller.auth.is_none() || action_allowed_for_auth(caller, descriptor, action)
    })
}

/// A tool's description as this caller is offered it: one that points to
/// another tool does so only beside it.
pub(crate) fn description_for_auth(
    registry: &SpiiceRegistryFrozen,
    caller: Caller<'_>,
    descriptor: &ToolDescriptor,
) -> Cow<'static, str> {
    use proxiima_core::protocol::tool;
    let points_to = match descriptor.name {
        tool::CORE_REMEMBER => Some((tool::CORE_DECIDE, RememberTool::BESIDE_DECIDE)),
        tool::CORE_MEMORY_SPACES => Some((
            tool::CORE_LIST_MEMBERS,
            MemorySpacesTool::BESIDE_LIST_MEMBERS,
        )),
        _ => None,
    };
    let served = |name| {
        let other = registry.mcp_tool(name);
        other.is_some_and(|other| tool_allowed_for_auth(caller, other))
    };
    match points_to {
        Some((other, pointer)) if served(other) => {
            Cow::Owned(format!("{} {pointer}", descriptor.description))
        }
        _ => Cow::Borrowed(descriptor.description),
    }
}

async fn caller_search_input_schema(
    ctx: &ToolCtx,
    schema: serde_json::Value,
) -> Result<serde_json::Value, ErrorData> {
    proxiima_core::catalog::core_tools::search_memories::caller_input_schema(ctx, schema)
        .await
        .map_err(generic_internal_error)
}

/// `tool` served with `title` as its `title` and its `annotations.title`,
/// beside the hints of `annotations` when the caller sees any action.
fn titled(tool: Tool, title: &str, annotations: Option<ToolAnnotations>) -> Tool {
    let mut served =
        annotations.map_or_else(rmcp::model::ToolAnnotations::new, to_rmcp_annotations);
    served.title = Some(title.to_owned());
    tool.with_title(title).annotate(served)
}

fn to_rmcp_annotations(annotations: ToolAnnotations) -> rmcp::model::ToolAnnotations {
    let mut hints = rmcp::model::ToolAnnotations::new();
    if let Some(read_only) = annotations.read_only {
        hints = hints.read_only(read_only);
    }
    if let Some(destructive) = annotations.destructive {
        hints = hints.destructive(destructive);
    }
    if let Some(idempotent) = annotations.idempotent {
        hints = hints.idempotent(idempotent);
    }
    if let Some(open_world) = annotations.open_world {
        hints = hints.open_world(open_world);
    }
    hints
}

fn raw_resource_from_meta(meta: &proxiima_core::spiice::ResourceContract) -> Resource {
    Resource::new(static_resource_uri(meta.uri_template), meta.name)
        .with_title(meta.title)
        .with_description(meta.description)
        .with_mime_type("application/json")
}

fn raw_resource_template_from_meta(
    meta: &proxiima_core::spiice::ResourceContract,
) -> ResourceTemplate {
    ResourceTemplate::new(meta.uri_template, meta.name)
        .with_title(meta.title)
        .with_description(meta.description)
        .with_mime_type("application/json")
}

fn static_resource_uri(uri_template: &str) -> String {
    uri_template
        .split_once('{')
        .map_or(uri_template, |(uri, _)| uri)
        .to_string()
}

/// Whether `auth` may see one core resource: its exact caller keys and
/// deployment surface admit it, and its owner role allows the declaration.
pub(crate) fn resource_allowed_for_auth(
    auth: Option<&AuthContext>,
    resource: &proxiima_core::spiice::ResourceContract,
) -> bool {
    resource_declaration_allowed_for_auth(auth, resource.key(), resource.declaration())
}

fn resource_declaration_allowed_for_auth(
    auth: Option<&AuthContext>,
    key: ResourceKey,
    declared: KeyDeclaration,
) -> bool {
    let in_scope = auth.map_or(UNAUTHENTICATED_SCOPE_ALLOWS, |ctx| {
        ctx.authz
            .capabilities()
            .admits(&ScopeKey::Resource(key), declared)
    });
    in_scope && owner_role_allows(auth, declared.owner_access())
}

pub(crate) fn how_to_allowed_for_auth(auth: Option<&AuthContext>) -> bool {
    resource_declaration_allowed_for_auth(
        auth,
        proxiima_core::catalog::how_to_resource_key(),
        proxiima_core::catalog::how_to_resource_declaration(),
    )
}

pub(crate) fn advertised_resource_scope_keys(auth: Option<&AuthContext>) -> BTreeSet<&'static str> {
    let mut keys: BTreeSet<_> = all_core_resources()
        .filter(|resource| resource_allowed_for_auth(auth, resource))
        .map(|resource| resource.scope_key)
        .collect();
    if how_to_allowed_for_auth(auth) {
        keys.insert(proxiima_core::protocol::resource::HOW_TO);
    }
    keys
}

fn author_from_ctx(
    auth: Option<&AuthContext>,
    client_name: &str,
    client_version: &str,
) -> ToolCaller {
    ToolCaller::new(
        trusted_model_id(auth).unwrap_or_else(|| UNKNOWN_OPERATOR_LABEL.to_string()),
        client_name,
        client_version,
    )
}

/// The only source of trusted model provenance on this transport: the
/// authenticated context. Never `clientInfo`, never an argument.
fn trusted_model_id(auth: Option<&AuthContext>) -> Option<String> {
    auth.and_then(|ctx| ctx.authz.trusted_model_id())
        .map(ToString::to_string)
}

/// Client `(name, version)`, recorded as operator provenance. A per-request
/// call (its `_meta` names a protocol version, as every `2026-07-28` call
/// does) names its client in that `_meta` or not at all; a session call
/// takes the `initialize` handshake's. Falls back to `("unknown", "0")`.
///
/// Not `RequestContext::client_info`: for a per-request call without
/// `clientInfo` it falls back to the peer rmcp synthesizes for stateless
/// requests, which carries rmcp's own name.
#[must_use]
pub fn peer_implementation(context: &RequestContext<RoleServer>) -> (String, String) {
    let client = if context.meta.protocol_version().is_some() {
        context.meta.client_info()
    } else {
        context
            .peer
            .peer_info()
            .map(|info| info.client_info.clone())
    };
    client.map_or_else(
        || ("unknown".to_string(), "0".to_string()),
        |info| (info.name, info.version),
    )
}

fn canonical_tool_name(server: &ToolHost, request_name: &str) -> Option<String> {
    server
        .registry()
        .list_mcp_tools()
        .iter()
        .find(|descriptor| tool_name_matches(descriptor.name, request_name))
        .map(|descriptor| descriptor.name.to_string())
}

/// The per-request service set (request-extension bag plus allowlisted
/// headers) of one served call. Empty when rmcp injected no HTTP parts
/// (direct handler tests).
fn request_services(
    server: &ToolHost,
    context: &RequestContext<RoleServer>,
) -> Result<proxiima_core::SpiiceServices, ErrorData> {
    context
        .extensions
        .get::<http::request::Parts>()
        .map_or_else(
            || Ok(proxiima_core::SpiiceServices::default()),
            |parts| server.request_services(&parts.headers, &parts.extensions),
        )
        .map_err(|err| mcp_tool_error_to_error_data(&err))
}

/// Resolve the token scope from the request auth context. Returns `None`
/// when no token-bearing layer ran ahead of rmcp (direct handler tests).
/// Host-bearer tokens carry the host-provided scope.
///
/// rmcp's `StreamableHttpService` injects [`http::request::Parts`] into
/// the rmcp request extensions, and our auth layer inserts
/// `AuthContext` into the axum request extensions before nesting the
/// rmcp service. The two extension stores are different — we follow the
/// documented bridge.
#[must_use]
pub fn auth_context(context: &RequestContext<RoleServer>) -> Option<AuthContext> {
    let parts = context.extensions.get::<http::request::Parts>()?;
    let ctx = parts.extensions.get::<AuthContext>()?;
    Some(ctx.clone())
}

fn scope_allows(capabilities: Option<&CapabilitySet>, descriptor: &ToolDescriptor) -> bool {
    match capabilities {
        Some(capabilities) => {
            // Argv-keyed dispatchers advertise through `tool:action` leaves
            // exactly like `action`-tagged ones — the derived key is the
            // same vocabulary the invocation gate judges.
            descriptor.advertised_by(capabilities)
        }
        // No auth context bound to the request. In release builds this
        // means the request bypassed the auth layer (which 401s before
        // dispatch) — fail closed rather than expose the full tool
        // surface. Direct handler tests run without the layer, so the
        // test arm stays permissive; it is compiled out of release.
        None => UNAUTHENTICATED_SCOPE_ALLOWS,
    }
}

/// Who a projection is for, and whether request behaviors may narrow it.
///
/// A listing (`tools/list`, the REST catalog, the `OpenAPI` document, the
/// instructions) is built with [`Self::listing`] and also asks every request
/// behavior's `visible`. The call path is built with [`Self::new`] and never
/// does: there a behavior's `handle` decides, with the call in hand.
#[derive(Clone, Copy)]
pub(crate) struct Caller<'a> {
    auth: Option<&'a AuthContext>,
    behaviors: Option<&'a ToolCtx>,
}

impl<'a> Caller<'a> {
    /// Caller keys, deployment surface and owner role only.
    pub(crate) const fn new(auth: Option<&'a AuthContext>) -> Self {
        Self {
            auth,
            behaviors: None,
        }
    }

    /// Both policies, owner role and every request behavior's `visible`, judged
    /// with `ctx` (see [`ToolCtx::behaviors_show`]). `ctx` is `None` only
    /// without an authenticated caller, which nothing is listed to outside
    /// tests.
    pub(crate) const fn listing(auth: Option<&'a AuthContext>, ctx: Option<&'a ToolCtx>) -> Self {
        Self {
            auth,
            behaviors: ctx,
        }
    }

    #[cfg(feature = "rest")]
    pub(crate) const fn auth(&self) -> Option<&'a AuthContext> {
        self.auth
    }

    fn behaviors_show(&self, tool: &ToolDescriptorView<'_>) -> bool {
        self.behaviors.is_none_or(|ctx| ctx.behaviors_show(tool))
    }
}

/// Whether this caller may see `descriptor` at all.
///
/// A dispatcher is visible when at least one of its actions is in scope,
/// permitted by the caller's owner role, and (in a listing) shown by every
/// request behavior. This keeps a mixed spiice dispatcher useful to a viewer
/// without advertising its writes.
pub(crate) fn tool_allowed_for_auth(caller: Caller<'_>, descriptor: &ToolDescriptor) -> bool {
    // `Proxiima.ToolSurface.listingChecks`.
    let scope = caller.auth.map(|ctx| ctx.authz.capabilities());
    if !scope_allows(scope, descriptor) {
        return false;
    }
    if !descriptor.action_arg_specs.is_empty() {
        descriptor
            .action_arg_specs
            .iter()
            .any(|spec| action_allowed_for_auth(caller, descriptor, spec.action))
    } else if !descriptor.argv_action_specs.is_empty() {
        descriptor
            .argv_action_specs
            .iter()
            .any(|spec| action_allowed_for_auth(caller, descriptor, spec.action))
    } else {
        tool_owner_role_allows(caller.auth, descriptor, None)
            && caller.behaviors_show(&ToolDescriptorView::registry(descriptor, None))
    }
}

/// Whether one dispatcher action is in scope, owner-role authorized and (in
/// a listing) shown by every request behavior.
pub(crate) fn action_allowed_for_auth(
    caller: Caller<'_>,
    descriptor: &ToolDescriptor,
    action: &str,
) -> bool {
    let scope_allowed = caller
        .auth
        .is_none_or(|ctx| descriptor.action_advertised_by(ctx.authz.capabilities(), action));
    // One classification rule for both vocabularies, owned by the
    // descriptor, so this advertisement decision and the owner-role gate
    // `ScopeGateBehavior` runs at call time cannot answer differently.
    scope_allowed
        && tool_owner_role_allows(caller.auth, descriptor, Some(action))
        && caller.behaviors_show(&ToolDescriptorView::registry(descriptor, Some(action)))
}

/// A space-selecting tool can be used in any effective owner; the call's
/// scope gate checks the concrete selection. A tool of the caller's own space
/// needs that space, and other tools use the default.
fn tool_owner_role_allows(
    auth: Option<&AuthContext>,
    descriptor: &ToolDescriptor,
    action: Option<&str>,
) -> bool {
    if descriptor.omitted_space == proxiima_core::catalog::OmittedSpace::Own {
        return auth.map_or(UNAUTHENTICATED_SCOPE_ALLOWS, |ctx| {
            ctx.authz
                .own_space()
                .is_some_and(proxiima_core::OwnSpace::is_writable)
        });
    }
    let access = descriptor.declaration(action).owner_access();
    let schema = action.map_or(Some(&descriptor.args_schema), |action| {
        descriptor.action_argument_schema(action)
    });
    let selects_space = schema
        .and_then(|schema| schema.get("properties"))
        .and_then(|properties| properties.get("space"))
        .is_some();
    if selects_space && let Some(ctx) = auth {
        ctx.authz
            .readable_owners(proxiima_core::MemoryKind::Fact)
            .iter()
            .any(|owner| ctx.authz.may_run_tool(owner, access))
    } else {
        owner_role_allows(auth, access)
    }
}

fn owner_role_allows(auth: Option<&AuthContext>, access: OwnerAccess) -> bool {
    let Some(ctx) = auth else {
        return UNAUTHENTICATED_SCOPE_ALLOWS;
    };
    ctx.authz.may_run_tool(&ctx.owner, access)
}

/// MCP/REST tool-level projection for the actions visible to one caller:
/// the [`ToolEffect::join`](proxiima_core::ToolEffect::join) of those
/// actions, so a caller who sees only a dispatcher's reads is told it reads.
/// `None` when the caller sees no action at all.
pub(crate) fn annotations_for_auth(
    caller: Caller<'_>,
    descriptor: &ToolDescriptor,
) -> Option<ToolAnnotations> {
    // Each action's classification is the descriptor's single rule, never
    // re-derived here.
    descriptor
        .effect_over(|action| {
            caller.auth.is_none() || action_allowed_for_auth(caller, descriptor, action)
        })
        .map(|effect| descriptor.annotations_for_effect(effect))
}

/// Whether a request that carries no bound auth context may see or call
/// a tool. Release: `false` (fail closed — a missing auth layer is
/// a regression, not a no-auth grant). Test: `true` (direct-handler
/// ergonomics). The split makes the permissive arm un-shippable.
#[cfg(not(test))]
const UNAUTHENTICATED_SCOPE_ALLOWS: bool = false;
#[cfg(test)]
const UNAUTHENTICATED_SCOPE_ALLOWS: bool = true;

/// The reserved call-context argument that names the operator label. The REST surface
/// reserves the same names, and [`strip_call_context_args`] removes them.
pub const MODEL_ID_ARG: &str = "model_id";
/// The reserved call-context arguments that name the caller's own Self Perspective, in the
/// order they are read.
pub const SELF_PERSPECTIVE_ARGS: [&str; 3] = [
    "_proxiima_caller_self_perspective",
    "caller_self_perspective",
    "current_root_perspective_memory_id",
];

/// The caller of one `tools/call`.
///
/// The reserved `model_id` argument is a caller *claim*. When the token
/// binds a model identity, that identity wins and a differing claim is
/// refused as invalid input, like malformed reserved metadata. Precedence
/// itself lives in [`resolve_operator_label`], shared with the REST surface so
/// the two transports cannot drift.
///
/// # Errors
///
/// [`ToolError::InvalidInput`] when `model_id` is not a string or contradicts
/// the token's bound model, or a caller-self-perspective argument is not a
/// UUID string.
pub fn author_from_args(
    args: &serde_json::Value,
    auth: Option<&AuthContext>,
    client_name: &str,
    client_version: &str,
) -> Result<ToolCaller, ToolError> {
    let trusted = trusted_model_id(auth);
    let claimed = match args.get(MODEL_ID_ARG) {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(label)) => Some(label.as_str()),
        Some(_) => {
            return Err(ToolError::InvalidInput(format!(
                "{MODEL_ID_ARG} must be a string"
            )));
        }
    };
    let model_id = resolve_operator_label(trusted.as_deref(), claimed)
        .map_err(|conflict| ToolError::InvalidInput(conflict.detail("model_id")))?;
    let caller_self_perspective = caller_self_perspective_from_args(args)?;
    Ok(ToolCaller::new(model_id, client_name, client_version)
        .with_self_perspective(caller_self_perspective))
}

fn caller_self_perspective_from_args(
    args: &serde_json::Value,
) -> Result<Option<MemoryId>, ToolError> {
    let Some((field, raw)) = SELF_PERSPECTIVE_ARGS
        .into_iter()
        .find_map(|field| args.get(field).map(|raw| (field, raw)))
    else {
        return Ok(None);
    };
    let Some(raw) = raw.as_str() else {
        return Err(ToolError::InvalidInput(format!(
            "{field} must be a UUID string"
        )));
    };
    let id = proxiima_core::catalog::parse_wire_uuid(raw)
        .map_err(|_| ToolError::InvalidInput(format!("{field} must be a hyphenated UUID")))?;
    Ok(Some(MemoryId::new(id)))
}

/// Remove the reserved call-context arguments [`author_from_args`] read
/// (`model_id` and the caller-self-perspective aliases), so a tool's own
/// argument validation never sees them.
pub fn strip_call_context_args(args: &mut serde_json::Value) {
    let Some(obj) = args.as_object_mut() else {
        return;
    };
    for field in SELF_PERSPECTIVE_ARGS {
        obj.remove(field);
    }
    // `model_id` is the reserved operator label: `author_from_args` has already
    // captured it into the author context, so strip it as a context field. This
    // lets any dispatcher tool (whose per-action specs do not list `model_id`)
    // accept it without a spurious unexpected-field rejection; flat tools that
    // want it (e.g. core_derive) read it from `ctx.caller().model_id`.
    obj.remove(MODEL_ID_ARG);
}

/// Whether `scope` admits a host tool, which is flat: its key is its name as
/// a [`ToolName`], and its declaration is the host's, for every audience (the
/// host lists its tools per caller). A served name is a key (the host tool
/// list checked it), so a name that is not is held by no palette.
fn host_tool_in_scope(capabilities: &CapabilitySet, name: &str, effect: ToolEffect) -> bool {
    match ToolName::parse(name) {
        Ok(name) => capabilities.admits(
            &ScopeKey::Tool(name),
            proxiima_core::KeyDeclaration::shared(Some(effect)),
        ),
        Err(_) => false,
    }
}

/// Whether this caller may see one host tool: both policies admit it, its
/// declaration permits the owner role, and every listing behavior shows it.
fn host_tool_allowed_for_auth(caller: Caller<'_>, tool: &HostTool) -> bool {
    let in_scope = caller.auth.map_or(UNAUTHENTICATED_SCOPE_ALLOWS, |ctx| {
        host_tool_in_scope(ctx.authz.capabilities(), &tool.name, tool.effect)
    });
    in_scope
        && owner_role_allows(caller.auth, tool.call_marker().owner_access())
        && caller.behaviors_show(&ToolDescriptorView::host(
            &tool.name,
            &tool.description,
            tool.effect,
        ))
}

/// A host tool's `tools/list` entry; `None` (and a warning) when its
/// input schema is not a JSON object or carries a keyword under Proxiima's
/// reserved `x-proxiima-` prefix
/// (`Proxiima.ToolSurface.wireExtensionAdmitted`), or its output schema
/// admits non-objects. Any other `x-` keyword is the host's and goes out
/// unchanged.
/// Its output schema goes out as registered tools' do: validation only.
/// Its hints are [`ToolAnnotations::host`] of its effect, plus the
/// `openWorldHint` it declares; its `title` goes out as the tool's and the
/// annotations' title, and its `_meta` as given.
fn host_tool_metadata(mut tool: HostTool) -> Option<Tool> {
    let output = match host_wire_output_schema(tool.output_schema.as_mut()) {
        Ok(output) => output,
        Err(error) => {
            tracing::warn!(tool = %tool.name, error = %error, "host tool output schema must describe JSON objects; not listed");
            return None;
        }
    };
    if let Some(keyword) = proxiima_core::spiice::host_schema_reserved_keyword(&tool.args_schema) {
        tracing::warn!(tool = %tool.name, keyword, "host tool input schema carries a keyword under Proxiima's reserved `x-proxiima-` prefix; not listed");
        return None;
    }
    let serde_json::Value::Object(args) = tool.args_schema else {
        tracing::warn!(tool = %tool.name, "host tool input schema must be a JSON object; not listed");
        return None;
    };
    let mut listed = titled(
        Tool::new(
            Cow::Owned(provider_safe_tool_name(&tool.name)),
            Cow::Owned(tool.description),
            Arc::new(args),
        ),
        &tool.title,
        Some(ToolAnnotations {
            open_world: Some(tool.open_world),
            ..ToolAnnotations::host(tool.effect)
        }),
    );
    if let Some(output) = output {
        listed = listed.with_raw_output_schema(Arc::new(output));
    }
    if let Some(meta) = tool.meta {
        listed = listed.with_meta(MetaObject(meta));
    }
    Some(listed)
}

/// The wire form of a host tool's output schema: `None` for a tool that
/// declares none, the reason for one that does not describe JSON objects.
fn host_wire_output_schema(
    schema: Option<&mut serde_json::Value>,
) -> Result<Option<JsonObject>, String> {
    let Some(schema) = schema else {
        return Ok(None);
    };
    normalize_mcp_output_schema(schema)?;
    Ok(Some(wire_output_schema()))
}

/// The `outputSchema` every listed tool carries: [`mcp_wire_output_schema`].
fn wire_output_schema() -> JsonObject {
    rmcp::model::object(mcp_wire_output_schema())
}

#[cfg(test)]
#[path = "handler/output_contract_tests.rs"]
mod output_contract_tests;

#[cfg(test)]
#[path = "handler_tests.rs"]
mod tests;

#[cfg(test)]
mod observed_tests;
