//! `core/walk_memory_lineage` — wire-facing memory lineage walk.

use std::collections::{HashMap, HashSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ancestry::{AncestorEdge, AncestorTarget, RemoteLeaves};
use crate::catalog::cursor as wire_cursor;
use crate::storage_ports::other_stores::{NodeStatus, RemoteEdgeTarget, UnavailableReason};
use crate::verbs::query::{MemoryLineageCursor, MemoryLineageDirection, MemoryLineageRequest};
use crate::{EdgeScope, MemoryId, MemoryKind};
use crate::{ToolCtx, ToolError};

const MAX_DEPTH: u8 = crate::ledger!(Proxiima.Edges.maxWalkDepth);
const DEFAULT_DEPTH: u32 = crate::ledger!(Proxiima.Edges.defaultWalkDepth);

fn lineage_direction_description() -> String {
    use crate::EdgeKind::{Origin, Read, Reference};
    format!(
        "ancestors (default): follow {origin} pins and declared subjects as {reference} pins (plus {read} pins when edges=all). Other-store targets are leaves; one its store does not show the caller is a redacted target. descendants: follow local {origin} pins inbound (plus {read} pins when edges=all).",
        origin = Origin.as_str(),
        reference = Reference.as_str(),
        read = Read.as_str(),
    )
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WalkMemoryLineageArgs {
    /// Memory UUID.
    pub memory: String,
    #[schemars(description = lineage_direction_description())]
    #[serde(default = "default_direction")]
    pub direction: WalkMemoryLineageDirectionArg,
    /// Which edge kinds to walk: `structural` (default: authored `origin` and
    /// declared `reference` pins) or `all` (also includes session `read` pins).
    #[serde(default)]
    pub edges: EdgeScope,
    #[schemars(description = lineage_depth_description())]
    #[serde(default = "default_depth")]
    pub depth: u32,
    /// Max lineage edges per page; values above 200 are clamped, 0 is
    /// rejected, default 50. A page whose first `limit` edges all have a
    /// redacted target runs on through the next edge whose target is not.
    #[serde(default = "default_limit")]
    pub limit: u32,
    /// Opaque pagination cursor from a previous response's `next_cursor`.
    /// The memory, direction, depth, and edges must stay unchanged between
    /// pages; `limit` may vary.
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WalkMemoryLineageDirectionArg {
    /// Toward what this memory was derived from.
    Ancestors,
    /// Toward what was derived from this memory.
    Descendants,
}

impl From<MemoryLineageDirection> for WalkMemoryLineageDirectionArg {
    fn from(value: MemoryLineageDirection) -> Self {
        match value {
            MemoryLineageDirection::Ancestors => Self::Ancestors,
            MemoryLineageDirection::Descendants => Self::Descendants,
        }
    }
}

impl From<WalkMemoryLineageDirectionArg> for MemoryLineageDirection {
    fn from(value: WalkMemoryLineageDirectionArg) -> Self {
        match value {
            WalkMemoryLineageDirectionArg::Ancestors => Self::Ancestors,
            WalkMemoryLineageDirectionArg::Descendants => Self::Descendants,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct WalkMemoryLineageOutput {
    pub start: String,
    pub direction: WalkMemoryLineageDirectionArg,
    pub nodes: Vec<LineageNodeOutput>,
    pub edges: Vec<LineageEdgeOutput>,
    /// More lineage edges exist beyond this page; `true` iff
    /// `next_cursor` is present. Named `has_more` to match every other
    /// paginated surface.
    pub has_more: bool,
    /// Opaque cursor for the next page of lineage edges; absent on the
    /// last page. Pass back as `cursor` with the same memory, direction,
    /// and depth.
    pub next_cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct LineageNodeOutput {
    /// The memory's UUID; for another store's memory that store did not
    /// admit the caller to, `erased target` or `redacted target`.
    pub memory: String,
    /// The memory's owning space, as a `proxiima://memory/{id}` read reports it: `current`
    /// for the session's own owner, otherwise the owner's key from
    /// `core_memory_spaces`; another store's memory, the owner's UUID that
    /// store reported. Always present; `null` means the owner is unknown: a
    /// node with a `status`, or a memory no longer readable.
    /// A missing `space` is refused, never read as unknown.
    #[serde(deserialize_with = "Option::deserialize")]
    pub space: Option<String>,
    pub kind: String,
    pub schema_id: String,
    pub snippet: String,
    /// Hops from the start, which is 0: the level at which the walk first
    /// reached this memory, in either direction and on every page, as on
    /// its edges.
    pub distance: u8,
    /// Set only on a node of another store that admitted the caller to it:
    /// its store number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<u16>,
    /// Set on an other-store node that could not be read, which names no
    /// memory: `erased` (the store erased it) or `unavailable` (the store
    /// did not answer, or the call's cap on other-store reads was reached); and on
    /// a local node the caller could read but which is forgotten: `forgotten`
    /// (no snippet; the walk stops there). The walk never fails on such a
    /// node.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<NodeStatus>,
    /// Why an `unavailable` origin was not read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<UnavailableReason>,
}

/// One hop of the walk: an origin, a declared subject reference, or a session read.
/// An other-store edge carries its recorded kind.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct LineageEdgeOutput {
    pub source: String,
    pub target: String,
    pub kind: crate::EdgeKind,
    pub distance: u8,
    /// Why an other-store target the walk could not read is a `redacted target`, the reason
    /// its `unavailable` node carries. Absent on every other edge, and on one whose store
    /// refused the caller the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<UnavailableReason>,
}

fn default_direction() -> WalkMemoryLineageDirectionArg {
    WalkMemoryLineageDirectionArg::Ancestors
}

fn lineage_depth_description() -> String {
    format!(
        "Maximum hop distance from the start memory; clamped to 1..={MAX_DEPTH}, default {DEFAULT_DEPTH}."
    )
}

fn default_depth() -> u32 {
    DEFAULT_DEPTH
}

fn default_limit() -> u32 {
    super::DEFAULT_PAGE_LIMIT
}

/// Opaque cursor codec: the shared `{v, fp, c}` envelope with the
/// storage keyset position under `c`. The fingerprint binds the memory,
/// direction, and effective depth; `limit` stays out so it may vary
/// between pages.
const LINEAGE_CURSOR: wire_cursor::FingerprintedCursor = wire_cursor::FingerprintedCursor {
    version: crate::ledger!(Proxiima.Query.cursorVersion),
    source: "proxiima://memory/{id}/lineage page",
    rebind_hint: "repeat the memory, direction, depth, and edges that produced it",
};

fn lineage_fingerprint(
    memory: &str,
    direction: MemoryLineageDirection,
    depth: u8,
    edges: EdgeScope,
) -> String {
    let canon = serde_json::to_string(&(memory, format!("{direction:?}"), depth, edges.as_str()))
        .expect("fingerprint canon serializes");
    wire_cursor::fingerprint(&canon)
}

/// # Errors
///
/// Returns invalid memory references, storage, or projection failures.
pub async fn walk_memory_lineage(
    ctx: ToolCtx,
    args: WalkMemoryLineageArgs,
) -> Result<WalkMemoryLineageOutput, ToolError> {
    let start = ctx.resolve_memory(&args.memory)?;
    let limit = super::resolve_page_limit(Some(args.limit))?;
    let direction = MemoryLineageDirection::from(args.direction);
    let edges = args.edges;
    let depth = u8::try_from(args.depth)
        .unwrap_or(MAX_DEPTH)
        .clamp(1, MAX_DEPTH);
    let fingerprint = lineage_fingerprint(&args.memory, direction, depth, edges);
    let engine = ctx.engine();
    if matches!(direction, MemoryLineageDirection::Ancestors)
        && crate::memory_store_number(start.into_inner()) != engine.store_number()
    {
        return remote_ancestors(&ctx, engine, start, args, depth, limit, &fingerprint).await;
    }
    let after: Option<MemoryLineageCursor> = args
        .cursor
        .as_deref()
        .map(|raw| LINEAGE_CURSOR.decode(&fingerprint, raw))
        .transpose()?;
    if matches!(direction, MemoryLineageDirection::Ancestors) {
        let page = walk_ancestors(&ctx, engine, start, edges, depth, limit, after).await?;
        let Some(page) = page else {
            return Err(ToolError::memory_not_found(&args.memory));
        };
        let next_cursor = page
            .next_cursor
            .map(|cursor| LINEAGE_CURSOR.encode(&fingerprint, &cursor));
        let has_more = next_cursor.is_some();
        return Ok(WalkMemoryLineageOutput {
            start: args.memory,
            direction: direction.into(),
            nodes: page.nodes,
            edges: page.edges,
            has_more,
            next_cursor,
        });
    }
    let response = engine
        .walk_memory_lineage(
            ctx.authz(),
            &MemoryLineageRequest {
                owner: ctx.owner(),
                start_memory_id: start,
                direction,
                edges,
                depth,
                limit,
                after,
            },
        )
        .await?;

    // A visible start memory always projects itself as a distance-0 node,
    // even with no lineage edges; an empty node set therefore means the
    // start does not exist or is not visible (deliberately
    // indistinguishable) — surface that instead of an empty walk.
    if response.nodes.is_empty() {
        return Err(ToolError::memory_not_found(&args.memory));
    }

    let node_ids: Vec<MemoryId> = response.nodes.iter().map(|node| node.memory_id).collect();
    let mut spaces = super::memory_spaces::local_space_keys(&ctx, engine, &node_ids).await?;
    let nodes = response
        .nodes
        .into_iter()
        .map(|node| LineageNodeOutput {
            memory: node.memory_id.into_inner().to_string(),
            space: spaces.remove(&node.memory_id),
            kind: node.kind.entity_kind().as_str().to_string(),
            schema_id: node.schema_id.as_str().to_string(),
            snippet: node.snippet,
            distance: node.distance,
            store: None,
            status: None,
            unavailable_reason: None,
        })
        .collect::<Vec<_>>();

    let edges: Vec<LineageEdgeOutput> = response
        .edges
        .into_iter()
        .map(|hop| LineageEdgeOutput {
            source: super::wire_ref::format_endpoint(&ctx, hop.edge.source),
            target: super::wire_ref::format_target_projection(&ctx, hop.edge.target),
            kind: hop.edge.kind,
            distance: hop.distance,
            unavailable_reason: None,
        })
        .collect();

    let next_cursor = response
        .next_cursor
        .map(|cursor| LINEAGE_CURSOR.encode(&fingerprint, &cursor));
    // Derived from the cursor, not the verb's separate `truncated` flag,
    // so the documented "`has_more` iff `next_cursor`" invariant holds by
    // construction — the same derivation every other paginated surface
    // uses.
    let has_more = next_cursor.is_some();
    Ok(WalkMemoryLineageOutput {
        start: args.memory,
        direction: direction.into(),
        nodes,
        edges,
        has_more,
        next_cursor,
    })
}

/// One page of an ancestors walk; `None` when the start is not readable.
struct AncestorPage {
    nodes: Vec<LineageNodeOutput>,
    edges: Vec<LineageEdgeOutput>,
    next_cursor: Option<MemoryLineageCursor>,
}

/// The ancestors page of a start in another store, walked by that store as
/// the caller under the same depth and limit. Its cursor travels inside this
/// walk's own envelope, bound to the same memory, direction and depth.
async fn remote_ancestors(
    ctx: &ToolCtx,
    engine: &crate::Engine,
    start: MemoryId,
    args: WalkMemoryLineageArgs,
    depth: u8,
    limit: u32,
    fingerprint: &str,
) -> Result<WalkMemoryLineageOutput, ToolError> {
    let page = crate::storage_ports::other_stores::RemoteAncestorsPage {
        depth,
        limit,
        edges: args.edges,
        cursor: args
            .cursor
            .as_deref()
            .map(|raw| LINEAGE_CURSOR.decode::<String>(fingerprint, raw))
            .transpose()?,
    };
    let ancestors = super::other_stores::read_ancestors(ctx, start.into_inner(), &page).await?;
    let local = engine.store_number();
    // A memory the walk could not read names none, as on a local walk,
    // however the store named it; its edges name it no more than its node.
    let mut unread = HashMap::new();
    let nodes = ancestors
        .nodes
        .into_iter()
        .map(|node| {
            let memory = match node.status {
                Some(NodeStatus::Erased) => RemoteEdgeTarget::Erased,
                Some(NodeStatus::Unavailable) => RemoteEdgeTarget::Redacted,
                None | Some(NodeStatus::Forgotten) => node.memory,
            };
            if let RemoteEdgeTarget::Visible(id) = node.memory
                && memory != node.memory
            {
                unread.insert(id, (memory, node.unavailable_reason));
            }
            let store = match memory {
                RemoteEdgeTarget::Visible(id) => Some(crate::memory_store_number(id)),
                RemoteEdgeTarget::Redacted
                | RemoteEdgeTarget::Forgotten
                | RemoteEdgeTarget::Erased => None,
            };
            LineageNodeOutput {
                memory: super::wire_ref::format_remote_target(memory),
                // `Proxiima.Query.spaceLabel`.
                space: node.owner.map(|owner| owner.to_string()),
                kind: node.kind,
                schema_id: node.schema_id,
                snippet: node.snippet,
                distance: node.distance,
                store: store.filter(|store| *store != local),
                status: node.status,
                unavailable_reason: node.unavailable_reason,
            }
        })
        .collect();
    let edges = ancestors
        .edges
        .into_iter()
        .map(|edge| {
            let (target, unavailable_reason) = match edge.target {
                RemoteEdgeTarget::Visible(id) => unread
                    .get(&id)
                    .copied()
                    .unwrap_or((edge.target, edge.unavailable_reason)),
                target @ (RemoteEdgeTarget::Redacted
                | RemoteEdgeTarget::Forgotten
                | RemoteEdgeTarget::Erased) => (target, edge.unavailable_reason),
            };
            LineageEdgeOutput {
                source: edge.source.to_string(),
                target: super::wire_ref::format_remote_target(target),
                kind: edge.kind,
                distance: edge.distance,
                unavailable_reason,
            }
        })
        .collect();
    let next_cursor = ancestors
        .next_cursor
        .map(|next| LINEAGE_CURSOR.encode(fingerprint, &next));
    Ok(WalkMemoryLineageOutput {
        start: args.memory,
        direction: WalkMemoryLineageDirectionArg::Ancestors,
        nodes,
        edges,
        has_more: next_cursor.is_some(),
        next_cursor,
    })
}

/// One edge on an ancestors page, `distance` hops from the start.
#[derive(Debug, Clone, Copy)]
struct AncestorHop {
    edge: AncestorEdge,
    distance: u8,
}

/// Where a page resumes: the hop distance and, within it, the keyset
/// `(source, target)` the previous page ended on (edges are listed newest
/// `(source, target)` first). A cursor whose ends are not memories (none is
/// ever issued) resumes at the next distance.
fn resume_point(after: Option<MemoryLineageCursor>) -> (u8, Option<(uuid::Uuid, uuid::Uuid)>) {
    let Some(after) = after else {
        return (1, None);
    };
    match (after.source, after.target) {
        (crate::EntityRef::Memory(src), crate::EntityRef::Memory(tgt)) => (
            after.distance.max(1),
            Some((src.into_inner(), tgt.into_inner())),
        ),
        _ => (after.distance.saturating_add(1).max(1), None),
    }
}

/// The ancestors of `start`, level by level over the ancestor-edge rule
/// `core_think` follows ([`super::ancestry::ancestor_edges`], #480):
/// declared origins, declared payload subjects (`reference`), host-certified
/// reads (`read`, #677), and the recorded edges to other stores' memories,
/// which are leaves. Descendants walk `origin` and `read` pins in storage.
///
/// Every edge of a level is listed, newest `(source, target)` first; only
/// unseen local targets are expanded. A page holds at most `limit` edges,
/// other-store ones included, cut by [`crate::page_end`] so that its cursor
/// names no erased or redacted target, and resumes on the same keyset
/// `(distance, source, target)` the storage walk used, so its cursor shape
/// is unchanged.
async fn walk_ancestors(
    ctx: &ToolCtx,
    engine: &crate::Engine,
    start: MemoryId,
    edges: EdgeScope,
    depth: u8,
    limit: u32,
    after: Option<MemoryLineageCursor>,
) -> Result<Option<AncestorPage>, ToolError> {
    let page_len = usize::try_from(limit).unwrap_or(usize::MAX);
    if engine
        .lineage_nodes(ctx.authz(), &[start])
        .await?
        .is_empty()
    {
        return Ok(None);
    }
    let resume = resume_point(after);
    // The edges past the page that tell whether it continues; more only
    // when they are all redacted, so that the page can end on a named one.
    let mut bound = page_len;
    // Each other-store leaf is read once per page, however often it widens.
    let mut leaves = RemoteLeaves::new();
    loop {
        let walk = collect_ancestor_hops(ctx, engine, start, edges, depth, resume, bound).await?;
        let seen = AncestorSeen::read(ctx, engine, start, &walk.hops, leaves).await?;
        let capped = walk.hops.iter().position(
            |hop| matches!(hop.edge.target, AncestorTarget::Remote(id) if seen.remote.capped(id)),
        );
        let end = super::ancestry::page_end_before_cap(walk.hops.len(), page_len, capped, |at| {
            seen.names(&walk.hops[at])
        });
        if end == walk.hops.len() && !walk.exhausted {
            bound = bound.saturating_mul(2).max(page_len.saturating_add(1));
            leaves = seen.remote;
            continue;
        }
        let AncestorWalk {
            mut hops, reached, ..
        } = walk;
        let truncated = end < hops.len();
        hops.truncate(end);
        let next_cursor = truncated.then(|| {
            let last = hops.last().expect("a continued page is non-empty");
            MemoryLineageCursor {
                distance: last.distance,
                source: crate::EntityRef::Memory(last.edge.source),
                target: crate::EntityRef::Memory(MemoryId::new(last.edge.target.uuid())),
            }
        });
        let (nodes, edges) =
            render_ancestor_page(ctx, engine, start, &hops, &reached, seen).await?;
        return Ok(Some(AncestorPage {
            nodes,
            edges,
            next_cursor,
        }));
    }
}

/// The edges of an ancestor walk from a resume point, and the distance at
/// which each local memory was first reached (the start is 0).
struct AncestorWalk {
    hops: Vec<AncestorHop>,
    reached: HashMap<MemoryId, u8>,
    /// No edge follows `hops`.
    exhausted: bool,
}

/// The walk's edges from `resume`, stopping once it holds more than
/// `bound`.
async fn collect_ancestor_hops(
    ctx: &ToolCtx,
    engine: &crate::Engine,
    start: MemoryId,
    edges: EdgeScope,
    depth: u8,
    (start_distance, keyset): (u8, Option<(uuid::Uuid, uuid::Uuid)>),
    bound: usize,
) -> Result<AncestorWalk, ToolError> {
    let mut hops: Vec<AncestorHop> = Vec::new();
    // A memory is expanded once, from its first level.
    let mut reached: HashMap<MemoryId, u8> = HashMap::from([(start, 0)]);
    let mut frontier = vec![start];
    for distance in 1..=depth {
        if frontier.is_empty() {
            break;
        }
        let level = super::ancestry::ancestor_edges(engine, ctx, &frontier, edges).await?;
        let mut next: Vec<MemoryId> = Vec::new();
        for edge in &level {
            if let AncestorTarget::Local(id) = edge.target
                && !reached.contains_key(&id)
            {
                reached.insert(id, distance);
                next.push(id);
            }
        }
        if distance >= start_distance {
            for edge in &level {
                if distance == start_distance
                    && let Some(position) = keyset
                    && (edge.source.into_inner(), edge.target.uuid()) >= position
                {
                    continue;
                }
                hops.push(AncestorHop {
                    edge: *edge,
                    distance,
                });
                if hops.len() > bound {
                    return Ok(AncestorWalk {
                        hops,
                        reached,
                        exhausted: false,
                    });
                }
            }
        }
        next.sort_by_key(|id| std::cmp::Reverse(*id));
        frontier = next;
    }
    Ok(AncestorWalk {
        hops,
        reached,
        exhausted: true,
    })
}

/// The start and the local memories `hops` touch, each once.
fn local_ids(start: MemoryId, hops: &[AncestorHop]) -> Vec<MemoryId> {
    let mut ids = vec![start];
    for hop in hops {
        ids.push(hop.edge.source);
        if let AncestorTarget::Local(id) = hop.edge.target {
            ids.push(id);
        }
    }
    let mut unique = HashSet::new();
    ids.retain(|id| unique.insert(*id));
    ids
}

/// What the reader may see of a walk's memories: the local ones it reads
/// live, what it may know of the rest, and how each other store answers
/// for its memories the readable ones name.
struct AncestorSeen {
    readable: Vec<crate::verbs::query::MemoryLineageNode>,
    live: HashMap<MemoryId, MemoryKind>,
    unread: crate::verbs::query::UnreadTargets,
    remote: RemoteLeaves,
}

impl AncestorSeen {
    async fn read(
        ctx: &ToolCtx,
        engine: &crate::Engine,
        start: MemoryId,
        hops: &[AncestorHop],
        mut remote: RemoteLeaves,
    ) -> Result<Self, ToolError> {
        let ids = local_ids(start, hops);
        let readable = engine.lineage_nodes(ctx.authz(), &ids).await?;
        let live: HashMap<MemoryId, MemoryKind> = readable
            .iter()
            .map(|node| (node.memory_id, node.kind))
            .collect();
        let unseen: Vec<MemoryId> = ids
            .iter()
            .copied()
            .filter(|id| !live.contains_key(id))
            .collect();
        let unread = if unseen.is_empty() {
            crate::verbs::query::UnreadTargets::default()
        } else {
            engine.unread_targets(ctx.authz(), &unseen).await?
        };
        // Distinct, in walk order, of readable sources only.
        let mut remote_ids = Vec::new();
        let mut unique = HashSet::new();
        for hop in hops {
            if let AncestorTarget::Remote(id) = hop.edge.target
                && live.contains_key(&hop.edge.source)
                && unique.insert(id)
            {
                remote_ids.push(id);
            }
        }
        remote.read(ctx, &remote_ids).await;
        Ok(Self {
            readable,
            live,
            unread,
            remote,
        })
    }

    /// Whether the reader may know both ends of `hop`: a page may end on it.
    fn names(&self, hop: &AncestorHop) -> bool {
        self.live.contains_key(&hop.edge.source)
            && match hop.edge.target {
                AncestorTarget::Local(id) => {
                    crate::project_memory_target(id, &self.live, &self.unread).names_target()
                }
                AncestorTarget::Remote(id) => self.remote.visible(id).is_some(),
            }
    }
}

/// Nodes and edges of an ancestors page. Local nodes carry the hop
/// distance at which the walk first reached them (`reached`; the start is
/// 0), as edges and other-store nodes do; a local target the reader cannot
/// read live is projected by [`crate::project_memory_target`], an
/// other-store one by its store's answer in `seen`, placed at its edge's
/// distance.
async fn render_ancestor_page(
    ctx: &ToolCtx,
    engine: &crate::Engine,
    start: MemoryId,
    hops: &[AncestorHop],
    reached: &HashMap<MemoryId, u8>,
    seen: AncestorSeen,
) -> Result<(Vec<LineageNodeOutput>, Vec<LineageEdgeOutput>), ToolError> {
    let on_page: HashSet<MemoryId> = local_ids(start, hops).into_iter().collect();
    let AncestorSeen {
        readable,
        live,
        mut unread,
        remote,
    } = seen;
    let readable: Vec<_> = readable
        .into_iter()
        .filter(|node| on_page.contains(&node.memory_id))
        .collect();
    unread
        .forgotten
        .retain(|node| on_page.contains(&node.memory_id));
    let readable_ids: Vec<MemoryId> = readable.iter().map(|node| node.memory_id).collect();
    let mut spaces = super::memory_spaces::local_space_keys(ctx, engine, &readable_ids).await?;
    let mut nodes: Vec<LineageNodeOutput> = readable
        .into_iter()
        .map(|node| LineageNodeOutput {
            memory: node.memory_id.into_inner().to_string(),
            space: spaces.remove(&node.memory_id),
            kind: node.kind.entity_kind().as_str().to_string(),
            schema_id: node.schema_id.as_str().to_string(),
            snippet: node.snippet,
            distance: reached.get(&node.memory_id).copied().unwrap_or_default(),
            store: None,
            status: None,
            unavailable_reason: None,
        })
        .collect();
    // Targets the caller could read but which are forgotten: a node with
    // status `forgotten`, and the walk goes no further (#488 D4).
    nodes.extend(unread.forgotten.iter().map(|node| LineageNodeOutput {
        memory: node.memory_id.into_inner().to_string(),
        space: None,
        kind: node.kind.entity_kind().as_str().to_string(),
        schema_id: node.schema_id.as_str().to_string(),
        snippet: String::new(),
        distance: reached.get(&node.memory_id).copied().unwrap_or_default(),
        store: None,
        status: Some(NodeStatus::Forgotten),
        unavailable_reason: None,
    }));
    let mut edges = Vec::with_capacity(hops.len());
    let mut external = Vec::new();
    for hop in hops {
        if !live.contains_key(&hop.edge.source) {
            continue;
        }
        let source = hop.edge.source.into_inner().to_string();
        match hop.edge.target {
            AncestorTarget::Local(id) => {
                edges.push(LineageEdgeOutput {
                    source,
                    target: super::wire_ref::format_target_projection(
                        ctx,
                        crate::project_memory_target(id, &live, &unread),
                    ),
                    kind: hop.edge.kind,
                    distance: hop.distance,
                    unavailable_reason: None,
                });
            }
            AncestorTarget::Remote(id) => {
                external.push((hop.edge.source, id, hop.edge.kind, hop.distance));
            }
        }
    }
    append_external_edges(&mut nodes, &mut edges, external, &remote);
    Ok((nodes, edges))
}

/// Other-store edges of the page's nodes, each target as its store answered
/// the caller (`remote`). A node of another store is a leaf at its edge's
/// distance, over an edge of the recorded kind (`origin`, or `reference`
/// for an interpretation's subject). Only a memory its store admitted the
/// caller to is named. An erased or unanswered one is an `erased target`
/// or `redacted target` node with a `status` and no `store`, instead of
/// failing the walk; one its store refused the caller, or that no store
/// knows, is a redacted target with no node.
fn append_external_edges(
    nodes: &mut Vec<LineageNodeOutput>,
    edges: &mut Vec<LineageEdgeOutput>,
    external: Vec<(MemoryId, uuid::Uuid, crate::EdgeKind, u8)>,
    remote: &RemoteLeaves,
) {
    let mut placed = HashSet::new();
    for (memory_id, origin, edge_kind, distance) in external {
        // Every leaf of the page was read with it; one that was not is
        // named nowhere.
        let leaf = remote.get(origin);
        let target = leaf.map_or(RemoteEdgeTarget::Redacted, |leaf| leaf.target(origin));
        if let Some(leaf) = leaf
            && placed.insert(origin)
        {
            let node = match target {
                RemoteEdgeTarget::Visible(_) => Some(LineageNodeOutput {
                    memory: origin.to_string(),
                    space: leaf.space.clone(),
                    kind: leaf.kind.clone(),
                    schema_id: leaf.schema_id.clone(),
                    snippet: leaf.snippet.clone(),
                    distance,
                    store: Some(crate::memory_store_number(origin)),
                    status: None,
                    unavailable_reason: None,
                }),
                RemoteEdgeTarget::Redacted
                | RemoteEdgeTarget::Erased
                | RemoteEdgeTarget::Forgotten => leaf.status().map(|unread| LineageNodeOutput {
                    memory: super::wire_ref::format_remote_target(target),
                    space: None,
                    kind: String::new(),
                    schema_id: String::new(),
                    snippet: String::new(),
                    distance,
                    store: None,
                    status: Some(unread.status()),
                    unavailable_reason: unread.reason(),
                }),
            };
            nodes.extend(node);
        }
        edges.push(LineageEdgeOutput {
            source: memory_id.into_inner().to_string(),
            target: super::wire_ref::format_remote_target(target),
            kind: edge_kind,
            distance,
            unavailable_reason: leaf
                .and_then(super::ancestry::RemoteProjection::status)
                .and_then(super::ancestry::Unread::reason),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::{LINEAGE_CURSOR, LineageNodeOutput, append_external_edges, lineage_fingerprint};
    use crate::catalog::core_tools::ancestry::{RemoteLeaves, Unread, project_remote_read};
    use crate::catalog::core_tools::memory_spaces::test_ctx::ctx_for;
    use crate::storage_ports::other_stores::{NodeStatus, RemoteOriginRead, UnavailableReason};
    use crate::storage_ports::other_stores::{
        OtherStores, OtherStoresError, RemoteMemory, RemoteRead, RemoteSearch, RemoteSearchResult,
        StoreCaller, StoreInfo,
    };
    use crate::verbs::query::{MemoryLineageCursor, MemoryLineageDirection};
    use crate::{EdgeScope, MemoryId, UserId};
    use futures::future::BoxFuture;

    /// The cursor binds memory, direction, and depth; any of the three
    /// changing between pages fails closed. `limit` stays out of the
    /// fingerprint so it may vary.
    #[test]
    /// #480: an other-store origin the store says it cannot read is "not
    /// readable"; a store that failed or answered for another memory is
    /// "store unavailable" (retry later). Deadline and cap reasons are kept,
    /// and every one of them keeps the console-safe status `unavailable`.
    fn unreadable_origins_say_why_they_are_unavailable() {
        let reason = |read: Option<&Result<RemoteOriginRead, OtherStoresError>>, capped| {
            let projection = project_remote_read(read, capped);
            assert_eq!(
                projection.unread.map(Unread::status),
                Some(NodeStatus::Unavailable)
            );
            projection.unread.and_then(Unread::reason)
        };
        assert_eq!(
            reason(Some(&Ok(RemoteOriginRead::NotFound)), false),
            Some(UnavailableReason::NotReadable)
        );
        assert_eq!(
            reason(Some(&Err(OtherStoresError::UnknownStore(1))), false),
            Some(UnavailableReason::NotReadable)
        );
        assert_eq!(reason(None, false), Some(UnavailableReason::NotReadable));
        for failed in [
            OtherStoresError::Unavailable("remote internals".into()),
            OtherStoresError::MismatchedMemory {
                requested: crate::new_memory_uuid(1),
                returned: crate::new_memory_uuid(1),
            },
        ] {
            assert_eq!(
                reason(Some(&Err(failed)), false),
                Some(UnavailableReason::StoreUnavailable)
            );
        }
        assert_eq!(
            reason(Some(&Err(OtherStoresError::DeadlineExceeded)), false),
            Some(UnavailableReason::DeadlineExceeded)
        );
        assert_eq!(
            reason(None, true),
            Some(UnavailableReason::OriginLimitExceeded)
        );
    }

    /// A node's `space` is required and nullable: `null` parses as an
    /// unknown owner, and a node without the field is refused, never read
    /// as unknown.
    #[test]
    fn a_node_without_its_space_is_refused_and_null_is_unknown() {
        let node = serde_json::json!({
            "memory": crate::new_memory_uuid(0).to_string(), "space": null,
            "kind": "fact", "schema_id": "test/fact-v1", "snippet": "", "distance": 0,
        });
        let unknown: LineageNodeOutput =
            serde_json::from_value(node.clone()).expect("a null space parses");
        assert_eq!(unknown.space, None);
        let mut missing = node;
        missing.as_object_mut().expect("a node").remove("space");
        assert!(serde_json::from_value::<LineageNodeOutput>(missing).is_err());
    }

    /// The words a client sees are the ones it saw when these were strings.
    #[test]
    fn status_and_reason_keep_their_wire_words() {
        let words = |statuses: &[NodeStatus], reasons: &[UnavailableReason]| {
            serde_json::json!([statuses, reasons])
        };
        assert_eq!(
            words(
                &[
                    NodeStatus::Erased,
                    NodeStatus::Unavailable,
                    NodeStatus::Forgotten
                ],
                &[
                    UnavailableReason::NotReadable,
                    UnavailableReason::StoreUnavailable,
                    UnavailableReason::DeadlineExceeded,
                    UnavailableReason::OriginLimitExceeded,
                ]
            ),
            serde_json::json!([
                ["erased", "unavailable", "forgotten"],
                [
                    "not readable",
                    "store unavailable",
                    "deadline exceeded",
                    "origin limit exceeded"
                ]
            ])
        );
    }

    #[test]
    fn lineage_cursor_binds_memory_direction_depth_and_edges() {
        let memory = "018f0000-0000-7000-8000-000000000001";
        let fingerprint = lineage_fingerprint(
            memory,
            MemoryLineageDirection::Ancestors,
            3,
            EdgeScope::Structural,
        );
        let cursor = MemoryLineageCursor {
            distance: 2,
            source: crate::EntityRef::Memory(crate::MemoryId::new(uuid::Uuid::now_v7())),
            target: crate::EntityRef::Memory(crate::MemoryId::new(uuid::Uuid::now_v7())),
        };
        let token = LINEAGE_CURSOR.encode(&fingerprint, &cursor);
        let decoded: MemoryLineageCursor = LINEAGE_CURSOR
            .decode(&fingerprint, &token)
            .expect("round trip");
        assert_eq!(decoded, cursor);

        for other in [
            lineage_fingerprint(
                memory,
                MemoryLineageDirection::Descendants,
                3,
                EdgeScope::Structural,
            ),
            lineage_fingerprint(
                memory,
                MemoryLineageDirection::Ancestors,
                4,
                EdgeScope::Structural,
            ),
            lineage_fingerprint(memory, MemoryLineageDirection::Ancestors, 3, EdgeScope::All),
            lineage_fingerprint(
                "018f0000-0000-7000-8000-000000000002",
                MemoryLineageDirection::Ancestors,
                3,
                EdgeScope::Structural,
            ),
        ] {
            let err = LINEAGE_CURSOR
                .decode::<MemoryLineageCursor>(&other, &token)
                .expect_err("changed walk shape must fail closed");
            assert!(err.into_message().starts_with("cursor does not match"));
        }
    }

    /// #676: a node always carries `space`, null only when the owner is unknown.
    #[test]
    fn lineage_node_schema_requires_the_nullable_space() {
        let schema = crate::catalog::schema::mcp_output_schema::<LineageNodeOutput>()
            .expect("lineage node schema");
        let required = schema["required"].as_array().expect("required fields");
        assert!(required.contains(&serde_json::json!("space")));
        assert_eq!(
            schema["properties"]["space"]["type"],
            serde_json::json!(["string", "null"])
        );
    }

    struct SlowLineageStore {
        reads: Arc<AtomicUsize>,
    }

    impl OtherStores for SlowLineageStore {
        fn stores<'a>(
            &'a self,
            _caller: StoreCaller<'a>,
        ) -> BoxFuture<'a, Result<Vec<StoreInfo>, OtherStoresError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn search<'a>(
            &'a self,
            _caller: StoreCaller<'a>,
            _store: u16,
            _args: &'a RemoteSearch,
        ) -> BoxFuture<'a, Result<RemoteSearchResult, OtherStoresError>> {
            Box::pin(async {
                Ok(RemoteSearchResult {
                    hits: Vec::new(),
                    neighbor_edges: Vec::new(),
                    degraded_to_lexical: false,
                })
            })
        }
        fn read<'a>(
            &'a self,
            _caller: StoreCaller<'a>,
            id: uuid::Uuid,
            _at: crate::storage_ports::other_stores::ReadAt,
        ) -> BoxFuture<'a, Result<RemoteRead, OtherStoresError>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(1_900)).await;
                Ok(RemoteRead::Found(Box::new(RemoteMemory::fixture(id))))
            })
        }
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)] // one page at the cap and the deadline, read and rendered
    async fn lineage_page_deduplicates_caps_and_deadline_marks_origins() {
        let mut ctx = ctx_for(UserId::new(uuid::Uuid::now_v7()), Vec::new());
        let reads = Arc::new(AtomicUsize::new(0));
        ctx.try_insert_service(crate::storage_ports::other_stores::OtherStoresService::new(
            Arc::new(SlowLineageStore {
                reads: Arc::clone(&reads),
            }),
        ))
        .expect("the fixture context holds no service");
        let mut nodes = (0u128..200)
            .map(|index| {
                let id = MemoryId::new(uuid::Uuid::from_u128(index + 1));
                LineageNodeOutput {
                    memory: id.into_inner().to_string(),
                    space: None,
                    kind: "fact".into(),
                    schema_id: "test/fact-v1".into(),
                    snippet: String::new(),
                    distance: 0,
                    store: None,
                    status: None,
                    unavailable_reason: None,
                }
            })
            .collect::<Vec<_>>();
        let remote_ids = (0..255)
            .map(|_| crate::new_memory_uuid(1))
            .collect::<Vec<_>>();
        let origins = (0u128..200)
            .flat_map(|node| {
                let id = MemoryId::new(uuid::Uuid::from_u128(node + 1));
                remote_ids
                    .iter()
                    .copied()
                    .map(move |origin| (id, origin, crate::EdgeKind::Origin, 1))
            })
            .collect::<Vec<_>>();
        let mut edges = Vec::new();
        let started = tokio::time::Instant::now();
        let deadline = crate::storage_ports::other_stores::DEFAULT_REMOTE_BATCH_DEADLINE;
        let mut remote = RemoteLeaves::new();
        tokio::time::timeout(
            deadline + std::time::Duration::from_millis(1),
            remote.read(&ctx, &remote_ids),
        )
        .await
        .expect("lineage page must finish within the call deadline");
        append_external_edges(&mut nodes, &mut edges, origins, &remote);
        assert!(started.elapsed() <= deadline);
        assert_eq!(reads.load(Ordering::SeqCst), 48);
        assert_eq!(nodes.len(), 200 + 255);
        // The 40 leaves read in time are named; the 24 the deadline cut and
        // the 191 past the cap keep their reason and name no memory.
        let named = nodes
            .iter()
            .filter(|node| node.store.is_some())
            .collect::<Vec<_>>();
        assert_eq!(named.len(), 40);
        assert!(named.iter().all(|node| node.status.is_none()));
        let remote = nodes
            .iter()
            .filter(|node| node.status.is_some())
            .collect::<Vec<_>>();
        assert_eq!(remote.len(), 215);
        assert!(remote.iter().all(|node| {
            node.status == Some(NodeStatus::Unavailable)
                && node.memory == super::super::wire_ref::REDACTED_TARGET
                && node.store.is_none()
        }));
        let named_ids: HashSet<&str> = named.iter().map(|node| node.memory.as_str()).collect();
        let unread_ids = remote_ids
            .iter()
            .map(ToString::to_string)
            .filter(|id| !named_ids.contains(id.as_str()))
            .collect::<HashSet<_>>();
        assert_eq!(unread_ids.len(), 215);
        assert!(nodes.iter().all(|node| !unread_ids.contains(&node.memory)));
        assert!(edges.iter().all(|edge| !unread_ids.contains(&edge.target)));
        assert_eq!(
            edges
                .iter()
                .filter(|edge| edge.target == super::super::wire_ref::REDACTED_TARGET)
                .count(),
            200 * 215
        );
        assert_eq!(
            remote
                .iter()
                .filter(
                    |node| node.unavailable_reason == Some(UnavailableReason::OriginLimitExceeded)
                )
                .count(),
            191
        );
        assert_eq!(
            remote
                .iter()
                .filter(|node| node.unavailable_reason == Some(UnavailableReason::DeadlineExceeded))
                .count(),
            24
        );
        assert_eq!(edges.len(), 200 * 255);
        // An edge to a leaf the walk could not read says why, as its node does.
        let reason_edges = |reason| {
            edges
                .iter()
                .filter(|edge| edge.unavailable_reason == Some(reason))
                .count()
        };
        assert_eq!(
            reason_edges(UnavailableReason::OriginLimitExceeded),
            200 * 191
        );
        assert_eq!(reason_edges(UnavailableReason::DeadlineExceeded), 200 * 24);
        assert!(
            nodes
                .iter()
                .any(|node| node.unavailable_reason == Some(UnavailableReason::OriginLimitExceeded))
        );
        assert!(
            nodes
                .iter()
                .any(|node| node.unavailable_reason == Some(UnavailableReason::DeadlineExceeded))
        );
    }

    /// An answer a store gives for one origin read.
    #[derive(Clone, Copy)]
    enum Answer {
        NotFound,
        Erased,
        Down,
    }

    struct AnsweringStore(Vec<(uuid::Uuid, Answer)>);

    impl OtherStores for AnsweringStore {
        fn stores<'a>(
            &'a self,
            _caller: StoreCaller<'a>,
        ) -> BoxFuture<'a, Result<Vec<StoreInfo>, OtherStoresError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn search<'a>(
            &'a self,
            _caller: StoreCaller<'a>,
            _store: u16,
            _args: &'a RemoteSearch,
        ) -> BoxFuture<'a, Result<RemoteSearchResult, OtherStoresError>> {
            Box::pin(async { Err(OtherStoresError::Unavailable("not asked".into())) })
        }
        fn read<'a>(
            &'a self,
            _caller: StoreCaller<'a>,
            id: uuid::Uuid,
            _at: crate::storage_ports::other_stores::ReadAt,
        ) -> BoxFuture<'a, Result<RemoteRead, OtherStoresError>> {
            let answer = self
                .0
                .iter()
                .find(|(known, _)| *known == id)
                .map(|(_, a)| *a);
            Box::pin(async move {
                match answer.expect("a leaf the test named") {
                    Answer::NotFound => Ok(RemoteRead::NotFound),
                    Answer::Erased => Ok(RemoteRead::Erased),
                    Answer::Down => Err(OtherStoresError::Unavailable("down".into())),
                }
            })
        }
    }

    /// An edge to a leaf whose store did not answer says `store unavailable`; one to a leaf its
    /// store refused the caller, or erased, says nothing, so the console can tell a store that is
    /// down from a memory it may not read.
    #[tokio::test]
    async fn an_edge_names_why_a_leaf_is_unavailable_only_where_its_node_does() {
        let mut ctx = ctx_for(UserId::new(uuid::Uuid::now_v7()), Vec::new());
        let (refused, erased, down) = (
            crate::new_memory_uuid(1),
            crate::new_memory_uuid(1),
            crate::new_memory_uuid(1),
        );
        ctx.try_insert_service(crate::storage_ports::other_stores::OtherStoresService::new(
            Arc::new(AnsweringStore(vec![
                (refused, Answer::NotFound),
                (erased, Answer::Erased),
                (down, Answer::Down),
            ])),
        ))
        .expect("the fixture context holds no service");
        let start = MemoryId::new(uuid::Uuid::from_u128(1));
        let (mut nodes, mut edges) = (Vec::new(), Vec::new());
        let mut remote = RemoteLeaves::new();
        remote.read(&ctx, &[refused, erased, down]).await;
        append_external_edges(
            &mut nodes,
            &mut edges,
            [refused, erased, down]
                .map(|leaf| (start, leaf, crate::EdgeKind::Origin, 1))
                .to_vec(),
            &remote,
        );
        let said = edges
            .iter()
            .map(|edge| (edge.target.as_str(), edge.unavailable_reason))
            .collect::<Vec<_>>();
        assert_eq!(
            said,
            [
                ("redacted target", None),
                ("erased target", None),
                ("redacted target", Some(UnavailableReason::StoreUnavailable)),
            ]
        );
        assert_eq!(
            nodes
                .iter()
                .map(|node| node.unavailable_reason)
                .collect::<Vec<_>>(),
            [None, Some(UnavailableReason::StoreUnavailable)],
            "the refused leaf has no node, the erased one a node without a reason"
        );
    }

    /// A page ends before the first leaf the read cap left unread, on the
    /// last item it names, even when everything fits within `limit`, so the
    /// next page reads that leaf; a page that names nothing before it ends
    /// as `page_end` says.
    #[test]
    fn a_page_hands_a_leaf_the_cap_left_unread_to_the_next() {
        use crate::catalog::core_tools::ancestry::page_end_before_cap;
        let named = |at: usize| at != 2;
        assert_eq!(page_end_before_cap(65, 100, Some(64), |_| true), 64);
        assert_eq!(page_end_before_cap(65, 100, None, |_| true), 65);
        assert_eq!(page_end_before_cap(6, 10, Some(3), named), 2);
        assert_eq!(page_end_before_cap(6, 2, Some(4), named), 2);
        assert_eq!(page_end_before_cap(3, 10, Some(0), |_| true), 3);
    }

    /// A leaf names its memory only to a reader its store admitted to it:
    /// erased, refused, unanswered, cut by the deadline or past the cap, it
    /// names none.
    #[test]
    fn a_leaf_names_its_memory_only_to_a_reader_its_store_admitted() {
        use crate::storage_ports::other_stores::{ReadOrigin, RemoteEdgeTarget};
        let id = crate::new_memory_uuid(1);
        let target = |read: Option<&Result<RemoteOriginRead, OtherStoresError>>, capped| {
            project_remote_read(read, capped).target(id)
        };
        let found = Ok(RemoteOriginRead::Found(
            ReadOrigin::for_tests(id, crate::EntityKind::Fact),
            Box::new(RemoteMemory::fixture(id)),
        ));
        assert_eq!(target(Some(&found), false), RemoteEdgeTarget::Visible(id));
        assert_eq!(
            target(Some(&Ok(RemoteOriginRead::Erased)), false),
            RemoteEdgeTarget::Erased
        );
        for unread in [
            Ok(RemoteOriginRead::NotFound),
            Err(OtherStoresError::UnknownStore(1)),
            Err(OtherStoresError::Unavailable("down".into())),
            Err(OtherStoresError::DeadlineExceeded),
        ] {
            assert_eq!(target(Some(&unread), false), RemoteEdgeTarget::Redacted);
        }
        assert_eq!(target(None, true), RemoteEdgeTarget::Redacted);
        assert_eq!(target(None, false), RemoteEdgeTarget::Redacted);
    }

    /// A call that asks again for a leaf it already read keeps the first
    /// answer: it reads each other-store memory once.
    #[tokio::test(start_paused = true)]
    async fn a_call_reads_each_remote_leaf_once() {
        let mut ctx = ctx_for(UserId::new(uuid::Uuid::now_v7()), Vec::new());
        let reads = Arc::new(AtomicUsize::new(0));
        ctx.try_insert_service(crate::storage_ports::other_stores::OtherStoresService::new(
            Arc::new(SlowLineageStore {
                reads: Arc::clone(&reads),
            }),
        ))
        .expect("the fixture context holds no service");
        let ids = (0..3)
            .map(|_| crate::new_memory_uuid(1))
            .collect::<Vec<_>>();
        let mut leaves = RemoteLeaves::new();
        leaves.read(&ctx, &ids[..2]).await;
        leaves.read(&ctx, &ids).await;
        assert_eq!(reads.load(Ordering::SeqCst), 3);
        assert!(ids.iter().all(|id| leaves.get(*id).is_some()));
    }
}
