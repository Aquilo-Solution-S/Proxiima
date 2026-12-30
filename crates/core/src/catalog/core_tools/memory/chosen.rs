//! What `core_forget` and `core_restore` act on: one memory or Goal, or a list.

use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::super::get_memories::{MAX_BATCH_GET_MEMORIES, distinct_ids};
use super::super::memory_spaces::resolve_space_for_write;
use crate::catalog::ToolErrorKind;
use crate::{AuthzContext, ForgettableGoal, GoalId, MemoryId, OwnerId, ToolCtx, ToolError};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ChosenArgs {
    #[schemars(
        schema_with = "one_or_more",
        description = "UUID of a memory or Goal, or a list."
    )]
    pub memory: OneOrMore,
    #[serde(default)]
    #[schemars(description = "Key from core_memory_spaces. Omit for their own.")]
    pub space: Option<String>,
}

/// One schema that declares its types, since a client may refuse a field without one.
fn one_or_more(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": ["string", "array"],
        "items": {"type": "string"},
        "maxItems": MAX_BATCH_GET_MEMORIES
    })
}

#[derive(Debug, Deserialize)]
#[serde(untagged, expecting = "expected a UUID or a list of UUIDs")]
pub enum OneOrMore {
    One(String),
    More(Vec<String>),
}

/// One the call left as it was.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Refused {
    pub memory: String,
    pub why: String,
}

/// One chosen id with the access it is acted on with.
pub(super) struct Chosen<'a> {
    pub ctx: &'a ToolCtx,
    pub authz: &'a AuthzContext,
    /// The space the call named.
    pub space: Option<OwnerId>,
    pub id: MemoryId,
}

impl Chosen<'_> {
    /// The Goal the id names, where it names one the caller may forget.
    pub(super) async fn goal(&self) -> Result<Option<ForgettableGoal>, ToolError> {
        let id = GoalId::new(self.id.into_inner());
        Ok(self.ctx.engine().forgettable_goal(self.authz, id).await?)
    }
}

/// Act on each chosen id in the order named, each in a transaction of its own: one that is
/// refused keeps none of the others back. The refusal of a single id is the call's own,
/// and so is a fault of the server, after which the same call can be made again.
pub(super) async fn on_each<T>(
    ctx: &ToolCtx,
    args: &ChosenArgs,
    act: impl for<'a> Fn(Chosen<'a>) -> BoxFuture<'a, Result<T, ToolError>>,
) -> Result<(Vec<(String, T)>, Vec<Refused>), ToolError> {
    let named = match &args.memory {
        OneOrMore::One(id) => std::slice::from_ref(id),
        OneOrMore::More(ids) => ids,
    };
    let chosen = distinct_ids(ctx, named)?;
    let space = args
        .space
        .as_deref()
        .map(|raw| resolve_space_for_write(ctx, Some(raw)))
        .transpose()?;
    let authz = space.as_ref().map_or(ctx.authz(), |(_, authz)| authz);
    let (mut done, mut refused) = (Vec::new(), Vec::new());
    for (id, raw) in &chosen {
        let one = Chosen {
            ctx,
            authz,
            space: space.as_ref().map(|(space, _)| space.owner),
            id: *id,
        };
        match act(one).await {
            Ok(outcome) => done.push(((*raw).to_owned(), outcome)),
            Err(error) if chosen.len() == 1 || error.kind() == ToolErrorKind::Internal => {
                return Err(error);
            }
            Err(error) => refused.push(Refused {
                memory: (*raw).to_owned(),
                why: error.client_message(),
            }),
        }
    }
    Ok((done, refused))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::UserId;
    use crate::catalog::core_tools::memory_spaces::test_ctx::ctx_for;

    /// A fault of the server ends the call where it met it, and the same call made again
    /// goes on with the rest.
    #[tokio::test]
    async fn a_fault_ends_the_call_and_the_same_call_does_the_rest() {
        let ctx = ctx_for(UserId::new(uuid::Uuid::from_u128(1)), Vec::new());
        let ids: Vec<_> = (0..3)
            .map(|_| crate::new_memory_uuid(0).to_string())
            .collect();
        let args = ChosenArgs {
            memory: OneOrMore::More(ids.clone()),
            space: None,
        };
        let (done, faults) = (Mutex::new(Vec::new()), Mutex::new(1));
        let call = || {
            on_each(&ctx, &args, |one| {
                let id = one.id.into_inner().to_string();
                let mut done = done.lock().unwrap();
                let outcome = if done.contains(&id) {
                    Err(ToolError::NotFound("memory not found".into()))
                } else if id == ids[1] && std::mem::take(&mut *faults.lock().unwrap()) > 0 {
                    Err(ToolError::Other("the connection is lost".into()))
                } else {
                    done.push(id);
                    Ok(())
                };
                Box::pin(async move { outcome })
            })
        };
        let error = call().await.expect_err("the fault");
        assert_eq!(error.kind(), ToolErrorKind::Internal);
        assert_eq!(*done.lock().unwrap(), ids[..1], "nothing after the fault");

        let (rest, refused) = call().await.expect("made again");
        assert_eq!(rest, [(ids[1].clone(), ()), (ids[2].clone(), ())]);
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].memory, ids[0]);
    }
}
