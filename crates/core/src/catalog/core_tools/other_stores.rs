//! Wire-side numbered store routing, search fan-out, and remote reads.

use std::sync::Arc;

use tokio::time::timeout;

use super::recall::other_stores::StoreRecall;
use crate::MemoryKind;
use crate::storage_ports::other_stores::{
    OtherStoresError, OtherStoresService, ReadAt, ReadOrigin, RemoteAncestors, RemoteAncestorsPage,
    RemoteEdge, RemoteGraphRead, RemoteMemory, RemoteOriginRead, RemoteRead, RemoteRecall,
    RemoteSearch, RemoteSearchResult, StoreCaller, StoreInventory, StoreRoute, route_stores,
};
use crate::{ToolCtx, ToolError};

pub(crate) fn service(ctx: &ToolCtx) -> Option<Arc<OtherStoresService>> {
    ctx.service::<OtherStoresService>()
}

/// The owner a store read acts for: the one owner a narrowed context is
/// confined to, which is the only owner it may read as, else the call's owner.
/// The call itself stays at its own owner.
pub(crate) fn caller(ctx: &ToolCtx) -> StoreCaller<'_> {
    let authz = ctx.authz();
    StoreCaller {
        owner: authz.confined_owner().unwrap_or_else(|| ctx.owner()),
        authz,
    }
}

fn not_found(id: uuid::Uuid) -> ToolError {
    ToolError::memory_not_found(id)
}

/// THE mapping of a failed remote read onto the wire (#480).
///
/// An unknown store is `NotFound` (no existence leak, and the same answer as
/// "no other store wired"). Every other failure (unavailable, past the
/// deadline, an answer for a different memory, or anything else) says
/// nothing about whether the memory exists, so it is a retryable
/// [`ToolError::StoreUnavailable`] naming the store, never "not found".
/// An answer of "not found" or "erased" is not an error and never gets here.
pub(crate) fn remote_read_error(id: uuid::Uuid, error: &OtherStoresError) -> ToolError {
    match error {
        OtherStoresError::UnknownStore(_) => not_found(id),
        OtherStoresError::Unavailable(_)
        | OtherStoresError::DeadlineExceeded
        | OtherStoresError::MismatchedMemory { .. }
        | OtherStoresError::UnexpectedEdgeKind { .. }
        | OtherStoresError::LocalStoreInInventory(_)
        | OtherStoresError::DuplicateStoreInInventory(_)
        | OtherStoresError::UnsupportedSearch(_) => ToolError::StoreUnavailable {
            store: crate::memory_store_number(id),
        },
    }
}

pub(crate) async fn read_origin(
    ctx: &ToolCtx,
    id: uuid::Uuid,
) -> Result<(ReadOrigin, RemoteMemory), ToolError> {
    let service = service(ctx).ok_or_else(|| not_found(id))?;
    match service.read_origin(caller(ctx), id).await {
        Ok(Some(read)) => Ok(read),
        Ok(None) => Err(not_found(id)),
        Err(error) => Err(remote_read_error(id, &error)),
    }
}

/// The newest version of the series `id` belongs to, read through its issuing
/// store as the caller. A memory the caller cannot read, or an erased one, is
/// not found; an unavailable store is refused as such.
pub(crate) async fn read_head(ctx: &ToolCtx, id: uuid::Uuid) -> Result<RemoteMemory, ToolError> {
    let service = service(ctx).ok_or_else(|| not_found(id))?;
    match service
        .read_bounded(caller(ctx), id, ReadAt::SeriesHead)
        .await
    {
        Ok(RemoteRead::Found(memory)) => Ok(*memory),
        Ok(RemoteRead::NotFound | RemoteRead::Erased) => Err(not_found(id)),
        Err(error) => Err(remote_read_error(id, &error)),
    }
}

/// The one-hop edges of a remote memory, read through its store as the
/// caller. Unreadable or erased is not found, as for the memory itself.
pub(crate) async fn read_neighbor_edges(
    ctx: &ToolCtx,
    id: uuid::Uuid,
    scope: crate::EdgeScope,
) -> Result<Vec<RemoteEdge>, ToolError> {
    let service = service(ctx).ok_or_else(|| not_found(id))?;
    match service.neighbor_edges_bounded(caller(ctx), id, scope).await {
        Ok(RemoteGraphRead::Found(edges)) => Ok(edges),
        Ok(RemoteGraphRead::NotFound | RemoteGraphRead::Erased) => Err(not_found(id)),
        Err(error) => Err(remote_read_error(id, &error)),
    }
}

/// One ancestors page from a remote start, read through its store as the
/// caller. Unreadable or erased is not found, as for the memory itself.
pub(crate) async fn read_ancestors(
    ctx: &ToolCtx,
    id: uuid::Uuid,
    page: &RemoteAncestorsPage,
) -> Result<RemoteAncestors, ToolError> {
    let service = service(ctx).ok_or_else(|| not_found(id))?;
    match service.ancestors_bounded(caller(ctx), id, page).await {
        Ok(RemoteGraphRead::Found(ancestors)) => Ok(ancestors),
        Ok(RemoteGraphRead::NotFound | RemoteGraphRead::Erased) => Err(not_found(id)),
        Err(error) => Err(remote_read_error(id, &error)),
    }
}

/// The persistence carrier of one readable reference. Every wire spelling is a UUID.
#[derive(Debug)]
pub(crate) enum ResolvedMemory {
    Local(crate::MemoryId, MemoryKind),
    Remote(ReadOrigin),
}

impl ResolvedMemory {
    pub(crate) fn classified(&self) -> Result<(crate::MemoryId, MemoryKind), ToolError> {
        match self {
            Self::Local(id, kind) => Ok((*id, *kind)),
            Self::Remote(origin) => Ok((
                crate::MemoryId::new(origin.handle()),
                super::get_memory::memory_class(origin.kind())?,
            )),
        }
    }
}

/// Read each unique UUID through its issuing store as the caller.
#[cfg(test)]
pub(crate) async fn resolve_references(
    ctx: &ToolCtx,
    handles: &[String],
) -> Result<Vec<ResolvedMemory>, ToolError> {
    resolve_references_with_retained(ctx, handles, &[]).await
}

/// Resolve references while bypassing ordinary reads only for exact pins
/// sealed from a forked prior revision. All other handles use the caller's
/// normal local or remote read scope.
pub(crate) async fn resolve_references_with_retained(
    ctx: &ToolCtx,
    handles: &[String],
    retained: &[(crate::MemoryId, MemoryKind)],
) -> Result<Vec<ResolvedMemory>, ToolError> {
    let local_number = ctx.engine().store_number();
    let retained = retained
        .iter()
        .map(|(id, kind)| (id.into_inner(), *kind))
        .collect::<std::collections::HashMap<_, _>>();
    let mut seen = std::collections::HashSet::with_capacity(handles.len());
    let mut ids = Vec::with_capacity(handles.len());
    for raw in handles {
        let id = crate::catalog::parse_wire_uuid(raw)?;
        if seen.insert(id) {
            ids.push(id);
        }
    }
    let readable_ids = ids
        .iter()
        .copied()
        .filter(|id| !retained.contains_key(id))
        .collect::<Vec<_>>();
    let (local_ids, remote_ids): (Vec<_>, Vec<_>) = readable_ids
        .iter()
        .copied()
        .partition(|id| crate::memory_store_number(*id) == local_number);
    let mut remote = resolve_remote_origins(ctx, &remote_ids).await?.into_iter();
    let local_ids = local_ids
        .into_iter()
        .map(crate::MemoryId::new)
        .collect::<Vec<_>>();
    let mut local = ctx
        .resolve_memory_ids_with_kind(&local_ids)
        .await?
        .into_iter();
    let mut resolved = readable_ids
        .into_iter()
        .map(|id| {
            if crate::memory_store_number(id) == local_number {
                let (id, kind) = local.next().expect("one classified memory per local UUID");
                (id.into_inner(), ResolvedMemory::Local(id, kind))
            } else {
                let origin = remote.next().expect("one bounded result per remote UUID");
                (origin.handle(), ResolvedMemory::Remote(origin))
            }
        })
        .collect::<std::collections::HashMap<_, _>>();
    ids.into_iter()
        .map(|id| {
            retained.get(&id).map_or_else(
                || resolved.remove(&id).ok_or_else(|| not_found(id)),
                |kind| Ok(ResolvedMemory::Local(crate::MemoryId::new(id), *kind)),
            )
        })
        .collect::<Result<Vec<_>, _>>()
}

pub(crate) async fn resolve_remote_origins(
    ctx: &ToolCtx,
    ids: &[uuid::Uuid],
) -> Result<Vec<ReadOrigin>, ToolError> {
    let Some(first) = ids.first() else {
        return Ok(Vec::new());
    };
    let service = service(ctx).ok_or_else(|| not_found(*first))?;
    let reads = service.read_origins_bounded(caller(ctx), ids).await;
    // The first failing id in request order decides the error: deterministic.
    ids.iter()
        .zip(reads)
        .map(|(id, read)| match read {
            Ok(RemoteOriginRead::Found(origin, _)) => Ok(origin),
            Ok(RemoteOriginRead::NotFound | RemoteOriginRead::Erased) => Err(not_found(*id)),
            Err(error) => Err(remote_read_error(*id, &error)),
        })
        .collect()
}

/// The stores this caller may read. `None` where no other-stores port is wired
/// or it does not answer in time.
///
/// # Errors
///
/// Refuses an answered inventory containing local or duplicate store numbers.
pub async fn readable_stores(ctx: &ToolCtx) -> Result<Option<StoreInventory>, OtherStoresError> {
    let Some(service) = service(ctx) else {
        return Ok(None);
    };
    let local_number = ctx.engine().store_number();
    service.stores_bounded(caller(ctx), local_number).await
}

/// `schema`, the `inputSchema` of `tool`, for a caller with this `inventory`: a
/// tool that asks other stores gets `stores`, an enum of this store's number and
/// every readable store's, with their display names. Unchanged where there is no
/// other store to choose.
#[must_use]
pub fn render_stores(
    tool: &str,
    mut schema: serde_json::Value,
    inventory: &StoreInventory,
) -> serde_json::Value {
    use crate::protocol::tool::{CORE_RECALL, CORE_SEARCH_MEMORIES};
    use std::fmt::Write as _;
    let purpose = match tool {
        CORE_SEARCH_MEMORIES => {
            "Stores to search; omit for all of them. A schema_id only one store declares searches that store only. Other stores answer on the first page only. A federated page may skip local hits pushed past the limit because the local cursor is kept."
        }
        CORE_RECALL => {
            "Stores the query asks; omit for all of them. Each other store adds up to half of `limit` and four Goals; `store` names it on a sketch. With `space`, only this store."
        }
        _ => return schema,
    };
    if inventory.remotes().is_empty() {
        return schema;
    }
    let local_number = inventory.local_number();
    let mut names = vec![serde_json::Value::from(local_number)];
    let mut described = vec![
        serde_json::json!({"const": local_number, "description": "This deployment's own memories."}),
    ];
    let mut prose = format!("- `{local_number}`: this deployment's own memories.");
    for info in inventory.remotes() {
        names.push(serde_json::Value::from(info.number));
        described.push(
            serde_json::json!({"const": info.number, "title": info.name, "description": info.description}),
        );
        let _ = write!(
            prose,
            "\n- `{}` ({}): {}",
            info.number, info.name, info.description
        );
    }
    let property = serde_json::json!({
        "type": "array",
        "uniqueItems": true,
        "minItems": 1,
        "items": {"type": "integer", "minimum": 0, "maximum": 65535, "enum": names, "oneOf": described},
        "description": format!("{purpose}\n{prose}"),
    });
    if let Some(properties) = schema
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    {
        properties.insert("stores".into(), property);
    }
    schema
}

pub(crate) struct SearchStores {
    pub(crate) route: StoreRoute,
    pub(crate) service: Option<Arc<OtherStoresService>>,
    /// Other stores are wired but their list did not answer (failed or
    /// timed out), so the search ran locally only.
    pub(crate) inventory_unanswered: bool,
}

/// Route a search over the stores the caller may read.
pub(crate) async fn route_search(
    ctx: &ToolCtx,
    requested: Option<&[u16]>,
    schema_id: Option<&str>,
) -> Result<SearchStores, ToolError> {
    let local_number = ctx.engine().store_number();
    let service = service(ctx);
    let answered = match &service {
        Some(service) => Some(
            service
                .stores_bounded(caller(ctx), local_number)
                .await
                .map_err(|error| ToolError::Other(error.to_string()))?,
        ),
        None => None,
    };
    let mut inventory_unanswered = false;
    // `Proxiima.Query.inventoryFallback`.
    if matches!(answered, Some(None)) {
        if let Some(store) = requested
            .into_iter()
            .flatten()
            .copied()
            .find(|number| *number != local_number)
        {
            return Err(ToolError::StoreUnavailable { store });
        }
        inventory_unanswered = requested.is_none();
    }
    let readable = answered
        .flatten()
        .unwrap_or_else(|| StoreInventory::empty(local_number));
    let local_declares = |schema_id: &str| {
        ctx.engine()
            .registry()
            .schemas()
            .iter()
            .any(|info| info.schema_id.as_str() == schema_id)
    };
    let route = route_stores(requested, schema_id, local_declares, &readable)
        .map_err(ToolError::InvalidInput)?;
    Ok(SearchStores {
        route,
        service,
        inventory_unanswered,
    })
}

/// Omitted, `stores` takes the default route; an empty list names none.
pub(crate) fn require_a_store(requested: Option<&[u16]>) -> Result<(), ToolError> {
    if requested.is_some_and(<[u16]>::is_empty) {
        return Err(ToolError::InvalidInput(
            "stores must name at least one store when given".into(),
        ));
    }
    Ok(())
}

/// The input `reason` names asks this store alone. A named other store is
/// refused, never dropped in silence.
pub(crate) fn only_here(
    ctx: &ToolCtx,
    reason: &str,
    requested: Option<&[u16]>,
) -> Result<SearchStores, ToolError> {
    let local_number = ctx.engine().store_number();
    if requested
        .into_iter()
        .flatten()
        .any(|number| *number != local_number)
    {
        return Err(ToolError::InvalidInput(format!(
            "{reason}: it asks this store only; pass stores: [{local_number}] or omit stores"
        )));
    }
    Ok(SearchStores {
        route: StoreRoute {
            local: true,
            remotes: Vec::new(),
        },
        service: None,
        inventory_unanswered: false,
    })
}

/// Each store's answer, and why the others gave none.
type Answers<T> = (Vec<(u16, T)>, Vec<(u16, String)>);

/// Asks every store at once, each under the service's time bound.
async fn ask_each<T, Asked>(
    service: &OtherStoresService,
    stores: &[u16],
    ask: impl Fn(u16) -> Asked,
) -> Answers<T>
where
    Asked: Future<Output = Result<T, OtherStoresError>>,
{
    let calls = stores
        .iter()
        .map(|store| async { (*store, timeout(service.timeout(), ask(*store)).await) });
    let mut answered = Vec::new();
    let mut unanswered = Vec::new();
    for (store, result) in futures::future::join_all(calls).await {
        match result {
            Ok(Ok(result)) => answered.push((store, result)),
            Ok(Err(error)) => unanswered.push((store, error.to_string())),
            Err(elapsed) => unanswered.push((store, elapsed.to_string())),
        }
    }
    (answered, unanswered)
}

pub(crate) async fn search_remotes(
    ctx: &ToolCtx,
    service: &OtherStoresService,
    stores: &[u16],
    args: &RemoteSearch,
) -> Answers<RemoteSearchResult> {
    let caller = caller(ctx);
    ask_each(service, stores, |store| async move {
        let found = service.port().search(caller, store, args).await?;
        let mut found = checked_remote_hits(store, args.neighbor_edges, found)?;
        let limit = usize::try_from(args.limit).unwrap_or(usize::MAX);
        found.hits.truncate(limit);
        Ok(found)
    })
    .await
}

/// Every store's own recall of one question.
pub(crate) async fn recall_remotes(
    ctx: &ToolCtx,
    service: &OtherStoresService,
    stores: &[u16],
    asked: &RemoteRecall,
) -> Answers<StoreRecall> {
    let caller = caller(ctx);
    ask_each(service, stores, |store| async move {
        let recalled = service.port().recall(caller, store, asked).await?;
        StoreRecall::of(ctx, store, recalled, asked)
    })
    .await
}

/// A port response belongs to the requested numbered store and its edges to
/// its own hits, their copies and the requested edge scope, or the store did
/// not answer safely.
fn checked_remote_hits(
    store: u16,
    neighbor_edges: crate::NeighborEdges,
    result: RemoteSearchResult,
) -> Result<RemoteSearchResult, OtherStoresError> {
    let found: std::collections::HashSet<uuid::Uuid> = result
        .hits
        .iter()
        .flat_map(|hit| {
            std::iter::once(hit.handle).chain(hit.copies.iter().map(|copy| copy.memory))
        })
        .collect();
    if found
        .iter()
        .any(|memory| crate::memory_store_number(*memory) != store)
    {
        return Err(OtherStoresError::Unavailable(
            "search returned a memory from another store".into(),
        ));
    }
    match neighbor_edges.scope() {
        Some(scope) => {
            if let Some(disallowed) = result
                .neighbor_edges
                .iter()
                .find(|edge| !scope.includes(edge.kind))
            {
                return Err(OtherStoresError::UnexpectedEdgeKind {
                    requested: scope,
                    returned: disallowed.kind,
                });
            }
        }
        None if !result.neighbor_edges.is_empty() => {
            return Err(OtherStoresError::Unavailable(
                "search returned neighbor edges when none were requested".into(),
            ));
        }
        None => {}
    }
    if result
        .neighbor_edges
        .iter()
        .any(|edge| !found.iter().any(|memory| edge.touches(*memory)))
    {
        return Err(OtherStoresError::Unavailable(
            "search returned an edge of no memory it found".into(),
        ));
    }
    Ok(result)
}

#[cfg(test)]
#[path = "other_stores_tests.rs"]
mod tests;
