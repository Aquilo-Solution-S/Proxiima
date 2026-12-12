//! Shared ancestor traversal for Think and memory lineage.

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use crate::spiice::Provenance;
use crate::storage_ports::other_stores::{
    DEFAULT_REMOTE_BATCH_DEADLINE, MAX_LINEAGE_REMOTE_ORIGINS, NodeStatus, OtherStoresError,
    RemoteEdgeTarget, RemoteOriginRead, UnavailableReason,
};
use crate::{EdgeKind, EdgeScope, GetMemoriesReadRequest, MemoryId};
use crate::{ToolCtx, ToolError};

/// Where an ancestor edge lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum AncestorTarget {
    /// A memory of this store; the walk may expand it.
    Local(MemoryId),
    /// Another store's memory; a leaf.
    Remote(Uuid),
}

impl AncestorTarget {
    pub(crate) fn uuid(self) -> Uuid {
        match self {
            Self::Local(id) => id.into_inner(),
            Self::Remote(id) => id,
        }
    }
}

/// One ancestor edge: `source` was made from, or is about, `target`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AncestorEdge {
    pub(crate) source: MemoryId,
    pub(crate) target: AncestorTarget,
    pub(crate) kind: EdgeKind,
}

/// The ancestor edges of every `frontier` node the caller can read, newest
/// `(source, target)` first.
///
/// # Errors
///
/// Storage failures of the pin, payload, or external-edge reads.
pub(crate) async fn ancestor_edges(
    engine: &crate::Engine,
    ctx: &ToolCtx,
    frontier: &[MemoryId],
    scope: EdgeScope,
) -> Result<Vec<AncestorEdge>, ToolError> {
    if frontier.is_empty() {
        return Ok(Vec::new());
    }
    let pins = engine.pin_nodes(ctx.authz(), frontier).await?;
    let mut edges = declared_grounds(ctx, &pins).await?;
    let visible: Vec<_> = pins.iter().map(|node| node.id).collect();
    edges.extend(
        engine
            .external_edges(ctx.authz(), &visible)
            .await?
            .into_iter()
            .filter(|(_, _, kind)| scope.includes(*kind))
            .map(|(source, target, kind)| AncestorEdge {
                source,
                target: AncestorTarget::Remote(target),
                kind,
            }),
    );
    // Append reads last so the stable sort gives declared pins precedence.
    if scope.includes_reads() {
        for node in pins {
            edges.extend(node.reads.into_iter().map(|read| AncestorEdge {
                source: node.id,
                target: AncestorTarget::Local(read),
                kind: EdgeKind::Read,
            }));
        }
    }
    edges.sort_by_key(|edge| std::cmp::Reverse((edge.source, edge.target.uuid())));
    edges.dedup_by_key(|edge| (edge.source, edge.target));
    Ok(edges)
}

/// The same declarations determine what a memory rests on and which
/// memories rest on it. A reference in an unrelated field is not a subject.
pub(super) async fn declared_grounds(
    ctx: &ToolCtx,
    pins: &[crate::PinNode],
) -> Result<Vec<AncestorEdge>, ToolError> {
    let mut edges = Vec::new();
    let mut grounded = Vec::new();
    // `Proxiima.Edges.localAncestorKinds` and `Proxiima.Edges.structural_ancestors_exclude_read`.
    for node in pins {
        match ctx
            .registry()
            .provenance_of(&node.schema_id, node.kind.entity_kind())
        {
            None | Some(Provenance::OriginEdges) => {
                edges.extend(node.origins.iter().copied().map(|origin| AncestorEdge {
                    source: node.id,
                    target: AncestorTarget::Local(origin),
                    kind: EdgeKind::Origin,
                }));
            }
            Some(Provenance::PayloadOnly { subject_columns }) => {
                grounded.push((node.id, subject_columns));
            }
            Some(Provenance::None) => {}
        }
    }
    edges.extend(payload_subjects(ctx.engine(), ctx, &grounded).await?);
    Ok(edges)
}

/// The subjects `PayloadOnly` nodes ground in, read through the payload
/// fields their schemas declare, as `Reference` edges.
///
/// `get_memories` is the same owner-scoped read `proxiima://memories` uses,
/// so a subject the caller may not see is not returned and the walk simply
/// does not reach it — the ordinary shape of an absent node, not a redaction.
async fn payload_subjects(
    engine: &crate::Engine,
    ctx: &ToolCtx,
    grounded: &[(MemoryId, &'static [&'static str])],
) -> Result<Vec<AncestorEdge>, ToolError> {
    if grounded.is_empty() {
        return Ok(Vec::new());
    }
    let response = engine
        .get_memories(
            ctx.authz(),
            &GetMemoriesReadRequest {
                memory_ids: grounded.iter().map(|(id, _)| *id).collect(),
            },
        )
        .await?;
    let declared: HashMap<MemoryId, &'static [&'static str]> = grounded.iter().copied().collect();
    let mut subjects = Vec::new();
    for snapshot in response.memories {
        let (Some(columns), Some(payload)) =
            (declared.get(&snapshot.memory_id), snapshot.payload.as_ref())
        else {
            continue;
        };
        for reference in payload.references() {
            // `Proxiima.Payloads.payloadSubjects`.
            if columns.contains(&reference.field)
                && let Some(id) = reference.target.memory_id()
            {
                subjects.push(AncestorEdge {
                    source: snapshot.memory_id,
                    target: AncestorTarget::Local(id),
                    kind: EdgeKind::Reference,
                });
            }
        }
    }
    Ok(subjects)
}

/// An other-store memory a walk could not read: only `Unavailable` has a
/// reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unread {
    Erased,
    Unavailable(UnavailableReason),
}

impl Unread {
    pub(crate) fn status(self) -> NodeStatus {
        match self {
            Self::Erased => NodeStatus::Erased,
            Self::Unavailable(_) => NodeStatus::Unavailable,
        }
    }

    pub(crate) fn reason(self) -> Option<UnavailableReason> {
        match self {
            Self::Erased => None,
            Self::Unavailable(reason) => Some(reason),
        }
    }
}

/// How an other-store memory renders on a walk: from the read, or empty
/// with the reason it could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteProjection {
    /// The owner's UUID as the store reported it; `None` when it did not answer with the memory.
    pub(crate) space: Option<String>,
    pub(crate) kind: String,
    pub(crate) schema_id: String,
    pub(crate) snippet: String,
    pub(crate) unread: Option<Unread>,
}

impl RemoteProjection {
    /// The walk's target for the memory `id` this projects. It names `id`
    /// only when its store admitted the caller to it and answered with it;
    /// an erased memory is an erased target, and any other unread one is a
    /// redacted target, as a local target the caller cannot read.
    pub(crate) fn target(&self, id: Uuid) -> RemoteEdgeTarget {
        match self.unread {
            None => RemoteEdgeTarget::Visible(id),
            Some(Unread::Erased) => RemoteEdgeTarget::Erased,
            Some(Unread::Unavailable(_)) => RemoteEdgeTarget::Redacted,
        }
    }

    /// What a walk shows of a leaf it could not read: why, unless its store
    /// refused the caller it, which shows nothing.
    pub(crate) fn status(&self) -> Option<Unread> {
        self.unread
            .filter(|unread| *unread != Unread::Unavailable(UnavailableReason::NotReadable))
    }
}

/// [`crate::page_end`] for a walk whose item `capped`, when there is one, is
/// the first leaf the call's read cap left unread: the page ends before it,
/// on the last item it names, so that the next page reads that leaf. A page
/// that names nothing before it ends as `page_end` says.
pub(crate) fn page_end_before_cap(
    len: usize,
    limit: usize,
    capped: Option<usize>,
    names: impl Fn(usize) -> bool,
) -> usize {
    let end = crate::page_end(len, limit, &names);
    capped
        .filter(|capped| *capped < end)
        .and_then(|capped| (0..capped).rev().find(|&at| names(at)))
        .map_or(end, |last| last + 1)
}

/// Read `handles` (distinct, in walk order) through the port as the caller,
/// at most [`MAX_LINEAGE_REMOTE_ORIGINS`] of them under one call-wide
/// deadline; the rest render as `origin limit exceeded`.
pub(crate) async fn read_remote_targets(
    ctx: &ToolCtx,
    handles: &[Uuid],
) -> HashMap<Uuid, RemoteProjection> {
    let mut leaves = RemoteLeaves::new();
    leaves.read(ctx, handles).await;
    leaves.read
}

/// One call's reads of other-store memories: each read once, at most
/// [`MAX_LINEAGE_REMOTE_ORIGINS`] of them, all under one deadline from the
/// first read, however often the call asks.
pub(crate) struct RemoteLeaves {
    read: HashMap<Uuid, RemoteProjection>,
    /// Port reads this call may still make.
    budget: usize,
    deadline: Option<tokio::time::Instant>,
}

impl RemoteLeaves {
    pub(crate) fn new() -> Self {
        Self {
            read: HashMap::new(),
            budget: MAX_LINEAGE_REMOTE_ORIGINS,
            deadline: None,
        }
    }

    /// How the store answered for `id`; `None` before it was asked.
    pub(crate) fn get(&self, id: Uuid) -> Option<&RemoteProjection> {
        self.read.get(&id)
    }

    /// Whether the call's read cap left `id` unread.
    pub(crate) fn capped(&self, id: Uuid) -> bool {
        self.get(id).is_some_and(|leaf| {
            leaf.unread == Some(Unread::Unavailable(UnavailableReason::OriginLimitExceeded))
        })
    }

    /// How `id` renders, when the caller may know it: its store admitted
    /// the caller to it. `None` for every other leaf, one past the call's
    /// read cap included, and for one this call has not asked for.
    pub(crate) fn visible(&self, id: Uuid) -> Option<&RemoteProjection> {
        self.get(id)
            .filter(|leaf| leaf.target(id) == RemoteEdgeTarget::Visible(id))
    }

    /// Read the `handles` (in walk order) not yet read, as far as the budget
    /// reaches; the rest render as `origin limit exceeded`.
    pub(crate) async fn read(&mut self, ctx: &ToolCtx, handles: &[Uuid]) {
        let mut asked = HashSet::new();
        let fresh: Vec<Uuid> = handles
            .iter()
            .copied()
            .filter(|handle| !self.read.contains_key(handle) && asked.insert(*handle))
            .collect();
        let service = super::other_stores::service(ctx);
        let has_service = service.is_some();
        let readable = fresh.len().min(self.budget);
        self.budget -= readable;
        let reads = match service {
            Some(service) if readable > 0 => {
                let deadline = *self.deadline.get_or_insert_with(|| {
                    tokio::time::Instant::now() + DEFAULT_REMOTE_BATCH_DEADLINE
                });
                Some(
                    service
                        .read_origins_until(
                            super::other_stores::caller(ctx),
                            &fresh[..readable],
                            deadline,
                        )
                        .await,
                )
            }
            _ => None,
        };
        // No port wired: every target is on a store this deployment does not know.
        let reads = reads.unwrap_or_else(|| {
            fresh[..readable]
                .iter()
                .map(|handle| {
                    Err(OtherStoresError::UnknownStore(crate::memory_store_number(
                        *handle,
                    )))
                })
                .collect()
        });
        let mut read_by_handle: HashMap<Uuid, _> =
            fresh.iter().take(readable).copied().zip(reads).collect();
        for handle in &fresh {
            let read = read_by_handle.remove(handle);
            let capped = has_service && read.is_none();
            self.read
                .insert(*handle, project_remote_read(read.as_ref(), capped));
        }
    }
}

pub(crate) fn project_remote_read(
    read: Option<&Result<RemoteOriginRead, OtherStoresError>>,
    capped: bool,
) -> RemoteProjection {
    const SNIPPET_CHARS: usize = crate::ledger!(Proxiima.Edges.maxRemoteSketchChars);
    let unread = |unread| RemoteProjection {
        space: None,
        kind: String::new(),
        schema_id: String::new(),
        snippet: String::new(),
        unread: Some(unread),
    };
    let unavailable = |reason| unread(Unread::Unavailable(reason));
    match read {
        Some(Ok(RemoteOriginRead::Found(_, memory))) => RemoteProjection {
            space: Some(memory.owner.to_string()),
            kind: memory.kind.as_str().to_string(),
            schema_id: memory.schema_id.clone(),
            snippet: memory.body.chars().take(SNIPPET_CHARS).collect(),
            unread: None,
        },
        Some(Ok(RemoteOriginRead::Erased)) => unread(Unread::Erased),
        Some(Err(OtherStoresError::DeadlineExceeded)) => {
            unavailable(UnavailableReason::DeadlineExceeded)
        }
        _ if capped => unavailable(UnavailableReason::OriginLimitExceeded),
        // The store answered that the caller cannot read it, or there is no
        // such store (also: no other store wired).
        Some(Ok(RemoteOriginRead::NotFound) | Err(OtherStoresError::UnknownStore(_))) | None => {
            unavailable(UnavailableReason::NotReadable)
        }
        // The store failed or answered for another memory: retry later.
        Some(Err(_)) => unavailable(UnavailableReason::StoreUnavailable),
    }
}
