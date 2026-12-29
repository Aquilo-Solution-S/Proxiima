use crate::catalog::{OmittedSpace, Replay, ToolEffect};
use crate::protocol::tool as protocol_tool;
use crate::{GoalId, Tool, ToolCtx, ToolError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RestoreArgs {
    #[schemars(description = "Memory or Goal UUID.")]
    pub memory: String,
    #[serde(default)]
    #[schemars(description = "Space key from core_memory_spaces. Omit for its own.")]
    pub space: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RestoreOutput {
    pub ok: bool,
    pub memory: String,
    /// The memory was forgotten and is back; false when it was already live.
    pub restored: bool,
}

/// The inverse of [`super::ForgetTool`], served as its own tool so its effect
/// is its own: it removes nothing, and restoring a live memory changes
/// nothing, so a palette or client can admit it apart from forget.
#[derive(Debug)]
pub struct RestoreTool;

impl Tool for RestoreTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_RESTORE;
    const TITLE: &'static str = "Undo a forget";
    const DESCRIPTION: &'static str =
        "Bring back what core_forget hid: proxiima://memories/forgotten lists it.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Additive(Replay::Idempotent));
    const OMITTED_SPACE: OmittedSpace = OmittedSpace::Memory;
    type Args = RestoreArgs;
    type Output = RestoreOutput;

    fn call(
        ctx: ToolCtx,
        args: RestoreArgs,
    ) -> futures::future::BoxFuture<'static, Result<RestoreOutput, ToolError>> {
        Box::pin(async move {
            let named = ctx.resolve_memory(&args.memory)?;
            let space = args
                .space
                .as_deref()
                .map(|raw| super::super::memory_spaces::resolve_space_for_write(&ctx, Some(raw)))
                .transpose()?;
            let authz = space.as_ref().map_or(ctx.authz(), |(_, authz)| authz);
            let engine = ctx.engine();
            let goal = engine
                .worked_goal(authz, GoalId::new(named.into_inner()))
                .await?;
            let restored = match (goal, &space) {
                (Some(goal), _) => engine.restore_goal(authz, &goal).await?,
                (None, Some((space, authz))) => {
                    engine.restore_memory(authz, space.owner, named).await?
                }
                (None, None) => engine.restore_memory_in_its_space(authz, named).await?,
            };
            Ok(RestoreOutput {
                ok: true,
                memory: args.memory,
                restored,
            })
        })
    }
}
