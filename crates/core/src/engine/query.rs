use super::Engine;
use crate::MemoryKind;
use crate::authz::AuthzContext;
use crate::error::ProtocolError;
use crate::read_models::MemorySchemaSpec;
use crate::storage_ports::QueryStoragePorts;
use crate::verbs::query::{
    EdgeExistsRequest, EdgeExistsResponse, EdgeReadRequest, EdgeReadResponse, MemoryLineageRequest,
    MemoryLineageResponse, QueryCursor, QueryRequest, QueryResponse, SidecarAtom,
};
use crate::verbs::schema::{SchemaRequest, SchemaResponse};
use crate::{OwnerId, OwnerScope, SchemaId};

impl Engine {
    /// Read declared pins both ways around one star under the ordinary
    /// row-read authority. Targets remain unadmitted internal selectors.
    ///
    /// # Errors
    /// Returns authorization or storage failures. The catalog read supplies
    /// its already-resolved page limit.
    pub(crate) async fn surrounding_pins(
        &self,
        authz: &AuthzContext,
        star: crate::verbs::query::PinStar,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<crate::verbs::query::SurroundingPin>, ProtocolError> {
        let owners = self.authorize_row_read(authz).await?;
        if owners.is_empty() {
            return Ok(Vec::new());
        }
        self.storage
            .query
            .memory_read
            .surrounding_pins(authz.owner_scope(), &owners, star, offset, limit)
            .await
            .map_err(|error| super::errors::internal_storage_error("surrounding_pins", &error))
    }

    /// Read the children, bound work and dependents of one Goal series.
    /// Storage names the candidate series; each is kept only if the caller's
    /// ordinary Goal or memory read returns it, with the head that read
    /// returned, so a forgotten, erased or unreadable series is absent.
    /// The caller has already read the Goal itself.
    ///
    /// # Errors
    /// Returns authorization or storage failures.
    pub(crate) async fn goal_links(
        &self,
        authz: &AuthzContext,
        goal: uuid::Uuid,
    ) -> Result<crate::verbs::query::GoalLinks, ProtocolError> {
        let rows = self
            .storage
            .query
            .memory_read
            .goal_link_rows(authz.owner_scope(), goal)
            .await
            .map_err(|error| super::errors::internal_storage_error("goal_link_rows", &error))?;
        // Each link holds at the head the read returns: a head written after
        // storage named its series may no longer name this Goal.
        let named = crate::GoalHandle::new(goal);
        let mut links = crate::verbs::query::GoalLinks {
            children: self
                .readable_goal_links(authz, rows.children, |row| row.parent_handle == Some(goal))
                .await?,
            dependents: self
                .readable_goal_links(authz, rows.dependents, |row| {
                    row.prerequisites.contains(&named)
                })
                .await?,
            // `Proxiima.Goals.relationShown`: a follow-up whose series the
            // caller cannot read is not named.
            follow_ups: self
                .readable_goal_links(authz, rows.follow_ups, |row| row.follows == Some(named))
                .await?,
            ..crate::verbs::query::GoalLinks::default()
        };
        if !rows.work.is_empty() {
            let mut req = QueryRequest::readable();
            req.limit = u32::try_from(rows.work.len()).unwrap_or(u32::MAX);
            req.memory_handles = rows.work;
            req.include_payloads = false;
            links.work = self
                .query(authz, &req)
                .await?
                .memories
                .into_iter()
                .map(|row| crate::verbs::query::GoalLink {
                    handle: row.handle,
                    head: row.id.into_inner(),
                })
                .collect();
        }
        links.children.sort_unstable();
        links.dependents.sort_unstable();
        links.follow_ups.sort_unstable();
        links.work.sort_unstable();
        links.work.dedup();
        Ok(links)
    }

    /// The Goal series among `handles` the caller's ordinary Goal read
    /// returns, each with the head it returned, where that head still
    /// `links`.
    async fn readable_goal_links(
        &self,
        authz: &AuthzContext,
        handles: Vec<uuid::Uuid>,
        links: impl Fn(&crate::verbs::query::GoalRow) -> bool,
    ) -> Result<Vec<crate::verbs::query::GoalLink>, ProtocolError> {
        if handles.is_empty() {
            return Ok(Vec::new());
        }
        let mut req = QueryRequest::readable();
        req.entity_kind = Some(crate::EntityKind::Goal);
        req.limit = u32::try_from(handles.len()).unwrap_or(u32::MAX);
        req.goal_handles = handles;
        req.include_payloads = false;
        Ok(self
            .query(authz, &req)
            .await?
            .goals
            .into_iter()
            .filter(|row| links(row))
            .map(|row| crate::verbs::query::GoalLink {
                handle: row.handle,
                head: row.id.into_inner(),
            })
            .collect())
    }

    /// docs/protocol.md
    /// default. Owner is not consulted.
    #[must_use]
    pub fn schema(&self, req: &SchemaRequest) -> SchemaResponse {
        self.registry.handle(req)
    }

    /// docs/protocol.md
    /// set (`S_read`). Caller passes the transport-extracted authorization
    /// context; the engine resolves the readable owners from it and filters
    /// results to `row owner ∈ S_read`.
    /// The request carries filters only; the engine supplies the complete
    /// readable owner set resolved from `authz` to storage.
    ///
    /// Heads-only requests need no per-schema natural-key filter: a head
    /// is the latest `t` on a `handle`, and `FactPayload`
    /// natural-key columns already decide which `handle` an ingest lands
    /// on (docs/build-a-spiice.md).
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context reads no owner,
    /// `InvalidArgument` when `req.limit == 0`
    /// or a selector is used outside its supported stream, or `Internal`
    /// when the storage query fails. A read set the host vetoes
    /// down to nothing answers an empty page, not an error.
    pub async fn query(
        &self,
        authz: &AuthzContext,
        req: &QueryRequest,
    ) -> Result<QueryResponse, ProtocolError> {
        let read_owners = self.authorize_row_read(authz).await?;
        let schemas = self.memory_schema_specs();
        let mut response = query_authorized(
            &self.storage.query,
            authz.owner_scope(),
            &schemas,
            &read_owners,
            req,
        )
        .await?;
        self.decide_goal_completion(authz, &mut response.goals)
            .await?;
        Ok(response)
    }

    /// Like [`Self::query`], restricted to rows owned by `owner` within the
    /// caller's authorized read set. Keeps `authz`'s full scope (including any
    /// Goal audience principal) intact so filtering by space selects rows
    /// without hiding guest-granted goals or published motivations belonging
    /// to `owner`.
    ///
    /// # Errors
    ///
    /// As [`Self::query`].
    pub(crate) async fn query_for_owner(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        req: &QueryRequest,
    ) -> Result<QueryResponse, ProtocolError> {
        let mut read_owners = self.authorize_row_read(authz).await?;
        read_owners.retain(|candidate| *candidate == owner);
        let schemas = self.memory_schema_specs();
        let mut response = query_authorized(
            &self.storage.query,
            authz.owner_scope(),
            &schemas,
            &read_owners,
            req,
        )
        .await?;
        self.decide_goal_completion(authz, &mut response.goals)
            .await?;
        Ok(response)
    }

    /// Settle each Goal row's completion for the reader `authz`
    /// (`Proxiima.Goals.completionOffered`) from what storage read with the
    /// page, in bulk: the route the write would take is the owner route
    /// whenever the reader administers the owner (one gate decision per
    /// owner), and else the reader's Goal route. An owner route held
    /// through the reader's stored Group membership admits it only while
    /// that membership, met with the sealed role, still administers the
    /// owner, as the write reads it again where it commits
    /// (`Proxiima.OwnerAuthority.recheckedAtCommit`): one membership read
    /// for the page, made only when such a route is open. No decision is
    /// observed and nothing is read per Goal.
    ///
    /// # Errors
    ///
    /// `Internal` when the membership read fails.
    async fn decide_goal_completion(
        &self,
        authz: &AuthzContext,
        rows: &mut [crate::verbs::query::GoalRow],
    ) -> Result<(), ProtocolError> {
        // `Causa.goal_achieve_admitted`: the owner route is taken
        // whenever the reader administers the owner.
        let mut owner_route = std::collections::HashMap::new();
        for row in rows.iter() {
            if authz.may_administer(&row.owner) {
                owner_route
                    .entry(row.owner)
                    .or_insert_with(|| self.owner_admin_admitted(authz, &row.owner));
            }
        }
        let rechecked: Vec<OwnerId> = owner_route
            .iter()
            .filter(|&(owner, admitted)| {
                *admitted && crate::storage_ports::role_held_through_membership(authz, *owner)
            })
            .map(|(owner, _)| *owner)
            .collect();
        if !rechecked.is_empty() {
            // The write refuses a reader with no owner scope; it is
            // offered nothing.
            let stored = match authz.owner_scope() {
                Some(scope) => Some((
                    scope,
                    self.storage()
                        .access_admin
                        .owner_access_read
                        .resolve_membership(Some(scope), &OwnerId::from(scope.subject()))
                        .await
                        .map_err(|error| {
                            super::errors::internal_storage_error("resolve_membership", &error)
                        })?,
                )),
                None => None,
            };
            for owner in rechecked {
                let current = stored.as_ref().is_some_and(|(scope, memberships)| {
                    memberships
                        .iter()
                        .find(|row| OwnerId::from(row.group) == owner)
                        .zip(scope.role_for_owner(&owner))
                        .is_some_and(|(row, sealed)| sealed.meet(row.role).administers())
                });
                owner_route.insert(owner, current);
            }
        }
        for row in rows {
            let route = match owner_route.get(&row.owner) {
                Some(&admitted) => crate::AchieveRoute::Owner { admitted },
                None => crate::AchieveRoute::Goal {
                    admitted: self.goal_edit_route_admitted(
                        authz,
                        crate::GoalHandle::new(row.handle),
                        row.owner,
                    ),
                },
            };
            row.completion = row.completion.decide(route);
        }
        Ok(())
    }

    /// The read access set (`S_read`) this context resolves to, after the
    /// host read vetoes: a vetoed owner is not in it. The set can be empty
    /// when every readable owner is vetoed; a pushdown scan over an empty
    /// set reads nothing.
    ///
    /// Every read verb above narrows to this set before it touches storage.
    /// A spiice that runs its own candidate scan needs the same set as a SQL
    /// predicate rather than as a post-filter: `proxiima_*.projection` carries
    /// a composite `gin(owner_id, search_tsv)`, and only an owner predicate on
    /// the projection itself lets that index serve the scan. Handing the set
    /// out is not a widening — it is the identical set the engine would have
    /// applied afterwards, applied earlier. The spiice still admits its
    /// candidates through [`Engine::query`]; pushing the owner down narrows
    /// what the scan reads, never what the caller may see.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context reads no owner. An all-vetoed
    /// set is `Ok` and empty.
    pub async fn authorized_read_owners(
        &self,
        authz: &AuthzContext,
    ) -> Result<Vec<OwnerId>, ProtocolError> {
        self.authorize_read(authz).await
    }

    /// Edge read scoped to the context's read access set (`S_read`). Same
    /// auth shape as `Query`; callers narrow by kind and/or endpoint.
    /// Edges are source-owned: an edge is visible iff its source is
    /// readable; a target the reader cannot read live is projected by
    /// [`crate::project_memory_target`] (forgotten, erased, else redacted)
    /// without id/kind leakage.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context authorizes no reads,
    /// `InvalidArgument` when `req.limit == 0`, or `Internal` when storage
    /// fails. An all-vetoed read set answers no edges, not an error.
    pub async fn read_edges(
        &self,
        authz: &AuthzContext,
        req: &EdgeReadRequest,
    ) -> Result<EdgeReadResponse, ProtocolError> {
        let read_owners = self.authorize_row_read(authz).await?;
        read_edges_authorized(&self.storage.query, authz.owner_scope(), &read_owners, req).await
    }

    /// Edge existence probe scoped to the context's read set (`S_read`), same
    /// source-owned visibility as `read_edges`: existence is disclosed only for
    /// edges whose source is readable.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context authorizes no reads, or `Internal`
    /// when storage fails. An all-vetoed read set answers `false`.
    pub async fn edge_exists(
        &self,
        authz: &AuthzContext,
        req: &EdgeExistsRequest,
    ) -> Result<EdgeExistsResponse, ProtocolError> {
        let read_owners = self.authorize_row_read(authz).await?;
        edge_exists_authorized(&self.storage.query, authz.owner_scope(), &read_owners, req).await
    }

    /// Provenance/Supersession lineage walk from one memory, in storage.
    /// Same auth shape as `Query`.
    ///
    /// Its ancestors follow local `origin` pins only. It does NOT apply the
    /// shared ancestor-edge rule (declared payload subjects as `reference`,
    /// other-store memories as leaves) that the `walk_memory_lineage` tool
    /// and `core_think` follow (`catalog::core_tools::ancestry`, #480), and
    /// names no other-store memory. Descendants follow `origin` pins, as the
    /// tool does.
    /// Every node carries its real hop distance (the start is 0, a memory
    /// first reached n hops away is n), in both directions and on every
    /// page.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context authorizes no reads, or
    /// `Internal` when storage fails. An all-vetoed read set walks nothing.
    pub async fn walk_memory_lineage(
        &self,
        authz: &AuthzContext,
        req: &MemoryLineageRequest,
    ) -> Result<MemoryLineageResponse, ProtocolError> {
        let read_owners = self.authorize_row_read(authz).await?;
        walk_memory_lineage_authorized(&self.storage.query, authz.owner_scope(), &read_owners, req)
            .await
    }

    /// Other-store edges recorded for `memory_ids` (#480), read under the
    /// same auth shape as `Query`. A row names a memory its store may refuse
    /// the caller: the ancestor walk renders each only as that store answers
    /// the caller.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context authorizes no reads, or
    /// `Internal` when storage fails. An all-vetoed read set reads nothing.
    pub(crate) async fn external_edges(
        &self,
        authz: &AuthzContext,
        memory_ids: &[crate::MemoryId],
    ) -> Result<Vec<(crate::MemoryId, uuid::Uuid, crate::EdgeKind)>, ProtocolError> {
        let read_owners = self.authorize_row_read(authz).await?;
        if read_owners.is_empty() || memory_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.storage
            .query
            .memory_read
            .external_edges(authz.owner_scope(), &read_owners, memory_ids)
            .await
            .map_err(|e| ProtocolError::internal(e.to_string()))
    }

    /// The turns of one conversation the context's writer recorded in
    /// `owner`'s space, in the order said (see
    /// [`crate::storage_ports::MemoryReadPort::conversation_turns`]).
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context reads no Facts of `owner`, or
    /// `Internal` when storage fails.
    pub(crate) async fn conversation_turns(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        wanted: crate::verbs::decision::TurnsWanted<'_>,
    ) -> Result<Vec<crate::verbs::decision::StoredTurn>, ProtocolError> {
        self.authorize_owner_read(authz, &owner, MemoryKind::Fact)
            .await?;
        let read_owners = self.authorize_read(authz).await?;
        self.storage
            .query
            .memory_read
            .conversation_turns(
                authz.owner_scope(),
                &owner,
                &read_owners,
                authz.writer().by,
                wanted,
            )
            .await
            .map_err(|err| super::errors::internal_storage_error("conversation_turns", &err))
    }

    /// What stands around one memory the caller already read
    /// (see [`crate::storage_ports::MemoryReadPort::why_rows`]).
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context authorizes no reads, or
    /// `Internal` when storage fails.
    pub(crate) async fn why_rows(
        &self,
        authz: &AuthzContext,
        memory_id: crate::MemoryId,
    ) -> Result<crate::verbs::decision::WhyRows, ProtocolError> {
        // A Goal the memory is published to opens the memory, not its space
        // (`Proxiima.Decisions.Reader`).
        let read_owners = self.authorize_read(authz).await?;
        self.storage
            .query
            .memory_read
            .why_rows(authz.owner_scope(), &read_owners, memory_id)
            .await
            .map_err(|err| super::errors::internal_storage_error("why_rows", &err))
    }

    /// Lineage nodes (kind, schema, snippet; distance 0) of the readable
    /// `memory_ids`, under the same auth shape as `Query`.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context authorizes no reads, or
    /// `Internal` when storage fails. An all-vetoed read set reads nothing.
    pub async fn lineage_nodes(
        &self,
        authz: &AuthzContext,
        memory_ids: &[crate::MemoryId],
    ) -> Result<Vec<crate::verbs::query::MemoryLineageNode>, ProtocolError> {
        let read_owners = self.authorize_row_read(authz).await?;
        if read_owners.is_empty() || memory_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.storage
            .query
            .memory_read
            .lineage_nodes(authz.owner_scope(), &read_owners, memory_ids)
            .await
            .map_err(|e| ProtocolError::internal(e.to_string()))
    }

    /// What the context may know of the `memory_ids` it cannot read live
    /// (see [`crate::storage_ports::MemoryReadPort::unread_targets`]). Same
    /// auth shape as [`Self::lineage_nodes`].
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context authorizes no reads, or
    /// `Internal` when storage fails.
    pub(crate) async fn unread_targets(
        &self,
        authz: &AuthzContext,
        memory_ids: &[crate::MemoryId],
    ) -> Result<crate::verbs::query::UnreadTargets, ProtocolError> {
        let read_owners = self.authorize_row_read(authz).await?;
        if read_owners.is_empty() || memory_ids.is_empty() {
            return Ok(crate::verbs::query::UnreadTargets::default());
        }
        self.storage
            .query
            .memory_read
            .unread_targets(authz.owner_scope(), &read_owners, memory_ids)
            .await
            .map_err(|e| ProtocolError::internal(e.to_string()))
    }

    /// Current owned series handle whose sidecar matches `columns`.
    ///
    /// Owner-only. A transferred series is a miss for the prior
    /// owner. Spiice code must not JOIN `memory_head` to answer this.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context reads nothing on `owner`,
    /// `InvalidArgument` when the column list is empty or an identifier
    /// is invalid, and `Internal` on storage failure.
    pub async fn owned_series_handle(
        &self,
        authz: &AuthzContext,
        owner: OwnerId,
        schema_id: &SchemaId,
        sidecar_table: &str,
        columns: &[(&str, SidecarAtom)],
    ) -> Result<Option<uuid::Uuid>, ProtocolError> {
        self.authorize_owner_read(authz, &owner, MemoryKind::Fact)
            .await?;
        self.storage
            .query
            .memory_read
            .owned_series_handle(
                authz.owner_scope(),
                owner,
                schema_id,
                sidecar_table,
                columns,
            )
            .await
            .map_err(|err| match err {
                crate::StorageError::ConstraintViolation(message) => {
                    crate::error::ProtocolError::invalid_argument("columns", message)
                }
                other => super::errors::internal_storage_error("owned_series_handle", &other),
            })
    }
}

pub(in crate::engine) async fn query_authorized(
    ports: &QueryStoragePorts,
    owner_scope: Option<&OwnerScope>,
    schemas: &[MemorySchemaSpec],
    read_owners: &[OwnerId],
    req: &QueryRequest,
) -> Result<QueryResponse, ProtocolError> {
    if req.limit == 0 {
        return Err(ProtocolError::invalid_argument("limit", "must be > 0"));
    }
    validate_query_cursor(req)?;
    validate_goal_selectors(req)?;
    validate_tag_selector(req)?;
    if read_owners.is_empty() {
        return Ok(QueryResponse {
            memories: Vec::new(),
            goals: Vec::new(),
            edges: Vec::new(),
            next_cursor: None,
        });
    }
    ports
        .memory_read
        .query_memories(owner_scope, read_owners, req, schemas)
        .await
        .map_err(|e| ProtocolError::internal(e.to_string()))
}

fn validate_query_cursor(req: &QueryRequest) -> Result<(), ProtocolError> {
    let Some(cursor) = &req.page.after else {
        return Ok(());
    };

    // `Proxiima.Query.cursorMatchesStream`.
    match req.entity_kind {
        None => Err(ProtocolError::invalid_argument(
            "page.after",
            "cursor requires a single entity_kind",
        )),
        Some(crate::EntityKind::Goal) if matches!(cursor, QueryCursor::Goal { .. }) => Ok(()),
        Some(
            crate::EntityKind::Fact
            | crate::EntityKind::Abstraction
            | crate::EntityKind::Perspective,
        ) if matches!(cursor, QueryCursor::Memory { .. }) => Ok(()),
        Some(_) => Err(ProtocolError::invalid_argument(
            "page.after",
            "cursor kind does not match entity_kind",
        )),
    }
}

/// A Goal selector filters one stream. Anywhere else the store would ignore
/// it and return a page wider than the caller asked for.
fn validate_goal_selectors(req: &QueryRequest) -> Result<(), ProtocolError> {
    // `Proxiima.Query.acceptsExactFilter`.
    if !req.goal_handles.is_empty() && req.entity_kind != Some(crate::EntityKind::Goal) {
        return Err(ProtocolError::invalid_argument(
            "goal_handles",
            "requires entity_kind Goal",
        ));
    }
    // `Proxiima.Query.goal_memory_pins_select_only_goals`.
    if !req.goal_memory_pins.is_empty() && req.entity_kind != Some(crate::EntityKind::Goal) {
        return Err(ProtocolError::invalid_argument(
            "goal_memory_pins",
            "requires entity_kind Goal",
        ));
    }
    if !req.memory_handles.is_empty() && req.entity_kind == Some(crate::EntityKind::Goal) {
        return Err(ProtocolError::invalid_argument(
            "memory_handles",
            "refused with entity_kind Goal",
        ));
    }
    if !req.referenced_goal_handles.is_empty() && req.entity_kind != Some(crate::EntityKind::Fact) {
        return Err(ProtocolError::invalid_argument(
            "referenced_goal_handles",
            "requires entity_kind Fact",
        ));
    }
    Ok(())
}

fn validate_tag_selector(req: &QueryRequest) -> Result<(), ProtocolError> {
    // `Proxiima.Query.acceptsExactFilter`.
    if !req.tags.is_empty()
        && !matches!(
            req.entity_kind,
            Some(
                crate::EntityKind::Fact
                    | crate::EntityKind::Abstraction
                    | crate::EntityKind::Perspective
            )
        )
    {
        return Err(ProtocolError::invalid_argument(
            "tags",
            "requires entity_kind Fact, Abstraction, or Perspective",
        ));
    }
    Ok(())
}

pub(in crate::engine) async fn read_edges_authorized(
    ports: &QueryStoragePorts,
    owner_scope: Option<&OwnerScope>,
    read_owners: &[OwnerId],
    req: &EdgeReadRequest,
) -> Result<EdgeReadResponse, ProtocolError> {
    if req.limit == 0 {
        return Err(ProtocolError::invalid_argument("limit", "must be > 0"));
    }
    if read_owners.is_empty() {
        return Ok(EdgeReadResponse {
            edges: Vec::new(),
            next_cursor: None,
        });
    }
    super::pin_read::read_edges_from_nodes(&ports.memory_read, owner_scope, read_owners, req).await
}

pub(in crate::engine) async fn edge_exists_authorized(
    ports: &QueryStoragePorts,
    owner_scope: Option<&OwnerScope>,
    read_owners: &[OwnerId],
    req: &EdgeExistsRequest,
) -> Result<EdgeExistsResponse, ProtocolError> {
    if read_owners.is_empty() {
        return Ok(EdgeExistsResponse { exists: false });
    }
    super::pin_read::edge_exists_from_nodes(&ports.memory_read, owner_scope, read_owners, req).await
}

pub(in crate::engine) async fn walk_memory_lineage_authorized(
    ports: &QueryStoragePorts,
    owner_scope: Option<&OwnerScope>,
    read_owners: &[OwnerId],
    req: &MemoryLineageRequest,
) -> Result<MemoryLineageResponse, ProtocolError> {
    if read_owners.is_empty() {
        return Ok(MemoryLineageResponse {
            nodes: Vec::new(),
            edges: Vec::new(),
            truncated: false,
            next_cursor: None,
        });
    }
    ports
        .memory_read
        .walk_memory_lineage(owner_scope, read_owners, req)
        .await
        .map_err(|e| ProtocolError::internal(e.to_string()))
}

#[cfg(test)]
#[path = "goal_links_tests.rs"]
mod goal_links_tests;

#[cfg(test)]
mod tests {
    use super::{validate_goal_selectors, validate_tag_selector};
    use crate::verbs::query::QueryRequest;
    use crate::{EntityKind, ErrorCode};

    fn request(entity_kind: Option<EntityKind>) -> QueryRequest {
        let mut req = QueryRequest::readable();
        req.entity_kind = entity_kind;
        req
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum Stream {
        Mixed,
        Fact,
        Abstraction,
        Perspective,
        Goal,
    }

    impl Stream {
        fn kind(self) -> Option<EntityKind> {
            match self {
                Self::Mixed => None,
                Self::Fact => Some(EntityKind::Fact),
                Self::Abstraction => Some(EntityKind::Abstraction),
                Self::Perspective => Some(EntityKind::Perspective),
                Self::Goal => Some(EntityKind::Goal),
            }
        }
    }

    #[derive(serde::Deserialize)]
    struct Vector<T> {
        #[serde(rename = "in")]
        input: (T, Stream),
        out: bool,
    }

    fn vectors<T: serde::de::DeserializeOwned>(rule: &str) -> Vec<Vector<T>> {
        let all: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json"))
                .expect("generated ledger vectors");
        serde_json::from_value(all[rule].clone()).expect("query vectors")
    }

    #[test]
    fn cursor_admission_matches_ledger_vectors() {
        use super::{QueryCursor, validate_query_cursor};

        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum Kind {
            Memory,
            Goal,
        }

        let id = uuid::Uuid::nil();
        for row in vectors::<Kind>("Proxiima.Query.cursorMatchesStream") {
            let (kind, stream) = row.input;
            let mut req = request(stream.kind());
            req.page.after = Some(match kind {
                Kind::Memory => QueryCursor::Memory {
                    created_at: time::OffsetDateTime::UNIX_EPOCH,
                    memory_id: crate::MemoryId::new(id),
                },
                Kind::Goal => QueryCursor::Goal {
                    handle: id,
                    goal_id: crate::GoalId::new(id),
                },
            });
            assert_eq!(validate_query_cursor(&req).is_ok(), row.out);
        }
    }

    #[test]
    fn exact_selector_admission_matches_ledger_vectors() {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum Filter {
            GoalHandles,
            GoalMemoryPins,
            ReferencedGoalHandles,
            Tags,
            Conversation,
        }

        for row in vectors::<Filter>("Proxiima.Query.acceptsExactFilter") {
            let (filter, stream) = row.input;
            let mut req = request(stream.kind());
            let result = match filter {
                Filter::GoalHandles => {
                    req.goal_handles = vec![uuid::Uuid::nil()];
                    validate_goal_selectors(&req)
                }
                Filter::GoalMemoryPins => {
                    req.goal_memory_pins = vec![crate::MemoryId::new(uuid::Uuid::nil())];
                    validate_goal_selectors(&req)
                }
                Filter::ReferencedGoalHandles => {
                    req.referenced_goal_handles = vec![uuid::Uuid::nil()];
                    validate_goal_selectors(&req)
                }
                Filter::Tags => {
                    req.tags = vec!["rust".into()];
                    validate_tag_selector(&req)
                }
                // A listing carries this filter, not an ordered entity query.
                Filter::Conversation => {
                    let mut search = crate::verbs::query::MemorySearchRequest::conversation(
                        crate::verbs::query::MemorySearchScope::Readable,
                        crate::verbs::query::ConversationListing {
                            conversation_id: "conversation".into(),
                            from: crate::verbs::query::ConversationFrom::Beginning,
                        },
                        1,
                    );
                    search.kind = req.entity_kind;
                    super::super::read_verbs::validate_search_request(&search)
                }
            };
            assert_eq!(result.is_ok(), row.out);
        }
    }

    #[test]
    fn goal_handles_select_only_the_goal_stream() {
        for kind in [
            None,
            Some(EntityKind::Fact),
            Some(EntityKind::Abstraction),
            Some(EntityKind::Perspective),
        ] {
            let mut req = request(kind);
            req.goal_handles = vec![uuid::Uuid::now_v7()];
            let err = validate_goal_selectors(&req).expect_err("refused outside Goal");
            assert_eq!(err.code, ErrorCode::InvalidArgument, "{kind:?}");
            assert!(err.message.contains("goal_handles"), "{}", err.message);
        }
        let mut req = request(Some(EntityKind::Goal));
        req.goal_handles = vec![uuid::Uuid::now_v7()];
        validate_goal_selectors(&req).expect("accepted on the Goal stream");
    }

    #[test]
    fn referenced_goal_handles_select_only_the_fact_stream() {
        for kind in [
            None,
            Some(EntityKind::Goal),
            Some(EntityKind::Abstraction),
            Some(EntityKind::Perspective),
        ] {
            let mut req = request(kind);
            req.referenced_goal_handles = vec![uuid::Uuid::now_v7()];
            let err = validate_goal_selectors(&req).expect_err("refused outside Fact");
            assert_eq!(err.code, ErrorCode::InvalidArgument, "{kind:?}");
            assert!(
                err.message.contains("referenced_goal_handles"),
                "{}",
                err.message
            );
        }
        let mut req = request(Some(EntityKind::Fact));
        req.referenced_goal_handles = vec![uuid::Uuid::now_v7()];
        validate_goal_selectors(&req).expect("accepted on the Fact stream");
    }

    #[test]
    fn requests_without_goal_selectors_pass() {
        validate_goal_selectors(&request(None)).expect("no selector, no constraint");
    }

    #[test]
    fn tag_selector_requires_one_memory_stream() {
        for kind in [None, Some(EntityKind::Goal)] {
            let mut req = request(kind);
            req.tags = vec!["rust".into()];
            let error = validate_tag_selector(&req).expect_err("no tagged Goal or mixed stream");
            assert_eq!(error.code, ErrorCode::InvalidArgument, "{kind:?}");
            assert!(error.message.contains("tags"), "{}", error.message);
        }
        for kind in [
            EntityKind::Fact,
            EntityKind::Abstraction,
            EntityKind::Perspective,
        ] {
            let mut req = request(Some(kind));
            req.tags = vec!["rust".into()];
            validate_tag_selector(&req).expect("tagged memory stream");
        }
        validate_tag_selector(&request(None)).expect("empty tags leave mixed queries unchanged");
        validate_tag_selector(&request(Some(EntityKind::Goal)))
            .expect("empty tags leave Goal queries unchanged");
    }
}
