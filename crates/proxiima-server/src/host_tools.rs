//! Host-served MCP tools: tools a host lists and runs beside the frozen
//! spiice registry, through the same scope gate and request behaviors.

use async_trait::async_trait;
use proxiima_core::ToolError;
use proxiima_core::catalog::{ToolAnswer, ToolCall, ToolEffect, ToolReply};
use proxiima_core::{HostToolCall, OwnerNeed, SpiiceServices};

use crate::auth::AuthContext;

/// Longest host `instructions` contribution served, in characters. A longer
/// one is omitted with a warning, as an invalid host tool is.
pub const MAX_HOST_INSTRUCTIONS_CHARS: usize =
    proxiima_core::ledger!(Proxiima.ToolSurface.maxHostInstructionsChars);

/// One tool a host serves. Flat: its palette key is its name, and the
/// scope gate classifies it by its `effect`.
///
/// Built with [`Self::new`] and the `with_*` setters; the struct is
/// `#[non_exhaustive]`, so a field added later does not break a host.
///
/// ```compile_fail
/// let _tool = proxiima_server::HostTool {
///     name: "host_tool".into(),
///     title: "Host tool".into(),
///     description: "a tool".into(),
///     args_schema: serde_json::json!({"type": "object"}),
///     output_schema: None,
///     effect: proxiima_core::ToolEffect::ReadOnly,
///     meta: None,
///     open_world: false,
///     services: proxiima_core::SpiiceServices::default(),
/// };
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct HostTool {
    /// Canonical and wire name: 1..=[`MAX_HOST_TOOL_NAME_CHARS`] characters
    /// of `[A-Za-z0-9_.-]`, so it is never a `tool:action` leaf or a
    /// `resource:` scope key. A name the spiice registry serves (canonical or
    /// wire), a repeat, or a malformed name is not served; see
    /// [`ToolHost::host_tools_for`](crate::ToolHost::host_tools_for).
    ///
    /// [`MAX_HOST_TOOL_NAME_CHARS`]: crate::MAX_HOST_TOOL_NAME_CHARS
    pub name: String,
    /// The short name a person reads for the tool, served as its `title`
    /// and `annotations.title`; the name until [`Self::with_title`] sets one.
    pub title: String,
    pub description: String,
    pub args_schema: serde_json::Value,
    /// Object schema; unions of object branches are normalized on `tools/list`.
    /// Invalid output schemas are omitted from the list with a warning.
    /// A tool that declares one answers [`ToolReply::Structured`] or
    /// [`ToolReply::Failure`]; a [`ToolReply::Content`] or
    /// [`ToolReply::StructuredFailure`] reply from it is an internal error.
    /// `None` for a tool that answers with content or a structured failure.
    pub output_schema: Option<serde_json::Value>,
    /// What the tool does; its MCP hints are
    /// [`ToolAnnotations::host`](proxiima_core::ToolAnnotations::host),
    /// the only source of `readOnlyHint`, `destructiveHint` and
    /// `idempotentHint`.
    pub effect: ToolEffect,
    /// The tool's `_meta` on `tools/list`.
    pub meta: Option<serde_json::Map<String, serde_json::Value>>,
    /// `openWorldHint`: whether the tool can reach outside the deployment,
    /// which [`ToolEffect`] says nothing about. Required at
    /// [`Self::new`], so every host tool states all three hints.
    pub open_world: bool,
    /// Values a call resolved to this entry carries: they join the call's
    /// request services beside
    /// [`HostToolCall`](proxiima_core::HostToolCall), taken from the list
    /// the call was resolved against, so [`HostTools::call`] and every
    /// request behavior read the entry the scope gate judged without listing
    /// again. Proxiima neither reads them nor lists them. A type the call's
    /// services already hold (`HostToolCall`, a request or boot service) is
    /// an internal error.
    pub services: SpiiceServices,
    /// What the tool asks of the owner (see [`Self::with_goal_work`]).
    pub need: OwnerNeed,
    /// What the tool's answer is (see [`Self::with_answer`]).
    pub answer: ToolAnswer,
}

impl HostTool {
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        args_schema: serde_json::Value,
        effect: ToolEffect,
        open_world: bool,
    ) -> Self {
        let name = name.into();
        Self {
            title: name.clone(),
            name,
            description: description.into(),
            args_schema,
            output_schema: None,
            effect,
            meta: None,
            open_world,
            services: SpiiceServices::default(),
            need: OwnerNeed::Memory,
            answer: ToolAnswer::Value,
        }
    }

    /// Set the tool's title (see [`Self::title`]).
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// Declare an output schema (see [`Self::output_schema`]).
    #[must_use]
    pub fn with_output_schema(mut self, output_schema: serde_json::Value) -> Self {
        self.output_schema = Some(output_schema);
        self
    }

    /// Set the tool's `_meta`.
    #[must_use]
    pub fn with_meta(mut self, meta: serde_json::Map<String, serde_json::Value>) -> Self {
        self.meta = Some(meta);
        self
    }

    /// Set the services a call resolved to this entry carries (see [`Self::services`]).
    #[must_use]
    pub fn with_services(mut self, services: SpiiceServices) -> Self {
        self.services = services;
        self
    }

    /// Declare the tool's writes [Goal work](OwnerNeed::GoalWork) on the
    /// owner a call selects.
    #[must_use]
    pub const fn with_goal_work(mut self) -> Self {
        self.need = OwnerNeed::GoalWork;
        self
    }

    /// Declare what the tool's answer is (see [`ToolAnswer`]).
    #[must_use]
    pub const fn with_answer(mut self, answer: ToolAnswer) -> Self {
        self.answer = answer;
        self
    }

    /// The marker a call resolved to this entry carries; the scope gate and
    /// every listing read the tool's declaration from it.
    pub(crate) fn call_marker(&self) -> HostToolCall {
        let marker = HostToolCall::new(self.name.clone(), self.effect).with_answer(self.answer);
        match self.need {
            OwnerNeed::Memory => marker,
            OwnerNeed::GoalWork => marker.with_goal_work(),
        }
    }
}

/// A host's tool source, registered on the runtime builder
/// (`RuntimeBuilder::host_tools`) or on [`ToolHost::with_host_tools`].
///
/// `tools/list` shows what [`Self::list`] returns for the caller, filtered
/// by the caller's palette, owner role and every request behavior's
/// `visible`, like every registry tool. `tools/call` runs a listed tool
/// through the registry's request behaviors (scope gate first) with
/// [`Self::call`] as the terminal; the call's services carry an
/// [`HostToolCall`](proxiima_core::HostToolCall) and the resolved entry's
/// [`services`](HostTool::services). Each call resolves its name once.
///
/// [`ToolHost::with_host_tools`]: crate::ToolHost::with_host_tools
#[async_trait]
pub trait HostTools: Send + Sync + std::fmt::Debug {
    /// The tools `auth` may see. Called once per `tools/list`, and by the
    /// default [`Self::resolve`]; a tool it does not return for this caller
    /// is not callable by them.
    ///
    /// # Errors
    ///
    /// Any [`ToolError`]; it fails the `tools/list`, or the `tools/call`
    /// that needed the catalog, with the JSON-RPC error a registry tool's
    /// would map to. Proxiima never degrades to an empty list: a host that
    /// wants one on a failed read returns `Ok(Vec::new())`.
    async fn list(&self, auth: &AuthContext) -> Result<Vec<HostTool>, ToolError>;

    /// The tool named `name` that [`Self::list`] returns for `auth`, if any.
    /// Called once per `tools/call` of a name the registry does not serve. A
    /// host whose listing reads per-tool state answers the one name here, so
    /// a call costs what it calls. Default: [`Self::list`], then its entry
    /// of that name.
    ///
    /// # Errors
    ///
    /// Any [`ToolError`]; it fails the `tools/call`, as a failed
    /// [`Self::list`] does.
    async fn resolve(&self, auth: &AuthContext, name: &str) -> Result<Option<HostTool>, ToolError> {
        Ok(self
            .list(auth)
            .await?
            .into_iter()
            .find(|tool| tool.name == name))
    }

    /// Run one listed tool. `call.name` is the canonical name; `call.ctx`
    /// is the caller's tool context (owner, authorization, services,
    /// engine).
    ///
    /// A tool that ran answers with a [`ToolReply`]: [`ToolReply::Failure`]
    /// for a failure the model should read and retry, or
    /// [`ToolReply::StructuredFailure`] when the failure also carries an
    /// object a program reads. The `Err` side is for a call the tool refuses
    /// or cannot answer. An error of kind
    /// [`InvalidInput`](proxiima_core::ToolErrorKind::InvalidInput) or
    /// [`NotFound`](proxiima_core::ToolErrorKind::NotFound) reaches the model
    /// as a result too; [`ToolError`] says how MCP answers each error, a
    /// registry tool's and a host tool's alike.
    ///
    /// # Errors
    ///
    /// Any [`ToolError`]. A [`ToolReply::Structured`] value must be a JSON
    /// object, and a [`ToolReply::Content`] or
    /// [`ToolReply::StructuredFailure`] reply is refused from a tool that
    /// declared an output schema; either is logged and returned as a
    /// redacted internal error.
    async fn call(&self, call: ToolCall) -> Result<ToolReply, ToolError>;

    /// Text this host adds to the server `instructions` `initialize` and
    /// `server/discover` return for `auth`, after Proxiima's generated text
    /// (alone when that is empty). Longer than
    /// [`MAX_HOST_INSTRUCTIONS_CHARS`] it is omitted with a warning.
    /// Default: none.
    async fn instructions(&self, _auth: &AuthContext) -> Option<String> {
        None
    }
}
