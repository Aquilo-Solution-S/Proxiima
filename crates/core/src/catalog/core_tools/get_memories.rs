//! `proxiima://memories` — batch memory read by UUIDs.
//!
//! Hydrates a bounded set of memory UUIDs in one call. Returns the visible
//! subset plus an explicit `missing` list; not-exists and not-visible are
//! deliberately indistinguishable, mirroring the single get. Ids on another
//! store that did not answer (failed, timed out, or answered for a different
//! memory) are listed in `unanswered` instead: retry them, they may exist.

use std::collections::{BTreeSet, HashMap};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::MemoryId;
use crate::engine::GetMemoriesReadRequest;
use crate::read_models::{DerivedMemoryKind, MemorySnapshot, RetractedGroundsSummary};
use crate::storage_ports::other_stores::{OtherStoresError, ReadAt, RemoteMemory, RemoteRead};
use crate::{ToolCtx, ToolError};

use super::get_memory::{
    GetMemoryOutput, VersionSelector, goal_uri, goals_to_read, project_memory_snapshot,
    project_remote_memory,
};

pub const MAX_BATCH_GET_MEMORIES: usize = crate::ledger!(Proxiima.Query.maxBatchMemoryIds);

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetMemoriesArgs {
    /// Memory references (bare UUIDs); at least one, at
    /// most 100 per call. On the resource, pass as the comma-separated
    /// `ids` query parameter.
    pub memories: Vec<String>,
    /// `exact` (default) reads each named version. `head` reads the newest
    /// readable version of each named version's series.
    #[serde(default)]
    pub version: VersionSelector,
}

impl GetMemoriesArgs {
    /// Validate the whole request before any reads. Count the supplied ids
    /// before deduplication and keep the first spelling of each UUID.
    fn requested(&self, ctx: &ToolCtx) -> Result<Vec<(MemoryId, &str)>, ToolError> {
        if self.memories.is_empty() {
            return Err(ToolError::InvalidInput(
                "provide at least one memory id".into(),
            ));
        }
        if self.memories.len() > MAX_BATCH_GET_MEMORIES {
            return Err(ToolError::InvalidInput(format!(
                "at most {MAX_BATCH_GET_MEMORIES} memory ids per call; got {}",
                self.memories.len()
            )));
        }
        let mut requested = Vec::with_capacity(self.memories.len());
        let mut seen = BTreeSet::new();
        for raw in &self.memories {
            let id = ctx.resolve_memory(raw)?;
            if seen.insert(id) {
                requested.push((id, raw.as_str()));
            }
        }
        Ok(requested)
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GetMemoriesOutput {
    /// Found memories, in request order (duplicate ids collapse into the
    /// first occurrence). Distinct requested versions can have the same head.
    pub memories: Vec<GetMemoryOutput>,
    /// Requested ids that do not exist or are not visible to the caller
    /// (deliberately indistinguishable), in request order. Includes ids on
    /// an unknown store (no existence leak).
    pub missing: Vec<String>,
    /// The requested ids that are Goals the caller reads, each as the
    /// resource to read it by (`proxiima://goal/{id}`), in request order.
    /// Absent when there is none. One that could not be told apart from an
    /// absent memory is in `missing`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub goals: Vec<String>,
    /// Requested ids on another store that did not answer in time (failed,
    /// timed out, or answered for a different memory), in request order.
    /// Retryable: nothing is known about whether they exist.
    pub unanswered: Vec<String>,
}

/// The read of `versions` in their order: `None` for none, and where the
/// caller's token does not offer this resource.
pub(super) fn memories_uri(ctx: &ToolCtx, versions: &[MemoryId]) -> Option<String> {
    const MEMORIES: &crate::spiice::ResourceContract =
        crate::spiice::spiice0::resource(crate::protocol::resource::MEMORIES);
    let ids: Vec<String> = versions
        .iter()
        .map(|version| version.into_inner().to_string())
        .collect();
    (!ids.is_empty() && ctx.may_read_resource(MEMORIES))
        .then(|| format!("proxiima://{}?ids={}", MEMORIES.path, ids.join(",")))
}

/// # Errors
///
/// Returns invalid memory references, an empty or over-cap id list,
/// authorization, or storage failures. Missing memories are NOT errors —
/// they land in [`GetMemoriesOutput::missing`]; neither are other stores that
/// did not answer — those land in [`GetMemoriesOutput::unanswered`].
pub async fn get_memories(
    ctx: ToolCtx,
    args: GetMemoriesArgs,
) -> Result<GetMemoriesOutput, ToolError> {
    let requested = args.requested(&ctx)?;
    let at = args.version.read_at();
    let engine = ctx.engine();
    let reader = engine.row_reader(ctx.authz()).await?;
    let local_ids = requested
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| crate::memory_store_number(id.into_inner()) == engine.store_number())
        .collect::<Vec<_>>();
    // `Causa.selectsReadableMemory`. Key by input, including when two
    // different inputs point to the same readable head.
    let mut by_id: HashMap<MemoryId, MemorySnapshot> = match at {
        ReadAt::Version => reader
            .get_memories(&GetMemoriesReadRequest {
                memory_ids: local_ids,
            })
            .await?
            .memories
            .into_iter()
            .map(|snapshot| (snapshot.memory_id, snapshot))
            .collect(),
        ReadAt::SeriesHead => reader.get_memory_heads(&local_ids).await?,
    };
    let mut derived_ids: Vec<MemoryId> = by_id
        .values()
        .filter(|snapshot| DerivedMemoryKind::of(snapshot.kind).is_some())
        .map(|snapshot| snapshot.memory_id)
        .collect();
    derived_ids.sort_unstable();
    derived_ids.dedup();
    let retracted = reader.retracted_grounds_for(&derived_ids).await?;
    let mut remote = read_remote_memories(&ctx, &requested, engine.store_number(), at).await;

    let absent: Vec<MemoryId> = requested
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| {
            crate::memory_store_number(id.into_inner()) == engine.store_number()
                && !by_id.contains_key(id)
        })
        .collect();
    let readable_goals = goals_to_read(&ctx, &reader, &absent).await;

    let mut memories = Vec::with_capacity(requested.len());
    let mut found = |raw: &str, mut row: GetMemoryOutput| {
        if at == ReadAt::SeriesHead {
            row.requested_memory = Some(raw.to_owned());
        }
        memories.push(row);
    };
    let mut goals = Vec::new();
    let mut missing = Vec::new();
    let mut unanswered = Vec::new();
    for (id, raw) in requested {
        if crate::memory_store_number(id.into_inner()) != engine.store_number() {
            match remote.remove(&id) {
                Some(RemoteAnswer::Found(memory)) => {
                    found(raw, project_remote_memory(&ctx, *memory));
                }
                Some(RemoteAnswer::Unanswered) => unanswered.push(raw.to_string()),
                None => missing.push(raw.to_string()),
            }
            continue;
        }
        match by_id.remove(&id) {
            Some(snapshot) => {
                // Each row reports its own memory's space.
                let badge = retracted
                    .get(&snapshot.memory_id)
                    .and_then(RetractedGroundsSummary::counts);
                found(raw, project_memory_snapshot(&ctx, snapshot, None, badge)?);
            }
            None if readable_goals.contains(&id.into_inner()) => {
                goals.push(goal_uri(id.into_inner()));
            }
            None => missing.push(raw.to_string()),
        }
    }
    Ok(GetMemoriesOutput {
        memories,
        missing,
        goals,
        unanswered,
    })
}

/// What another store said about one requested id; absent = missing.
enum RemoteAnswer {
    Found(Box<RemoteMemory>),
    Unanswered,
}

// `Proxiima.Query.batchAnswer`.
async fn read_remote_memories(
    ctx: &ToolCtx,
    requested: &[(MemoryId, &str)],
    local_number: u16,
    at: ReadAt,
) -> HashMap<MemoryId, RemoteAnswer> {
    let Some(service) = super::other_stores::service(ctx) else {
        return HashMap::new();
    };
    let ids = requested
        .iter()
        .map(|(id, _)| id.into_inner())
        .filter(|id| crate::memory_store_number(*id) != local_number)
        .collect::<Vec<_>>();
    let reads = service
        .read_many_at(super::other_stores::caller(ctx), &ids, at)
        .await;
    ids.iter()
        .zip(reads)
        .filter_map(|(id, read)| match read {
            Ok(RemoteRead::Found(memory)) => {
                Some((MemoryId::new(*id), RemoteAnswer::Found(memory)))
            }
            Ok(RemoteRead::NotFound | RemoteRead::Erased)
            | Err(OtherStoresError::UnknownStore(_)) => None,
            Err(err) => {
                tracing::warn!(
                    store = crate::memory_store_number(*id),
                    error = %err,
                    "remote memory read unanswered",
                );
                Some((MemoryId::new(*id), RemoteAnswer::Unanswered))
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
