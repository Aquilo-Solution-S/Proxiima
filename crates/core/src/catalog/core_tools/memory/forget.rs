use crate::catalog::{OmittedSpace, Replay, ToolEffect};
use crate::protocol::tool as protocol_tool;
use crate::{Tool, ToolCtx, ToolError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ForgetArgs {
    #[schemars(description = "Memory UUID.")]
    pub memory: String,
    #[serde(default)]
    #[schemars(
        description = "Memory space key from core_memory_spaces. Omit for the memory's own space."
    )]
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
    const TITLE: &'static str = "Forget a memory";
    const DESCRIPTION: &'static str = "Hide a memory from search, recall, walks and other stores until core_restore; erase removes it.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Destructive(Replay::NonIdempotent));
    const OMITTED_SPACE: OmittedSpace = OmittedSpace::Memory;
    type Args = ForgetArgs;
    type Output = ForgetOutput;

    fn call(
        ctx: ToolCtx,
        args: ForgetArgs,
    ) -> futures::future::BoxFuture<'static, Result<ForgetOutput, ToolError>> {
        Box::pin(async move {
            let memory_id = ctx.resolve_memory(&args.memory)?;
            let engine = ctx.engine();
            match args.space.as_deref() {
                Some(raw) => {
                    let (space, authz) =
                        super::super::memory_spaces::resolve_space_for_write(&ctx, Some(raw))?;
                    engine.forget_memory(&authz, space.owner, memory_id).await?;
                }
                None => {
                    engine
                        .forget_memory_in_its_space(ctx.authz(), memory_id)
                        .await?;
                }
            }
            Ok(ForgetOutput {
                ok: true,
                memory: args.memory,
            })
        })
    }
}
