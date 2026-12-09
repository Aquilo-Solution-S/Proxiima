//! `core_think` — paged pin walk. Not search.

use crate::PinTargetKind;
use crate::catalog::ToolEffect;
use crate::query::SupersessionStatus;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ancestry::{AncestorTarget, RemoteLeaves, Unread};
use crate::catalog::cursor as wire_cursor;
use crate::protocol::tool as protocol_tool;
use crate::storage_ports::other_stores::{NodeStatus, RemoteEdgeTarget, UnavailableReason};
use crate::{EdgeKind, EdgeScope, InboundPinFilter, InboundPinQuery, MemoryId};
use crate::{Tool, ToolCtx, ToolError};

const MAX_SEEDS: usize = crate::ledger!(Proxiima.Edges.maxThinkSeeds);
const MAX_DEPTH: u8 = crate::ledger!(Proxiima.Edges.maxWalkDepth);
const DEFAULT_DEPTH: u32 = crate::ledger!(Proxiima.Edges.defaultWalkDepth);

fn think_direction_description() -> String {
    use EdgeKind::{Origin, Reference};
    format!(
        "ancestors (default): recursively follow {origin} and subject {reference} pins. descendants: recursively follow local {origin} pins inbound. episode_siblings: other memories that reference what a seed references, such as items bound in one core_episode_commit.",
        origin = Origin.as_str(),
        reference = Reference.as_str(),
    )
}

#[derive(Debug, Default)]
pub struct ThinkTool;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ThinkArgs {
    #[schemars(
        length(min = 1, max = MAX_SEEDS),
        description = "Start memories: memory UUIDs. Every direction walks from all seeds."
    )]
    pub seeds: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = think_direction_description()
    )]
    pub direction: ThinkDirection,
    #[serde(default)]
    #[schemars(
        description = "Edge scope: structural (default) or all (adds read pins). Ignored for episode_siblings."
    )]
    pub edges: EdgeScope,
    #[serde(default = "default_depth")]
    #[schemars(
        range(min = 1),
        description = think_depth_description()
    )]
    pub depth: u32,
    #[serde(default = "default_limit")]
    #[schemars(
        range(min = 1),
        description = "Visits per page; values above 200 are clamped."
    )]
    pub limit: u32,
    #[serde(default)]
    #[schemars(
        description = "next_cursor from the previous page; keep seeds, direction, depth and edges unchanged."
    )]
    pub cursor: Option<String>,
}

fn think_depth_description() -> String {
    format!(
        "Hops to walk; values above {MAX_DEPTH} are clamped. Default {DEFAULT_DEPTH}. Ignored for episode_siblings."
    )
}

fn default_depth() -> u32 {
    DEFAULT_DEPTH
}

fn default_limit() -> u32 {
    super::DEFAULT_PAGE_LIMIT
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ThinkDirection {
    #[default]
    Ancestors,
    Descendants,
    EpisodeSiblings,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ThinkOutput {
    pub direction: ThinkDirection,
    pub visits: Vec<ThinkVisit>,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ThinkVisit {
    /// The memory's UUID; for another store's memory that store did not
    /// admit the caller to, `erased target` or `redacted target`. Such a
    /// visit has a `null` `space`, an empty `kind` and `sketch`, no `store`,
    /// and the `status` of why it was not read, none when its store refused
    /// the caller.
    pub handle: String,
    /// The memory's owning space, as a `proxiima://memory/{id}` read reports it: `current`
    /// for the session's own owner, otherwise the owner's key from
    /// `core_memory_spaces`; another store's memory, the owner's UUID that
    /// store reported. Always present; `null` means the owner is unknown: a
    /// visit with a `status`, or a memory no longer readable.
    /// A missing `space` is refused, never read as unknown.
    #[serde(deserialize_with = "Option::deserialize")]
    pub space: Option<String>,
    pub kind: String,
    pub sketch: String,
    pub depth: u8,
    /// Kind of the edge that first reached this visit: `origin` (made
    /// from), `reference` (about) or `read` (read before writing). Absent
    /// on seeds and episode siblings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge: Option<EdgeKind>,
    /// Set only on a memory of another store that admitted the caller to it:
    /// its store number. Another store's visit is a leaf; the walk does not
    /// continue past it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<u16>,
    /// Set only on an other-store visit that could not be read: `erased`
    /// or `unavailable`; `kind` and `sketch` are then empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<NodeStatus>,
    /// Why an `unavailable` visit was not read, as in
    /// `walk_memory_lineage`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<UnavailableReason>,
}

impl Tool for ThinkTool {
    const OPEN_WORLD: bool = true;
    const NAME: &'static str = protocol_tool::CORE_THINK;
    const TITLE: &'static str = "Explore related memories";
    const DESCRIPTION: &'static str = "Explore related memories: walk provenance links from seed memories and return sketches, page by page. Not a search. Read full bodies via proxiima://memory/{id}.";
    const EFFECT: Option<ToolEffect> = Some(ToolEffect::ReadOnly);
    type Args = ThinkArgs;
    type Output = ThinkOutput;

    fn call(ctx: ToolCtx, args: ThinkArgs) -> BoxFuture<'static, Result<ThinkOutput, ToolError>> {
        Box::pin(async move { think(ctx, args).await })
    }
}

async fn think(ctx: ToolCtx, args: ThinkArgs) -> Result<ThinkOutput, ToolError> {
    require_seeds(&args.seeds)?;
    let limit = super::resolve_page_limit(Some(args.limit))?;
    let seeds: Vec<MemoryId> = args
        .seeds
        .iter()
        .map(|raw| ctx.resolve_memory(raw))
        .collect::<Result<Vec<_>, _>>()?;
    let engine = ctx.engine();
    match args.direction {
        ThinkDirection::Ancestors | ThinkDirection::Descendants => {
            pin_bfs(
                &ctx,
                engine,
                WalkInput {
                    raw_seeds: &args.seeds,
                    seeds: &seeds,
                    direction: args.direction,
                    edges: args.edges,
                    depth: u8::try_from(args.depth)
                        .unwrap_or(MAX_DEPTH)
                        .clamp(1, MAX_DEPTH),
                    cursor: args.cursor.as_deref(),
                    limit,
                },
            )
            .await
        }
        ThinkDirection::EpisodeSiblings => {
            episode_siblings(
                &ctx,
                engine,
                &args.seeds,
                &seeds,
                args.cursor.as_deref(),
                limit,
            )
            .await
        }
    }
}

const THINK_CURSOR: wire_cursor::FingerprintedCursor = wire_cursor::FingerprintedCursor {
    version: crate::ledger!(Proxiima.Query.cursorVersion),
    source: "core_think page",
    rebind_hint: "repeat the seed, direction, depth, and edges that produced it",
};

#[derive(serde::Serialize, Deserialize)]
struct ThinkPageCursor {
    depth: u8,
    t: MemoryId,
}

const HOP_PAGE: u32 = 200;

struct WalkInput<'a> {
    raw_seeds: &'a [String],
    seeds: &'a [MemoryId],
    direction: ThinkDirection,
    edges: EdgeScope,
    depth: u8,
    cursor: Option<&'a str>,
    limit: u32,
}

/// One visit of a pin walk, before hydration. A remote visit (another
/// store's memory, ancestors only) has no local kind and is a leaf.
#[derive(Debug, Clone, Copy)]
struct Visit {
    id: MemoryId,
    kind: Option<crate::EntityKind>,
    depth: u8,
    edge: Option<EdgeKind>,
}

impl Visit {
    fn is_remote(&self) -> bool {
        self.kind.is_none()
    }
}

async fn pin_bfs(
    ctx: &ToolCtx,
    engine: &crate::Engine,
    walk: WalkInput<'_>,
) -> Result<ThinkOutput, ToolError> {
    let fingerprint = think_fingerprint(
        walk.raw_seeds,
        walk.direction,
        Some(walk.depth),
        Some(walk.edges),
    );
    let after = walk
        .cursor
        .map(|raw| THINK_CURSOR.decode::<ThinkPageCursor>(&fingerprint, raw))
        .transpose()?;
    let seed_pins = engine.pin_nodes(ctx.authz(), walk.seeds).await?;
    if seed_pins.is_empty() {
        return Err(ToolError::memory_not_found(&walk.raw_seeds[0]));
    }
    let limit = walk.limit as usize;
    // The visits past the cursor whose leaves the page may be cut on: the
    // page; more only when they are all redacted, so that the page can end
    // on a named one. The walk collects one visit past them.
    let mut bound = limit;
    // Each other-store leaf is read once per call, however often it widens.
    let mut leaves = RemoteLeaves::new();
    loop {
        let ordered = collect_visits(ctx, engine, &walk, &seed_pins, after.as_ref(), bound).await?;
        let start = walk_start(&ordered, after.as_ref())?;
        let rest = &ordered[start.min(ordered.len())..];
        let window = rest.len().min(bound);
        let head = window.min(limit);
        leaves.read(ctx, &remote_handles(&rest[..head])).await;
        // The leaves past the page matter only when it names nothing.
        if !rest[..head].iter().any(|visit| named(visit, &leaves)) {
            leaves.read(ctx, &remote_handles(&rest[head..window])).await;
        }
        let capped = rest[..window]
            .iter()
            .position(|visit| visit.is_remote() && leaves.capped(visit.id.into_inner()));
        let end = super::ancestry::page_end_before_cap(rest.len(), limit, capped, |at| {
            at < window && named(&rest[at], &leaves)
        });
        if end == rest.len() && window < rest.len() {
            bound = bound.saturating_mul(2);
            continue;
        }
        let page = &rest[..end];
        let has_more = end < rest.len();
        // The page ends on a named visit whenever it continues.
        let next_cursor = has_more.then(|| {
            let last = page.last().expect("has_more implies a last visit");
            THINK_CURSOR.encode(
                &fingerprint,
                &ThinkPageCursor {
                    depth: last.depth,
                    t: last.id,
                },
            )
        });
        let visits = hydrate_visits(engine, ctx, page, &leaves).await?;
        return Ok(ThinkOutput {
            direction: walk.direction,
            visits,
            has_more,
            next_cursor,
        });
    }
}

/// Whether the reader may know the visit's memory: a local one it reads,
/// or another store's that store showed it.
fn named(visit: &Visit, leaves: &RemoteLeaves) -> bool {
    !visit.is_remote() || leaves.visible(visit.id.into_inner()).is_some()
}

fn remote_handles(visits: &[Visit]) -> Vec<uuid::Uuid> {
    visits
        .iter()
        .filter(|visit| visit.is_remote())
        .map(|visit| visit.id.into_inner())
        .collect()
}

/// The walk's visits in page order, until more than `bound` of them follow
/// the cursor or the walk ends.
async fn collect_visits(
    ctx: &ToolCtx,
    engine: &crate::Engine,
    walk: &WalkInput<'_>,
    seed_pins: &[crate::PinNode],
    after: Option<&ThinkPageCursor>,
    bound: usize,
) -> Result<Vec<Visit>, ToolError> {
    let mut ordered: Vec<Visit> = seed_pins
        .iter()
        .map(|node| Visit {
            id: node.id,
            kind: Some(node.kind.entity_kind()),
            depth: 0,
            edge: None,
        })
        .collect();
    ordered.sort_by_key(|row| std::cmp::Reverse(row.id));
    let mut seen: std::collections::HashSet<MemoryId> = ordered.iter().map(|row| row.id).collect();
    let mut frontier: Vec<MemoryId> = ordered.iter().map(|row| row.id).collect();
    for hop in 1..=walk.depth {
        if frontier.is_empty() {
            break;
        }
        if should_stop_walk(&ordered, after, bound) {
            break;
        }
        // First edge (in deterministic edge order) to reach a target wins.
        let mut next: Vec<(MemoryId, bool, EdgeKind)> = Vec::new();
        for (target, remote, kind) in
            next_hop(engine, ctx, walk.direction, walk.edges, &frontier).await?
        {
            if seen.insert(target) {
                next.push((target, remote, kind));
            }
        }
        next.sort_by_key(|row| std::cmp::Reverse(row.0));
        if next.is_empty() {
            break;
        }
        let local: Vec<MemoryId> = next.iter().filter(|row| !row.1).map(|row| row.0).collect();
        let pins = if local.is_empty() {
            Vec::new()
        } else {
            engine.pin_nodes(ctx.authz(), &local).await?
        };
        let kinds: std::collections::HashMap<MemoryId, crate::EntityKind> = pins
            .into_iter()
            .map(|node| (node.id, node.kind.entity_kind()))
            .collect();
        for (id, remote, edge) in &next {
            let kind = if *remote {
                None
            } else if let Some(kind) = kinds.get(id) {
                Some(*kind)
            } else {
                continue;
            };
            ordered.push(Visit {
                id: *id,
                kind,
                depth: hop,
                edge: Some(*edge),
            });
        }
        frontier = local;
    }
    Ok(ordered)
}

/// Render a page: local visits with their sketches, other-store visits as
/// their stores answered the caller (`leaves`); one its store refused the
/// caller, or that no store knows, is redacted.
async fn hydrate_visits(
    engine: &crate::Engine,
    ctx: &ToolCtx,
    page: &[Visit],
    leaves: &RemoteLeaves,
) -> Result<Vec<ThinkVisit>, ToolError> {
    let local_ids: Vec<MemoryId> = page
        .iter()
        .filter(|row| !row.is_remote())
        .map(|row| row.id)
        .collect();
    let sketches = hydrate_sketches(engine, ctx, &local_ids).await?;
    Ok(page
        .iter()
        .map(|visit| {
            let handle = visit.id.into_inner();
            let edge = visit.edge;
            if let Some(kind) = visit.kind {
                let sketch = sketches.iter().find(|row| row.id == visit.id);
                ThinkVisit {
                    handle: handle.to_string(),
                    space: sketch
                        .map(|row| super::memory_spaces::space_key_for_owner(ctx, row.owner)),
                    kind: kind.as_str().to_string(),
                    sketch: sketch
                        .map_or_else(|| kind.as_str().to_string(), |row| row.text.clone()),
                    depth: visit.depth,
                    edge,
                    store: None,
                    status: None,
                    unavailable_reason: None,
                }
            } else if let Some(read) = leaves.visible(handle) {
                ThinkVisit {
                    handle: handle.to_string(),
                    space: read.space.clone(),
                    kind: read.kind.clone(),
                    sketch: read.snippet.clone(),
                    depth: visit.depth,
                    edge,
                    store: Some(crate::memory_store_number(handle)),
                    status: None,
                    unavailable_reason: None,
                }
            } else {
                let leaf = leaves.get(handle);
                let target = leaf.map_or(RemoteEdgeTarget::Redacted, |leaf| leaf.target(handle));
                let unread = leaf.and_then(super::ancestry::RemoteProjection::status);
                ThinkVisit {
                    handle: super::wire_ref::format_remote_target(target),
                    space: None,
                    kind: String::new(),
                    sketch: String::new(),
                    depth: visit.depth,
                    edge,
                    store: None,
                    status: unread.map(Unread::status),
                    unavailable_reason: unread.and_then(Unread::reason),
                }
            }
        })
        .collect())
}

fn cursor_index(ordered: &[Visit], cursor: &ThinkPageCursor) -> Option<usize> {
    ordered
        .iter()
        .position(|visit| visit.depth == cursor.depth && visit.id == cursor.t)
}

fn walk_start(ordered: &[Visit], after: Option<&ThinkPageCursor>) -> Result<usize, ToolError> {
    match after {
        None => Ok(0),
        Some(cursor) => cursor_index(ordered, cursor)
            .map(|idx| idx + 1)
            .ok_or_else(|| {
                ToolError::from(crate::catalog::cursor::cursor_query_mismatch(
                    THINK_CURSOR.rebind_hint,
                ))
            }),
    }
}

fn should_stop_walk(ordered: &[Visit], after: Option<&ThinkPageCursor>, bound: usize) -> bool {
    match after {
        None => ordered.len() > bound,
        Some(cursor) => cursor_index(ordered, cursor)
            .is_some_and(|idx| ordered.len() > (idx + 1).saturating_add(bound)),
    }
}

/// One hop of the walk: `(target, is another store's memory, edge kind)`.
///
/// `Ancestors` follow the one ancestor-edge rule `walk_memory_lineage`
/// also follows ([`super::ancestry::ancestor_edges`]): declared origins,
/// declared payload subjects, and the edges recorded to other stores'
/// memories, which are leaves.
///
/// `Read` pins are walked both ways: `Ancestors` reach what a node's
/// writing session read, `Descendants` reach what was written after
/// reading the frontier.
///
/// `Descendants` is otherwise deliberately NOT symmetric. Its inverse question —
/// "which nodes name me in a declared subject column" — is not one `refs[]`
/// answers: an inbound `Reference` pin says a node names me in some
/// declared field, not which one, and picking out the subject columns
/// would load every such node's payload per hop. Nor are there remote
/// descendants: a store cannot see who names its memories elsewhere. The
/// asymmetry is stated here rather than hidden: descendants find what
/// pinned you as an origin or a read, not what named you.
async fn next_hop(
    engine: &crate::Engine,
    ctx: &ToolCtx,
    direction: ThinkDirection,
    edges: EdgeScope,
    frontier: &[MemoryId],
) -> Result<Vec<(MemoryId, bool, EdgeKind)>, ToolError> {
    match direction {
        ThinkDirection::Ancestors => Ok(super::ancestry::ancestor_edges(
            engine, ctx, frontier, edges,
        )
        .await?
        .into_iter()
        .map(|edge| match edge.target {
            AncestorTarget::Local(id) => (id, false, edge.kind),
            AncestorTarget::Remote(id) => (MemoryId::new(id), true, edge.kind),
        })
        .collect()),
        ThinkDirection::Descendants => {
            let mut next = Vec::new();
            for &kind in edges.local_descendant_kinds() {
                let inbound = engine
                    .inbound_pin_nodes(
                        ctx.authz(),
                        InboundPinQuery {
                            owner: None,
                            memory_kind: None,
                            targets: frontier,
                            target_kind: PinTargetKind::Memory,
                            kind: InboundPinFilter::Only(kind),
                            supersession: SupersessionStatus::IncludeSuperseded,
                            after: None,
                            limit: HOP_PAGE,
                        },
                    )
                    .await?;
                next.extend(inbound.into_iter().map(|node| (node.id, false, kind)));
            }
            Ok(next)
        }
        ThinkDirection::EpisodeSiblings => Ok(Vec::new()),
    }
}

async fn hydrate_sketches(
    engine: &crate::Engine,
    ctx: &ToolCtx,
    ids: &[MemoryId],
) -> Result<Vec<crate::read_models::MemorySketch>, ToolError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(engine.load_sketches(ctx.authz(), ids).await?)
}

async fn episode_siblings(
    ctx: &ToolCtx,
    engine: &crate::Engine,
    raw_seeds: &[String],
    seeds: &[MemoryId],
    cursor: Option<&str>,
    limit: u32,
) -> Result<ThinkOutput, ToolError> {
    let fingerprint = think_fingerprint(raw_seeds, ThinkDirection::EpisodeSiblings, None, None);
    let after = cursor
        .map(|raw| THINK_CURSOR.decode::<MemoryId>(&fingerprint, raw))
        .transpose()?;
    let pins = engine.pin_nodes(ctx.authz(), seeds).await?;
    let mut targets: Vec<MemoryId> = Vec::new();
    for node in &pins {
        targets.extend(node.refs.iter().copied());
    }
    targets.sort();
    targets.dedup();
    if targets.is_empty() {
        return Ok(ThinkOutput {
            direction: ThinkDirection::EpisodeSiblings,
            visits: Vec::new(),
            has_more: false,
            next_cursor: None,
        });
    }
    let inbound = engine
        .inbound_pin_nodes(
            ctx.authz(),
            InboundPinQuery {
                owner: None,
                memory_kind: None,
                targets: &targets,
                target_kind: PinTargetKind::Memory,
                kind: InboundPinFilter::Only(crate::EdgeKind::Reference),
                supersession: SupersessionStatus::IncludeSuperseded,
                after,
                limit: limit.saturating_add(u32::try_from(seeds.len()).unwrap_or(u32::MAX) + 1),
            },
        )
        .await?;
    let seed_set: std::collections::HashSet<MemoryId> = seeds.iter().copied().collect();
    let page: Vec<_> = inbound
        .into_iter()
        .filter(|node| !seed_set.contains(&node.id))
        .collect();
    let has_more = page.len() > limit as usize;
    let page: Vec<_> = page.into_iter().take(limit as usize).collect();
    let next_cursor = has_more.then(|| {
        let last = page.last().expect("has_more implies a last visit");
        THINK_CURSOR.encode(&fingerprint, &last.id)
    });
    let ids: Vec<MemoryId> = page.iter().map(|node| node.id).collect();
    let sketches = hydrate_sketches(engine, ctx, &ids).await?;
    let visits = page
        .into_iter()
        .map(|node| {
            let row = sketches.iter().find(|row| row.id == node.id);
            let kind = node.kind.entity_kind().as_str();
            ThinkVisit {
                handle: node.id.into_inner().to_string(),
                space: row.map(|row| super::memory_spaces::space_key_for_owner(ctx, row.owner)),
                kind: kind.to_string(),
                sketch: row.map_or_else(|| kind.to_string(), |row| row.text.clone()),
                depth: 1,
                edge: None,
                store: None,
                status: None,
                unavailable_reason: None,
            }
        })
        .collect();
    Ok(ThinkOutput {
        direction: ThinkDirection::EpisodeSiblings,
        visits,
        has_more,
        next_cursor,
    })
}

fn think_fingerprint(
    seeds: &[String],
    direction: ThinkDirection,
    depth: Option<u8>,
    edges: Option<EdgeScope>,
) -> String {
    let canon = serde_json::to_string(&(seeds, direction, depth, edges.map(EdgeScope::as_str)))
        .expect("fingerprint canon serializes");
    wire_cursor::fingerprint(&canon)
}

fn require_seeds(seeds: &[String]) -> Result<(), ToolError> {
    if seeds.is_empty() {
        return Err(ToolError::InvalidInput(
            "think requires at least one seed".into(),
        ));
    }
    if seeds.len() > MAX_SEEDS {
        return Err(ToolError::InvalidInput(format!(
            "at most {MAX_SEEDS} seeds; got {}",
            seeds.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_seeds_rejected() {
        let err = require_seeds(&[]).expect_err("empty");
        assert!(err.to_string().contains("at least one seed"));
    }

    #[test]
    fn missing_think_cursor_fails_closed() {
        let missing = ThinkPageCursor {
            depth: 1,
            t: MemoryId::new(uuid::Uuid::nil()),
        };
        let err = walk_start(&[], Some(&missing)).expect_err("vanished cursor");
        assert!(err.to_string().contains("does not match"));
        assert!(!should_stop_walk(&[], Some(&missing), 1));
    }

    /// #676: a visit always carries `space`, null only when the owner is unknown.
    #[test]
    fn visit_schema_requires_the_nullable_space() {
        let schema =
            crate::catalog::schema::mcp_output_schema::<ThinkOutput>().expect("think schema");
        let visit = &schema["properties"]["visits"]["items"];
        let required = visit["required"].as_array().expect("required fields");
        assert!(required.contains(&serde_json::json!("space")));
        assert_eq!(
            visit["properties"]["space"]["type"],
            serde_json::json!(["string", "null"])
        );
    }
}
