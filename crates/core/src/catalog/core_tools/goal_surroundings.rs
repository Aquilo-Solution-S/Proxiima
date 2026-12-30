//! A bounded, bidirectional read of the declarations around a Goal.

use std::collections::{HashMap, HashSet, VecDeque};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::catalog::cursor as wire_cursor;
use crate::engine::row_reader::RowReader;
use crate::storage_ports::other_stores::UnavailableReason;
use crate::verbs::query::{GoalRow, PinStar, QueryRequest, SurroundingPin};
use crate::{EntityKind, EntityRef, GoalId, ToolCtx, ToolError};

use super::ancestry::{self, Unread};
use super::get_memory::memory_uri;
use super::goal_reads::{GoalStructure, head_of, readable_goal_uri};

const MAX_DEPTH: u8 = crate::ledger!(Proxiima.Edges.maxWalkDepth);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalSurroundingsArgs {
    /// A Goal version or series UUID, resolved to its current head.
    pub goal: String,
    /// Maximum distance from the Goal, in either direction, from 1 through 8.
    #[serde(default = "default_depth")]
    pub depth: u8,
    /// Declared pins per page, including pins to anonymous unreadable leaves.
    #[serde(default = "default_limit")]
    pub limit: u32,
    /// Continue the same Goal and depth. Pages are reads, not a stored snapshot.
    #[serde(default)]
    pub cursor: Option<String>,
}

// `Proxiima.Goals.short_reads_by_default` applies only to the Goal walk.
fn default_depth() -> u8 {
    crate::ledger!(Proxiima.Goals.defaultSurroundingsDepth)
}
fn default_limit() -> u32 {
    super::DEFAULT_PAGE_LIMIT
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SurroundingsNode {
    pub id: Uuid,
    pub kind: String,
    /// Read the named memory version or the Goal's current head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    pub store: u16,
    pub owner: String,
    /// Pins between this node and the Goal; 0 for every version of the Goal.
    pub distance: u8,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SurroundingsEdge {
    pub source: Uuid,
    /// The exact version the source declared. For a memory that names the Goal
    /// this may be an earlier version of it.
    pub target: Uuid,
    /// The declaring pin field; no new relation is stored by this read.
    pub field: String,
    /// For Goal evidence: the version of the source's series whose row
    /// declared, and pins, `target`. The source keeps it in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_by: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct UnansweredSurroundings {
    pub store: u16,
    pub reason: UnavailableReason,
    pub count: u32,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GoalSurroundingsOutput {
    pub goal: Uuid,
    /// How to request a deeper walk within the depth bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted: Option<String>,
    /// The Goal's children, bound work series and dependents. They are not
    /// pins, so they are whole on every page and in no `nodes` or `edges`
    /// entry.
    #[serde(flatten)]
    pub structure: GoalStructure,
    /// The Goal series the Goal waits on before it starts, as
    /// `proxiima://goal/{id}` reads them; not pins either.
    // `Proxiima.Goals.prerequisiteRevision`.
    pub prerequisites: Vec<String>,
    /// Whether they let the Goal start now, as `proxiima://goal/{id}` reads it.
    pub readiness: String,
    pub nodes: Vec<SurroundingsNode>,
    pub edges: Vec<SurroundingsEdge>,
    /// Distinct unreadable leaves on this page. Their ids, owners and kinds
    /// appear nowhere in the answer, including its continuation cursor.
    pub unreadable: u32,
    pub unanswered: Vec<UnansweredSurroundings>,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}

/// Read declared pins around the Goal in both directions, with remote leaves
/// admitted as the caller and unreadable identities kept out of the answer.
///
/// # Errors
/// Returns malformed selectors, absent Goals, authorization or storage failures.
pub async fn goal_surroundings(
    ctx: ToolCtx,
    args: GoalSurroundingsArgs,
) -> Result<GoalSurroundingsOutput, ToolError> {
    surroundings(&ctx, args).await
}

const CURSOR: wire_cursor::FingerprintedCursor = wire_cursor::FingerprintedCursor {
    version: crate::ledger!(Proxiima.Query.cursorVersion),
    source: "Goal surroundings page",
    rebind_hint: "repeat the Goal and depth that produced it",
};

fn endpoint_id(endpoint: EntityRef) -> Uuid {
    match endpoint {
        EntityRef::Memory(id) => id.into_inner(),
        EntityRef::Goal(id) => id.into_inner(),
    }
}

fn remote(ctx: &ToolCtx, endpoint: EntityRef) -> bool {
    matches!(endpoint, EntityRef::Memory(id) if crate::memory_store_number(id.into_inner()) != ctx.engine().store_number())
}

type Nodes = HashMap<EntityRef, Option<SurroundingsNode>>;
type Distances = HashMap<EntityRef, u8>;

/// Hydrate selectors through the same authorized query as ordinary reads.
/// A missing local endpoint is an anonymous leaf, never a frontier member.
/// Every version of the Goal `series` is the asked Goal, at distance 0.
async fn load_nodes(
    ctx: &ToolCtx,
    reader: &RowReader<'_>,
    series: Uuid,
    nodes: &mut Nodes,
    distances: &mut Distances,
    endpoints: &[EntityRef],
) -> Result<(), ToolError> {
    let missing: HashSet<_> = endpoints
        .iter()
        .copied()
        .filter(|endpoint| !remote(ctx, *endpoint) && !nodes.contains_key(endpoint))
        .collect();
    let mut memories = QueryRequest::readable();
    let mut goals = QueryRequest::readable();
    for endpoint in &missing {
        match endpoint {
            EntityRef::Goal(id) => goals.goal_ids.push(*id),
            EntityRef::Memory(id) => memories.memory_ids.push(*id),
        }
    }
    for mut request in [memories, goals] {
        request.include_payloads = false;
        if request.memory_ids.is_empty() && request.goal_ids.is_empty() {
            continue;
        }
        // Id hydration is exact; include every admitted version, not only heads.
        request.limit = u32::try_from(missing.len()).unwrap_or(u32::MAX);
        request.supersession = crate::query::SupersessionStatus::IncludeSuperseded;
        let answer = reader.query(&request).await?;
        for row in answer.memories {
            nodes.insert(
                EntityRef::Memory(row.id),
                Some(SurroundingsNode {
                    id: row.id.into_inner(),
                    kind: row.kind.as_str().into(),
                    uri: memory_uri(ctx, row.id.into_inner()),
                    store: ctx.engine().store_number(),
                    owner: row.owner.to_string(),
                    distance: 0,
                }),
            );
        }
        for row in answer.goals {
            if row.handle == series {
                distances.insert(EntityRef::Goal(row.id), 0);
            }
            nodes.insert(
                EntityRef::Goal(row.id),
                Some(SurroundingsNode {
                    id: row.id.into_inner(),
                    kind: EntityKind::Goal.as_str().into(),
                    uri: readable_goal_uri(ctx, row.id.into_inner()),
                    store: ctx.engine().store_number(),
                    owner: row.owner.to_string(),
                    distance: 0,
                }),
            );
        }
    }
    for endpoint in missing {
        nodes.entry(endpoint).or_insert(None);
    }
    Ok(())
}

struct WalkPage {
    pins: Vec<SurroundingPin>,
    nodes: Nodes,
    distances: Distances,
    has_more: bool,
}

/// Replay deterministic breadth-first declarations through the requested
/// page plus one pin. Only the numeric consumed-pin count is put in the
/// cursor: even a page ending on an unreadable pin cannot reveal its id.
///
/// The walk starts at the head `root`, which the memories naming any version
/// of its `series` surround. It goes on from no earlier version, so the pins
/// that version declared are not listed as the Goal's.
async fn walk(
    ctx: &ToolCtx,
    reader: &RowReader<'_>,
    root: GoalId,
    series: Uuid,
    depth: u8,
    skip: u32,
    limit: u32,
) -> Result<WalkPage, ToolError> {
    let mut nodes = Nodes::new();
    let mut distances = Distances::new();
    let root_ref = EntityRef::Goal(root);
    load_nodes(ctx, reader, series, &mut nodes, &mut distances, &[root_ref]).await?;
    if !matches!(nodes.get(&root_ref), Some(Some(_))) {
        return Err(ToolError::NotFound("goal not found".into()));
    }
    let mut queue = VecDeque::from([(PinStar::GoalSeries(root), 0)]);
    let mut seen = HashSet::new();
    let mut consumed = 0_u32;
    let mut pins = Vec::new();
    let mut has_more = false;
    'walk: while let Some((star, distance)) = queue.pop_front() {
        if distance == depth {
            continue;
        }
        let mut offset = 0;
        loop {
            let batch = reader.surrounding_pins(star, offset, limit).await?;
            let count = u32::try_from(batch.len()).unwrap_or(u32::MAX);
            let endpoints: Vec<_> = batch
                .iter()
                .flat_map(|pin| [pin.source, pin.target])
                .collect();
            load_nodes(ctx, reader, series, &mut nodes, &mut distances, &endpoints).await?;
            for pin in batch {
                if !seen.insert(pin.clone()) {
                    continue;
                }
                for other in [pin.source, pin.target] {
                    if let std::collections::hash_map::Entry::Vacant(entry) = distances.entry(other)
                    {
                        entry.insert(distance + 1);
                        if matches!(nodes.get(&other), Some(Some(_))) {
                            queue.push_back((PinStar::Version(other), distance + 1));
                        }
                    }
                }
                if consumed >= skip {
                    if pins.len() == limit as usize {
                        has_more = true;
                        break 'walk;
                    }
                    pins.push(pin);
                }
                consumed = consumed.checked_add(1).ok_or_else(|| {
                    ToolError::InvalidInput("surroundings cursor exhausted".into())
                })?;
            }
            if count < limit {
                break;
            }
            offset = offset
                .checked_add(count)
                .ok_or_else(|| ToolError::InvalidInput("surroundings star exhausted".into()))?;
        }
    }
    Ok(WalkPage {
        pins,
        nodes,
        distances,
        has_more,
    })
}

async fn surroundings(
    ctx: &ToolCtx,
    args: GoalSurroundingsArgs,
) -> Result<GoalSurroundingsOutput, ToolError> {
    if !(1..=MAX_DEPTH).contains(&args.depth) {
        return Err(ToolError::InvalidInput(format!(
            "depth must be between 1 and {MAX_DEPTH}"
        )));
    }
    // One pin can introduce at most one remote leaf: its source is local.
    // Keep the page inside the existing call-wide remote read budget.
    let remote_limit =
        u32::try_from(crate::storage_ports::other_stores::MAX_LINEAGE_REMOTE_ORIGINS)
            .expect("the remote origin budget fits a page limit");
    let limit = super::resolve_page_limit(Some(args.limit))?.min(remote_limit);
    let named = ctx.resolve_goal(&args.goal)?;
    let reader = ctx.engine().row_reader(ctx.authz()).await?;
    let (head, structure) = head_of(ctx, &reader, named).await?;
    let (root, series) = (head.id, head.handle);
    let root_id = root.into_inner();
    let fingerprint = wire_cursor::fingerprint(&format!("{root_id}:{}", args.depth));
    let skip = args
        .cursor
        .as_deref()
        .map(|raw| CURSOR.decode::<u32>(&fingerprint, raw))
        .transpose()?
        .unwrap_or(0);
    let page = walk(ctx, &reader, root, series, args.depth, skip, limit).await?;
    let next_cursor = if page.has_more {
        let next = skip
            .checked_add(limit)
            .ok_or_else(|| ToolError::InvalidInput("surroundings cursor exhausted".into()))?;
        Some(CURSOR.encode(&fingerprint, &next))
    } else {
        None
    };
    project(ctx, head, structure, page, args.depth, next_cursor).await
}

async fn project(
    ctx: &ToolCtx,
    head: GoalRow,
    structure: GoalStructure,
    mut page: WalkPage,
    depth: u8,
    next_cursor: Option<String>,
) -> Result<GoalSurroundingsOutput, ToolError> {
    let root = EntityRef::Goal(head.id);
    let endpoints: HashSet<_> = page
        .pins
        .iter()
        .flat_map(|pin| [pin.source, pin.target])
        .chain([root])
        .collect();
    let mut remote_ids: Vec<_> = endpoints
        .iter()
        .copied()
        .filter(|endpoint| remote(ctx, *endpoint))
        .map(endpoint_id)
        .collect();
    remote_ids.sort_unstable();
    let mut remote_nodes = ancestry::read_remote_targets(ctx, &remote_ids).await;
    let mut unreadable = 0;
    let mut unanswered: Vec<UnansweredSurroundings> = Vec::new();
    let mut admitted = HashMap::new();
    for endpoint in endpoints {
        let id = endpoint_id(endpoint);
        let distance = page.distances[&endpoint];
        let node = if remote(ctx, endpoint) {
            let read = remote_nodes
                .remove(&id)
                .expect("every requested remote target has a projection");
            match read.unread {
                None => read.space.map(|owner| SurroundingsNode {
                    id,
                    kind: read.kind,
                    uri: memory_uri(ctx, id),
                    owner,
                    store: crate::memory_store_number(id),
                    distance,
                }),
                Some(Unread::Erased | Unread::Unavailable(UnavailableReason::NotReadable)) => None,
                Some(Unread::Unavailable(reason)) => {
                    let store = crate::memory_store_number(id);
                    if let Some(count) = unanswered
                        .iter_mut()
                        .find(|item| item.store == store && item.reason == reason)
                    {
                        count.count += 1;
                    } else {
                        unanswered.push(UnansweredSurroundings {
                            store,
                            reason,
                            count: 1,
                        });
                    }
                    continue;
                }
            }
        } else {
            page.nodes.remove(&endpoint).flatten().map(|mut node| {
                node.distance = distance;
                node
            })
        };
        if let Some(node) = node {
            admitted.insert(endpoint, node);
        } else {
            unreadable += 1;
        }
    }
    let edges = page
        .pins
        .into_iter()
        .filter(|pin| admitted.contains_key(&pin.source) && admitted.contains_key(&pin.target))
        .map(|pin| SurroundingsEdge {
            source: endpoint_id(pin.source),
            target: endpoint_id(pin.target),
            field: pin.field,
            declared_by: pin.declared_by.map(crate::GoalId::into_inner),
        })
        .collect();
    let mut nodes: Vec<_> = admitted.into_values().collect();
    nodes.sort_by_key(|node| (node.distance, node.id));
    unanswered.sort_by_key(|item| item.store);
    Ok(GoalSurroundingsOutput {
        goal: endpoint_id(root),
        structure,
        omitted: (depth < MAX_DEPTH).then(|| format!(
            "This walk is limited to depth {depth}. For a wider walk, restart with depth={} (maximum {MAX_DEPTH}).",
            depth + 1
        )),
        prerequisites: head.prerequisites.into_iter().map(|handle| handle.into_inner().to_string()).collect(),
        readiness: head.readiness.label().to_owned(),
        nodes,
        edges,
        unreadable,
        unanswered,
        has_more: next_cursor.is_some(),
        next_cursor,
    })
}
