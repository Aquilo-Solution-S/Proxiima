use crate::EdgeKind;
use crate::catalog::{Replay, ToolEffect};
use crate::goal_collaboration::{ForkMemoryRequest, MemoryDestination};
use crate::protocol::tool as protocol_tool;
use crate::storage_ports::other_stores::ReadOrigin;
use crate::verbs::idempotency::IdempotencyKey;
use crate::{Tool, ToolCtx, ToolError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ForkArgs {
    /// Exact memory version UUID to copy.
    pub source: String,
    /// Exactly one destination is required. An owner UUID creates a new
    /// durable owner series; a Goal UUID uses that Goal's working binding.
    pub owner: Option<String>,
    /// Destination Goal UUID. Its working binding receives the copy. Omit when `owner` is set.
    pub working_goal: Option<String>,
    /// Optional idempotency key (1-180 chars). The same key replays this copy.
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ForkOutput {
    pub memory: String,
    pub series: String,
    pub forked_from: String,
    pub idempotent_replay: bool,
}

#[derive(Debug)]
pub struct ForkTool;

impl Tool for ForkTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_FORK;
    const TITLE: &'static str = "Fork a memory version";
    const DESCRIPTION: &'static str = "Create an independently owned Abstraction or Perspective series from one exact version. A typed schema must opt in; source fork permission and destination write permission are both required.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Disclose(Replay::NonIdempotent));
    type Args = ForkArgs;
    type Output = ForkOutput;

    fn call(
        ctx: ToolCtx,
        args: ForkArgs,
    ) -> futures::future::BoxFuture<'static, Result<ForkOutput, ToolError>> {
        Box::pin(async move {
            let source = ctx.resolve_memory(&args.source)?;
            let destination = match (args.owner, args.working_goal) {
                (Some(owner), None) => MemoryDestination::Owner(crate::OwnerId::new(
                    crate::catalog::ids::parse_wire_uuid(&owner)?,
                )),
                (None, Some(goal)) => MemoryDestination::WorkingGoal(crate::GoalHandle::new(
                    crate::catalog::ids::parse_wire_uuid(&goal)?,
                )),
                (None, None) | (Some(_), Some(_)) => {
                    return Err(ToolError::InvalidInput(
                        "provide exactly one of owner or working_goal".into(),
                    ));
                }
            };
            let request_id =
                IdempotencyKey::optional_or_generated("memory_fork", args.idempotency_key)
                    .map_err(ToolError::InvalidInput)?;
            let other_store_pins = restated_other_store_pins(&ctx, source).await?;
            let outcome = ctx
                .engine()
                .fork_memory(
                    ctx.authz(),
                    &ForkMemoryRequest {
                        source,
                        destination,
                        request_id,
                        other_store_pins,
                    },
                )
                .await
                .map_err(ToolError::from)?;
            Ok(ForkOutput {
                memory: outcome.memory_id.into_inner().to_string(),
                series: outcome.handle.into_inner().to_string(),
                forked_from: outcome.forked_from.into_inner().to_string(),
                idempotent_replay: outcome.idempotent_replay,
            })
        })
    }
}

/// The source's origins and references in other stores, read again at their
/// source as the caller: the copy keeps another store's pin only as this read
/// admits it (`Proxiima.Goals.changeFactRead`).
async fn restated_other_store_pins(
    ctx: &ToolCtx,
    source: crate::MemoryId,
) -> Result<Vec<ReadOrigin>, ToolError> {
    let mut pins: Vec<uuid::Uuid> = ctx
        .engine()
        .row_reader(ctx.authz())
        .await?
        .external_edges(&[source])
        .await?
        .into_iter()
        .filter_map(|(_, target, kind)| match kind {
            EdgeKind::Origin | EdgeKind::Reference => Some(target),
            EdgeKind::Read => None,
        })
        .collect();
    pins.sort_unstable();
    pins.dedup();
    crate::catalog::core_tools::other_stores::resolve_remote_origins(ctx, &pins).await
}
