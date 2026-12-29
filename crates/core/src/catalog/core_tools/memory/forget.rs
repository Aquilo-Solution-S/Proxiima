use crate::catalog::{OmittedSpace, Replay, ToolEffect};
use crate::protocol::tool as protocol_tool;
use crate::{GoalId, Tool, ToolCtx, ToolError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ForgetArgs {
    #[schemars(description = "Memory or Goal UUID.")]
    pub memory: String,
    #[serde(default)]
    #[schemars(description = "Space key from core_memory_spaces. Omit for its own.")]
    pub space: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ForgetOutput {
    pub ok: bool,
    pub memory: String,
}

#[derive(Debug)]
pub struct ForgetTool;

impl Tool for ForgetTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_FORGET;
    const TITLE: &'static str = "Forget a memory or Goal";
    const DESCRIPTION: &'static str = "Hide a memory version or whole closed Goal from every read until core_restore; erase removes it.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Destructive(Replay::NonIdempotent));
    const OMITTED_SPACE: OmittedSpace = OmittedSpace::Memory;
    type Args = ForgetArgs;
    type Output = ForgetOutput;

    fn call(
        ctx: ToolCtx,
        args: ForgetArgs,
    ) -> futures::future::BoxFuture<'static, Result<ForgetOutput, ToolError>> {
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
            match (goal, &space) {
                (Some(goal), _) => engine.forget_goal(authz, &goal).await?,
                (None, Some((space, authz))) => {
                    engine.forget_memory(authz, space.owner, named).await?;
                }
                (None, None) => engine.forget_memory_in_its_space(authz, named).await?,
            }
            Ok(ForgetOutput {
                ok: true,
                memory: args.memory,
            })
        })
    }
}
