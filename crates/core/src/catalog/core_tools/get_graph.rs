//! `core/get_graph` — single-shot read of owner graph metadata plus
//! static catalogs.
//!
//! There is no edge-type catalog here: the edge kinds are the variants of
//! [`crate::edge::EdgeKind`], not a registry a client has to enumerate.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::list_schemas::{SchemaItem, schema_item};
use super::list_substrate_tools::{SubstrateToolItem, scoped_substrate_tools};
use crate::engine::GetGraphReadRequest;
use crate::{ToolCtx, ToolError};

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct GetGraphArgs {}

#[derive(Debug, Serialize, JsonSchema)]
pub struct GetGraphOutput {
    /// Whether this Owner's memories route to an embedding client
    /// (semantic/hybrid search can embed queries for it). Note: `true` does NOT imply stored vectors exist —
    /// check `pending_embedding_jobs`.
    pub embeddings_client_configured: bool,
    /// Counts the owner's embedding jobs in `pending` or `processing` state
    /// across all embedding models; excludes permanently-`failed` jobs, so `0`
    /// means no retryable/in-flight backlog remains (not a proof that every
    /// memory and Goal embedded successfully).
    pub pending_embedding_jobs: u64,
    /// Counts the owner's embedding jobs in a terminal state: `failed` (retries
    /// exhausted) and `failed_permanent` (the provider refuses the input). A
    /// non-zero value means some memories or Goals are stuck without a vector,
    /// or with the one they had before a refresh — an operator signal on this
    /// readiness resource. A `reconcile` requeues the
    /// `failed` ones; it does not requeue `failed_permanent` ones.
    pub failed_embedding_jobs: u64,
    /// Static schema catalog from the frozen `SpiiceRegistry`.
    pub schemas: Vec<SchemaItem>,
    /// Dispatchable substrate and spiice-registered MCP tool ids.
    pub substrate_tools: Vec<SubstrateToolItem>,
}

/// # Errors
///
/// Returns storage, engine, or projection failures.
pub async fn get_graph(ctx: ToolCtx, _args: GetGraphArgs) -> Result<GetGraphOutput, ToolError> {
    let engine = ctx.engine();
    let graph = engine
        .get_graph(ctx.authz(), &GetGraphReadRequest { owner: ctx.owner() })
        .await?;
    // Routed only after the read is authorized; a route the host refuses
    // reports the same as no route.
    let embeddings_client_configured = engine
        .search_route(&ctx.owner())
        .await
        .current_client()
        .is_some();

    let schemas = ctx
        .registry()
        .list()
        .into_iter()
        .map(|info| schema_item(ctx.registry(), &info))
        .collect();

    let substrate_tools = scoped_substrate_tools(&ctx);

    Ok(GetGraphOutput {
        embeddings_client_configured,
        pending_embedding_jobs: graph.pending_embedding_jobs,
        failed_embedding_jobs: graph.failed_embedding_jobs,
        schemas,
        substrate_tools,
    })
}
