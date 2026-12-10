//! The stock host's `core_read_url` (`Proxiima.Citations.readUrlTool`): one
//! signed GET of one cited file on the store's public endpoint
//! (`Proxiima.Citations.signedLinkSeconds`), for a reader the delivery
//! admission bound to `Proxiima.Citations.readUrlOperation` admits.
//!
//! Only [`Proxiima::run`](crate::Proxiima::run) serves it, beside the app's
//! own host tools, and only with an object store and a public endpoint. The
//! registry gains no tool: a host that embeds the engine answers this name
//! itself.

use std::sync::Arc;

use async_trait::async_trait;
use proxiima_blob_s3::ReadLinkSigner;
use proxiima_core::catalog::{ToolCall, ToolEffect, ToolReply, parse_wire_uuid};
use proxiima_core::storage_ports::{
    CitedBlobDeliveryRequest, CitedBlobDeliveryService, CitedBlobReadError, CitedBlobReadService,
};
use proxiima_core::{DelegationRuntimeAuthority, OwnerId, ScopeKey, ToolError};
use proxiima_server::{AuthContext, HostTool, HostTools};
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::{ProxiimaError, ProxiimaHost};

/// The tool's name.
const READ_URL_TOOL: &str = proxiima_core::ledger!(Proxiima.Citations.readUrlTool);

/// The one answer for a file this reader does not read: an object that does
/// not exist and one the reader may not read are indistinguishable.
const NOT_READABLE: &str = "no cited file this reader may read";

/// Delivery admission and the signer of its links, bound once at boot.
pub(crate) struct ReadUrl {
    delivery: CitedBlobDeliveryService,
    signer: ReadLinkSigner,
}

impl std::fmt::Debug for ReadUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReadUrl")
            .field("delivery", &self.delivery)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadUrlArgs {
    cited_object_id: String,
    space: String,
}

impl ReadUrl {
    /// Bind the link to `host`'s delivery admission. `None` without an object
    /// store or a public endpoint: then no link is signed.
    ///
    /// # Errors
    ///
    /// [`ProxiimaError::Config`] when the admitting read is not a registered
    /// read of this runtime.
    pub(crate) fn bind(
        host: &ProxiimaHost,
        authority: &DelegationRuntimeAuthority,
    ) -> Result<Option<Self>, ProxiimaError> {
        let Some(signer) = host
            .blobs
            .as_ref()
            .and_then(proxiima_blob_s3::CitedBlobStore::read_link_signer)
        else {
            return Ok(None);
        };
        let Some(read) = host.services.get::<CitedBlobReadService>() else {
            return Ok(None);
        };
        let operation = ScopeKey::parse(proxiima_core::ledger!(
            Proxiima.Citations.readUrlOperation
        ))
        .map_err(|error| ProxiimaError::Config(format!("core_read_url operation: {error}")))?;
        let delivery =
            CitedBlobDeliveryService::bind((*read).clone(), &host.registry, operation, authority)
                .map_err(|error| ProxiimaError::Config(format!("core_read_url: {error}")))?;
        Ok(Some(Self { delivery, signer }))
    }

    fn tool() -> HostTool {
        HostTool::new(
            READ_URL_TOOL,
            "A download link for a file a Fact cites: one signed GET of the file, valid for \
             five minutes. Anyone holding the link can fetch the file until it expires; ask \
             again for a new one.",
            json!({
                "type": "object",
                "properties": {
                    "cited_object_id": {
                        "type": "string",
                        "format": "uuid",
                        "description": "The cited object the Fact's citation names.",
                    },
                    "space": {
                        "type": "string",
                        "format": "uuid",
                        "description": "The owner the file belongs to: the Fact owner's id.",
                    },
                },
                "required": ["cited_object_id", "space"],
                "additionalProperties": false,
            }),
            ToolEffect::ReadOnly,
            false,
        )
        .with_title("File download link")
        .with_output_schema(json!({
            "type": "object",
            "properties": {
                "read_url": {"type": "string", "description": "The signed download URL."},
                "expires_at": {
                    "type": "string",
                    "format": "date-time",
                    "description": "When the link stops working, RFC 3339.",
                },
                "filename": {"type": "string"},
                "mime": {"type": "string"},
                "byte_len": {"type": "integer", "minimum": 0},
            },
            "required": ["read_url", "expires_at", "filename", "mime", "byte_len"],
            "additionalProperties": false,
        }))
    }

    /// Admit this one request, then sign one link, at the clock's `now`.
    async fn answer(&self, call: ToolCall, now: OffsetDateTime) -> Result<ToolReply, ToolError> {
        let args: ReadUrlArgs = serde_json::from_value(call.args)
            .map_err(|error| ToolError::InvalidInput(error.to_string()))?;
        let request = CitedBlobDeliveryRequest::Owner {
            owner: OwnerId::from(parse_wire_uuid(&args.space)?),
            cited_object_id: parse_wire_uuid(&args.cited_object_id)?,
        };
        let admission = self
            .delivery
            .authorize_delivery(call.ctx.authz(), request)
            .await
            .map_err(|error| match error {
                CitedBlobReadError::AccessDenied | CitedBlobReadError::NotFound => {
                    ToolError::Failure(NOT_READABLE.to_owned())
                }
                CitedBlobReadError::NotCarried { .. } => ToolError::Failure(error.to_string()),
                CitedBlobReadError::Unavailable(_)
                | CitedBlobReadError::TooLarge { .. }
                | CitedBlobReadError::IntegrityMismatch(_) => ToolError::Other(error.to_string()),
            })?;
        let link = self
            .signer
            .sign(admission, now)
            .await
            .map_err(|error| ToolError::Other(error.to_string()))?;
        let expires_at = link
            .expires_at
            .format(&Rfc3339)
            .map_err(|error| ToolError::Other(error.to_string()))?;
        Ok(ToolReply::Structured(json!({
            "read_url": link.read_url,
            "expires_at": expires_at,
            "filename": link.filename,
            "mime": link.mime,
            "byte_len": link.byte_len,
        })))
    }
}

/// The host tools [`Proxiima::run`](crate::Proxiima::run) serves: the stock
/// host's `core_read_url` and the app's own.
#[derive(Debug)]
pub(crate) struct StockHostTools {
    read_url: ReadUrl,
    app: Option<Arc<dyn HostTools>>,
}

impl StockHostTools {
    pub(crate) fn new(read_url: ReadUrl, app: Option<Arc<dyn HostTools>>) -> Self {
        Self { read_url, app }
    }
}

#[async_trait]
impl HostTools for StockHostTools {
    async fn list(&self, auth: &AuthContext) -> Result<Vec<HostTool>, ToolError> {
        let mut tools = vec![ReadUrl::tool()];
        if let Some(app) = &self.app {
            tools.extend(app.list(auth).await?);
        }
        Ok(tools)
    }

    async fn resolve(&self, auth: &AuthContext, name: &str) -> Result<Option<HostTool>, ToolError> {
        if name == READ_URL_TOOL {
            return Ok(Some(ReadUrl::tool()));
        }
        match &self.app {
            Some(app) => app.resolve(auth, name).await,
            None => Ok(None),
        }
    }

    async fn call(&self, call: ToolCall) -> Result<ToolReply, ToolError> {
        if call.name == READ_URL_TOOL {
            return self.read_url.answer(call, OffsetDateTime::now_utc()).await;
        }
        match &self.app {
            Some(app) => app.call(call).await,
            None => Err(ToolError::NotFound(format!("tool {} not found", call.name))),
        }
    }

    async fn instructions(&self, auth: &AuthContext) -> Option<String> {
        self.app.as_ref()?.instructions(auth).await
    }
}
