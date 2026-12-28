//! `proxiima://memories/counts` — how many current memories the caller can
//! read, by kind.
//!
//! One per series head for Fact, Abstraction and Perspective and one per Goal
//! in any state, so a stateful series counts once however many versions it
//! has. A cheap pull for a client that wants the size of its memory before it
//! pages one.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::memory_spaces::{SpaceDefault, resolve_space_owner};
use crate::read_models::MemoryCounts;
use crate::{ToolCtx, ToolError};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryCountsArgs {
    /// Space key from `core_memory_spaces`: counts what the caller reads in it
    /// alone. Omit to count every readable space together, with the Goals and
    /// memories shared from elsewhere.
    pub space: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct MemoryCountsOutput {
    /// Every kind is present, zero when the caller can read none of it.
    pub counts: MemoryCounts,
}

/// # Errors
///
/// Returns an unknown space, authorization (`Forbidden` for a context that
/// reads nothing, there or in `space`) or storage failures.
pub async fn memory_counts(
    ctx: ToolCtx,
    args: MemoryCountsArgs,
) -> Result<MemoryCountsOutput, ToolError> {
    let mut reader = ctx.engine().row_reader(ctx.authz()).await?;
    if let Some(space) = args.space.as_deref() {
        let space = resolve_space_owner(&ctx, Some(space), SpaceDefault::Current)?;
        reader = reader.of_owner(space.owner)?;
    }
    let counts = reader.memory_counts().await?;
    Ok(MemoryCountsOutput { counts })
}
