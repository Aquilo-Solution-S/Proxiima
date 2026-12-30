use super::chosen::{ChosenArgs, Refused, on_each};
use crate::catalog::{OmittedSpace, Replay, ToolEffect};
use crate::protocol::tool as protocol_tool;
use crate::{Tool, ToolCtx, ToolError};
use schemars::JsonSchema;
use serde::Serialize;

#[derive(Debug, Serialize, JsonSchema)]
pub struct ForgetOutput {
    pub forgotten: Vec<String>,
    /// Absent when every one was forgotten.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<Refused>,
}

#[derive(Debug)]
pub struct ForgetTool;

impl Tool for ForgetTool {
    const OPEN_WORLD: bool = false;
    const NAME: &'static str = protocol_tool::CORE_FORGET;
    const TITLE: &'static str = "Forget memories or Goals";
    const DESCRIPTION: &'static str =
        "Hide memory versions or closed Goals in one call until core_restore; erase removes them.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Destructive(Replay::NonIdempotent));
    const OMITTED_SPACE: OmittedSpace = OmittedSpace::Memory;
    type Args = ChosenArgs;
    type Output = ForgetOutput;

    fn call(
        ctx: ToolCtx,
        args: ChosenArgs,
    ) -> futures::future::BoxFuture<'static, Result<ForgetOutput, ToolError>> {
        Box::pin(async move {
            let (forgotten, refused) = on_each(&ctx, &args, |one| {
                Box::pin(async move {
                    let engine = one.ctx.engine();
                    match (one.goal().await?, one.space) {
                        (Some(goal), _) => engine.forget_goal(one.authz, &goal).await?,
                        (None, Some(space)) => {
                            engine.forget_memory(one.authz, space, one.id).await?;
                        }
                        (None, None) => {
                            engine.forget_memory_in_its_space(one.authz, one.id).await?;
                        }
                    }
                    Ok(())
                })
            })
            .await?;
            Ok(ForgetOutput {
                forgotten: forgotten.into_iter().map(|(id, ())| id).collect(),
                refused,
            })
        })
    }
}
