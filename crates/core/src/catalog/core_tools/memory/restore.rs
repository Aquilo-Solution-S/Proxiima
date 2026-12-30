use super::chosen::{ChosenArgs, Refused, on_each};
use crate::catalog::{OmittedSpace, Replay, ToolEffect};
use crate::protocol::tool as protocol_tool;
use crate::{Tool, ToolCtx, ToolError};
use schemars::JsonSchema;
use serde::Serialize;

#[derive(Debug, Serialize, JsonSchema)]
pub struct RestoreOutput {
    pub restored: Vec<String>,
    /// What was not forgotten. Absent when there is none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub already_live: Vec<String>,
    /// Absent when none was refused.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<Refused>,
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
        "Bring back in one call what core_forget hid: proxiima://memories/forgotten lists it.";
    // A Fact of a Goal's change that was forgotten before its Goal comes back by itself,
    // and only once the Goal is there. A list that names the Fact first restores the Goal
    // alone, and made again the Fact.
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::Additive(Replay::NonIdempotent));
    const OMITTED_SPACE: OmittedSpace = OmittedSpace::Memory;
    type Args = ChosenArgs;
    type Output = RestoreOutput;

    fn call(
        ctx: ToolCtx,
        args: ChosenArgs,
    ) -> futures::future::BoxFuture<'static, Result<RestoreOutput, ToolError>> {
        Box::pin(async move {
            let (done, refused) = on_each(&ctx, &args, |one| {
                Box::pin(async move {
                    let engine = one.ctx.engine();
                    Ok(match (one.goal().await?, one.space) {
                        (Some(goal), _) => engine.restore_goal(one.authz, &goal).await?,
                        (None, Some(space)) => {
                            engine.restore_memory(one.authz, space, one.id).await?
                        }
                        (None, None) => {
                            engine
                                .restore_memory_in_its_space(one.authz, one.id)
                                .await?
                        }
                    })
                })
            })
            .await?;
            let (restored, live): (Vec<_>, Vec<_>) = done.into_iter().partition(|(_, was)| *was);
            let ids = |part: Vec<(String, bool)>| part.into_iter().map(|(id, _)| id).collect();
            Ok(RestoreOutput {
                restored: ids(restored),
                already_live: ids(live),
                refused,
            })
        })
    }
}
