use crate::catalog::{OmittedSpace, Replay, ToolEffect};
use crate::protocol::tool as protocol_tool;
use crate::{Tool, ToolCtx, ToolError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RestoreArgs {
    #[schemars(description = "Memory UUID.")]
    pub memory: String,
    #[serde(default)]
    #[schemars(
        description = "Memory space key from core_memory_spaces. Omit for the memory's own space."
    )]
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
    const TITLE: &'static str = "Restore a memory";
    const DESCRIPTION: &'static str = "Bring back a forgotten memory; a live one is unchanged.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Additive(Replay::Idempotent));
    const OMITTED_SPACE: OmittedSpace = OmittedSpace::Memory;
    type Args = RestoreArgs;
    type Output = RestoreOutput;

    fn call(
        ctx: ToolCtx,
        args: RestoreArgs,
    ) -> futures::future::BoxFuture<'static, Result<RestoreOutput, ToolError>> {
        Box::pin(async move {
            let memory_id = ctx.resolve_memory(&args.memory)?;
            let engine = ctx.engine();
            let restored = match args.space.as_deref() {
                Some(raw) => {
                    let (space, authz) =
                        super::super::memory_spaces::resolve_space_for_write(&ctx, Some(raw))?;
                    engine
                        .restore_memory(&authz, space.owner, memory_id)
                        .await?
                }
                None => {
                    engine
                        .restore_memory_in_its_space(ctx.authz(), memory_id)
                        .await?
                }
            };
            Ok(RestoreOutput {
                ok: true,
                memory: args.memory,
                restored,
            })
        })
    }
}
