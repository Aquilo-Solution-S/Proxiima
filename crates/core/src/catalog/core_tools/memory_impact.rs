//! Preview the local consequences of reconsidering one exact memory version.

use std::collections::{HashMap, HashSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::ancestry::{AncestorTarget, declared_grounds};
use crate::catalog::cursor as wire_cursor;
use crate::engine::row_reader::RowReader;
use crate::verbs::query::{QueryRequest, SupersessionStatus};
use crate::{
    EdgeKind, EdgeScope, EntityKind, InboundPinFilter, InboundPinQuery, MemoryId, PinTargetKind,
    ToolCtx, ToolError,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryImpactArgs {
    pub memory: String,
    #[serde(default = "default_depth")]
    pub depth: u8,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

fn default_depth() -> u8 {
    crate::ledger!(Proxiima.Edges.defaultWalkDepth)
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct MemoryImpactOutput {
    /// Exact version inspected. Only readable links within this store are followed.
    pub memory: Uuid,
    pub store: u16,
    /// Maximum distance inspected. Goals are leaves.
    pub depth: u8,
    /// On the last page, true when a readable link exists beyond the depth limit.
    pub depth_limited: bool,
    /// Whether the inspected version is the newest one the caller can read.
    pub is_current: bool,
    /// The newest readable version that would remain, or null for an empty series.
    pub head_after_forget: Option<Uuid>,
    /// Reasons for review. Several links can lead to the same item.
    pub links: Vec<ImpactLink>,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ImpactLink {
    /// Exact version of the memory or Goal that relies on `target`: by its
    /// own declaration, or for a Goal's evidence by keeping it in force.
    pub source: Uuid,
    pub kind: EntityKind,
    /// Whether the source is its series' current readable version.
    pub is_current: bool,
    pub relation: ImpactRelation,
    /// Exact memory version the source relies on.
    pub target: Uuid,
    /// For a Goal's evidence: the version of its series whose row declared,
    /// and pins, `target`. The source keeps it in force; it holds the pin
    /// only when it is that version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_by: Option<Uuid>,
    /// Length of this path from the inspected memory, in links.
    pub distance: u8,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImpactRelation {
    Origin,
    Subject,
    Evidence,
    MotivatedBy,
}

const CURSOR: wire_cursor::FingerprintedCursor = wire_cursor::FingerprintedCursor {
    version: crate::ledger!(Proxiima.Query.cursorVersion),
    source: "memory impact page",
    rebind_hint: "repeat the memory and depth that produced it",
};

/// Preview declared dependencies without changing versions or visibility.
///
/// # Errors
/// Returns malformed selectors, absent or unreadable roots, and storage failures.
pub async fn memory_impact(
    ctx: ToolCtx,
    args: MemoryImpactArgs,
) -> Result<MemoryImpactOutput, ToolError> {
    const MAX_DEPTH: u8 = crate::ledger!(Proxiima.Edges.maxWalkDepth);
    let root = ctx.resolve_memory(&args.memory)?;
    if crate::memory_store_number(root.into_inner()) != ctx.engine().store_number() {
        return Err(ToolError::InvalidInput(
            "impact requires a local memory version".into(),
        ));
    }
    if !(1..=MAX_DEPTH).contains(&args.depth) {
        return Err(ToolError::InvalidInput(format!(
            "depth must be between 1 and {MAX_DEPTH}"
        )));
    }
    let limit = super::resolve_page_limit(args.limit)?;
    let fingerprint =
        wire_cursor::fingerprint(&format!("impact:{}:{}", root.into_inner(), args.depth));
    let skip = args
        .cursor
        .as_deref()
        .map(|raw| CURSOR.decode::<u32>(&fingerprint, raw))
        .transpose()?
        .unwrap_or(0);
    let reader = ctx.engine().row_reader(ctx.authz()).await?;
    let (is_current, head_after_forget) = preview_head(&reader, root).await?;
    let mut page = Page {
        skip,
        limit: limit as usize,
        depth: args.depth,
        links: Vec::new(),
    };
    let stopped_at = page.walk(&ctx, &reader, root).await?;
    let has_more = stopped_at.is_some_and(|distance| distance <= args.depth);
    page.mark_heads(&reader).await?;
    let next_cursor = if has_more {
        let next = skip
            .checked_add(limit)
            .ok_or_else(|| ToolError::InvalidInput("impact cursor exhausted".into()))?;
        Some(CURSOR.encode(&fingerprint, &next))
    } else {
        None
    };
    Ok(MemoryImpactOutput {
        memory: root.into_inner(),
        store: ctx.engine().store_number(),
        depth: args.depth,
        depth_limited: stopped_at.is_some_and(|distance| distance > args.depth),
        is_current,
        head_after_forget,
        links: page.links,
        has_more,
        next_cursor,
    })
}

// A historical root must itself be visible. A readable sibling cannot grant
// access. The newest two live versions suffice even across gaps from forgetting.
async fn preview_head(
    reader: &RowReader<'_>,
    root: MemoryId,
) -> Result<(bool, Option<Uuid>), ToolError> {
    let mut request = QueryRequest::readable();
    request.include_payloads = false;
    request.supersession = SupersessionStatus::IncludeSuperseded;
    request.memory_ids.push(root);
    let missing = || ToolError::memory_not_found(root.into_inner().to_string());
    let row = reader
        .query(&request)
        .await?
        .memories
        .into_iter()
        .next()
        .ok_or_else(missing)?;
    request.memory_ids.clear();
    request.memory_handles.push(row.handle);
    request.limit = 2;
    let versions = reader.query(&request).await?.memories;
    let head = versions.first().ok_or_else(missing)?;
    Ok((
        head.id == root,
        versions
            .iter()
            .find(|r| r.id != root)
            .map(|r| r.id.into_inner()),
    ))
}

// Replay the authorized breadth-first walk through one link past the page.
// Keep only a count in the cursor. Every continuation rechecks its whole path.
struct Page {
    skip: u32,
    limit: usize,
    depth: u8,
    links: Vec<ImpactLink>,
}

impl Page {
    fn push(&mut self, link: ImpactLink) -> bool {
        if link.distance > self.depth {
            return true;
        }
        if self.skip > 0 {
            self.skip -= 1;
        } else if self.links.len() == self.limit {
            return true;
        } else {
            self.links.push(link);
        }
        false
    }

    // Return the distance of the first omitted link. Looking one step past
    // the boundary distinguishes a leaf from a truncated path without
    // disclosing any extra identifiers or counting candidate references.
    async fn walk(
        &mut self,
        ctx: &ToolCtx,
        reader: &RowReader<'_>,
        root: MemoryId,
    ) -> Result<Option<u8>, ToolError> {
        let mut seen = HashSet::from([root]);
        let mut frontier = vec![root];
        for distance in 1..=self.depth + 1 {
            let targets: HashSet<_> = frontier.iter().copied().collect();
            if self.goals(reader, &frontier, &targets, distance).await? {
                return Ok(Some(distance));
            }
            let mut next = Vec::new();
            let mut query = InboundPinQuery {
                targets: &frontier,
                kind: InboundPinFilter::Scope(EdgeScope::Structural),
                owner: None,
                memory_kind: None,
                supersession: SupersessionStatus::IncludeSuperseded,
                after: None,
                limit: super::MAX_PAGE_LIMIT,
                target_kind: PinTargetKind::Memory,
            };
            loop {
                let pins = reader.inbound_pin_nodes(query).await?;
                let kinds: HashMap<_, _> =
                    pins.iter().map(|p| (p.id, p.kind.entity_kind())).collect();
                let mut grounds = declared_grounds(ctx, reader, &pins).await?;
                // Payload hydration can return rows in any order.
                grounds.sort_by_key(|edge| std::cmp::Reverse((edge.source, edge.target.uuid())));
                grounds.dedup();
                for edge in grounds {
                    let AncestorTarget::Local(target) = edge.target else {
                        continue;
                    };
                    if !targets.contains(&target) {
                        continue;
                    }
                    let relation = match edge.kind {
                        EdgeKind::Origin => ImpactRelation::Origin,
                        EdgeKind::Reference => ImpactRelation::Subject,
                        EdgeKind::Read => continue,
                    };
                    if seen.insert(edge.source) {
                        next.push(edge.source);
                    }
                    if self.push(ImpactLink {
                        source: edge.source.into_inner(),
                        kind: kinds[&edge.source],
                        is_current: false,
                        relation,
                        target: target.into_inner(),
                        distance,
                        declared_by: None,
                    }) {
                        return Ok(Some(distance));
                    }
                }
                if pins.len() < query.limit as usize {
                    break;
                }
                query.after = pins.last().map(|p| p.id);
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        Ok(None)
    }

    // Resolve only this page and use the reader's heads, including exact
    // versions published through a Goal. The stored global head can differ.
    async fn mark_heads(&mut self, reader: &RowReader<'_>) -> Result<(), ToolError> {
        let mut req = QueryRequest::readable();
        req.include_payloads = false;
        req.memory_ids = self
            .links
            .iter()
            .filter(|link| link.kind != EntityKind::Goal)
            .map(|link| MemoryId::new(link.source))
            .collect();
        if req.memory_ids.is_empty() {
            return Ok(());
        }
        req.limit = super::MAX_PAGE_LIMIT;
        let heads: HashSet<_> = reader
            .query(&req)
            .await?
            .memories
            .into_iter()
            .map(|m| m.id.into_inner())
            .collect();
        for link in &mut self.links {
            link.is_current = link.kind == EntityKind::Goal || heads.contains(&link.source);
        }
        Ok(())
    }

    async fn goals(
        &mut self,
        reader: &RowReader<'_>,
        frontier: &[MemoryId],
        targets: &HashSet<MemoryId>,
        distance: u8,
    ) -> Result<bool, ToolError> {
        let mut request = QueryRequest::readable();
        request.entity_kind = Some(EntityKind::Goal);
        request.goal_memory_pins = frontier.to_vec();
        request.include_payloads = false;
        request.limit = super::MAX_PAGE_LIMIT;
        loop {
            let page = reader.query(&request).await?;
            for goal in page.goals {
                let evidence = goal.evidence.iter().map(|evidence| {
                    (
                        ImpactRelation::Evidence,
                        evidence.memory,
                        Some(evidence.declared_by.into_inner()),
                    )
                });
                let motivations = goal
                    .motivated_by
                    .iter()
                    .map(|id| (ImpactRelation::MotivatedBy, *id, None));
                for (relation, id, declared_by) in evidence.chain(motivations) {
                    if targets.contains(&id)
                        && self.push(ImpactLink {
                            source: goal.id.into_inner(),
                            kind: EntityKind::Goal,
                            is_current: true,
                            relation,
                            target: id.into_inner(),
                            distance,
                            declared_by,
                        })
                    {
                        return Ok(true);
                    }
                }
            }
            request.page.after = page.next_cursor;
            if request.page.after.is_none() {
                return Ok(false);
            }
        }
    }
}
