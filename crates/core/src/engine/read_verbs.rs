use crate::MemoryKind;
use crate::SearchProjectionColumnKind;
use crate::authz::{AuthzContext, InvokingTool};
use crate::catalog::core_tools::memory::RestoreTool;
use crate::edge::{Edge, EdgeScope, NeighborEdges};
use crate::error::ProtocolError;
use crate::read_models::{
    AdmittedRestore, ForgottenPage, ForgottenPosition, GroundingSchemaSpec, MemoryCounts,
    MemorySchemaSpec, MemorySnapshot, PageLimit, Restorable, RetractedGroundsPage,
    RetractedGroundsRequest, RetractedGroundsSummary,
};
use crate::storage::{MemoryGraphIdentity, MemoryGraphPayloadRow, StorageError};
use crate::storage_ports::other_stores::ReadAt;
use crate::storage_ports::{ReadVerbStoragePorts, WriteAuthority, role_held_through_membership};
use crate::verbs::query::{
    FactCitationReadback, FactCitations, MAX_RELEVANCE_SEARCH_DEPTH, MemorySearchRequest,
    MemorySearchResult, SearchCursor, SearchMode, SearchOrder, SearchTimeBasis,
};
use crate::verbs::schema::{MemorySearchProjection, payload_entity_kind};
use crate::{FactPayload as _, Tool as _, UtteranceV1};
use crate::{MemoryId, OwnerId, SchemaId, SchemaVersion};

use super::Engine;
use super::pipeline::{ENTRY_NOT_FOUND_MESSAGE, write_limit};

const NEIGHBOR_EDGE_LIMIT: usize = crate::ledger!(Proxiima.Edges.maxNeighborPins);

/// The neighbour edges a search page of `hits` rows reads: each
/// `Proxiima.Search.pageSizeMax` hits keep `Proxiima.Edges.maxNeighborPins`,
/// so a large listing page reads as many edges per hit as a search page does.
fn search_neighbor_edge_limit(hits: usize) -> usize {
    NEIGHBOR_EDGE_LIMIT * hits.div_ceil(crate::verbs::query::MAX_SEARCH_PAGE_LIMIT as usize)
}

#[derive(Debug, Clone)]
pub struct SearchReadRequest {
    pub search: MemorySearchRequest,
    pub include_body: bool,
    pub neighbor_edges: NeighborEdges,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchReadResponse {
    pub memories: Vec<MemorySearchResult>,
    /// At least one further match exists past the last returned row;
    /// see [`crate::verbs::query::MemorySearchPage`].
    pub has_more: bool,
    pub candidate_bound: crate::storage_ports::CandidateBound,
    /// See [`crate::verbs::query::MemorySearchPage::recency_resume_before`].
    pub recency_resume_before: Option<(time::OffsetDateTime, MemoryId)>,
    /// See [`crate::verbs::query::MemorySearchPage::purge_epochs`].
    pub purge_epochs: Vec<(OwnerId, u64)>,
    pub payloads: Vec<MemoryGraphPayloadRow>,
    pub neighbor_edges: Vec<Edge>,
    /// The citation of each returned Fact that cites an object, where the caller
    /// reads its space by a role: none of a Fact that only a Goal shows.
    pub citations: FactCitations,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetMemoryReadRequest {
    pub memory_id: MemoryId,
    pub neighbor_edges: NeighborEdges,
    /// The version `memory_id` names, or the head of its series.
    pub at: crate::storage_ports::other_stores::ReadAt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetMemoryReadResponse {
    pub memory: Option<MemorySnapshot>,
    pub neighbor_edges: Vec<Edge>,
    /// Whether the local neighbor sample omitted edges in the requested scope.
    /// Absent when neighbor edges were not requested.
    pub neighbor_edges_truncated: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetMemoriesReadRequest {
    pub memory_ids: Vec<MemoryId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetMemoriesReadResponse {
    /// Snapshots for the visible subset of the requested ids; unknown and
    /// invisible ids are simply absent (deliberately indistinguishable).
    pub memories: Vec<MemorySnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetGraphReadRequest {
    pub owner: OwnerId,
}

#[derive(Debug, Clone)]
pub struct GetGraphReadResponse {
    pub pending_embedding_jobs: u64,
    pub failed_embedding_jobs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactCitationReadRequest {
    pub fact_memory_id: MemoryId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactsCitingObjectReadRequest {
    pub cited_object_id: uuid::Uuid,
    /// Max citing Facts per page.
    pub limit: u32,
    /// Keyset resume point from a previous page's `next_cursor`; `None`
    /// starts from the newest citing Fact.
    pub after: Option<crate::verbs::query::FactCitationCursor>,
}

/// An Owner already resolved and admitted for search by
/// [`Engine::authorize_search_owner`]. Only constructible inside this module
/// so [`Engine::search_authorized_owners`] cannot skip the read gate or
/// re-invoke a non-idempotent owner resolver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct AuthorizedSearchOwner(OwnerId);

impl AuthorizedSearchOwner {
    pub(crate) const fn owner(self) -> OwnerId {
        self.0
    }
}

/// Why [`Engine::search_authorized_owners`] failed.
#[derive(Debug)]
pub(crate) enum SearchReadError {
    /// Storage answered [`StorageError::RouteRevisionStale`], a route revision
    /// below its Owner's durable minimum checked in the read's own transaction
    /// ([`crate::verbs::query::MemorySearchRequest::route_revisions`]), or
    /// [`StorageError::Unavailable`], the backend itself. The same search may succeed when retried, or read
    /// without vectors.
    Unavailable(ProtocolError),
    Protocol(ProtocolError),
}

impl From<ProtocolError> for SearchReadError {
    fn from(err: ProtocolError) -> Self {
        Self::Protocol(err)
    }
}

impl From<SearchReadError> for ProtocolError {
    fn from(err: SearchReadError) -> Self {
        match err {
            SearchReadError::Unavailable(err) | SearchReadError::Protocol(err) => err,
        }
    }
}

impl Engine {
    /// The Owner a search of `requested` reads: the read gate's resolution,
    /// which a host's owner resolver may move to another Owner. A caller
    /// that routes or attributes search rows per Owner keys them by this one,
    /// since storage returns rows of the resolved Owner.
    ///
    /// # Errors
    ///
    /// `Forbidden` when the resolver or the read gate refuses the caller.
    pub(crate) async fn authorize_search_owner(
        &self,
        authz: &AuthzContext,
        requested: &OwnerId,
    ) -> Result<AuthorizedSearchOwner, ProtocolError> {
        let owner = crate::stage_timing::timed(
            "search_authorization",
            self.authorize_owner_read(authz, requested, MemoryKind::Fact),
        )
        .await?;
        Ok(AuthorizedSearchOwner(owner))
    }

    /// Every Owner the context reads, as the reads by id see them (a host's
    /// veto drops an Owner), each already authorized for a search: the owner
    /// resolver, which names an Owner a caller asks for by key, is not asked
    /// about an Owner the read set itself names.
    ///
    /// # Errors
    ///
    /// `Forbidden` when the context reads no Owner.
    pub(crate) async fn authorize_every_search_owner(
        &self,
        authz: &AuthzContext,
    ) -> Result<Vec<AuthorizedSearchOwner>, ProtocolError> {
        Ok(self
            .authorize_read(authz)
            .await?
            .into_iter()
            .map(AuthorizedSearchOwner)
            .collect())
    }

    /// Execute a search over Owners already authorized by
    /// [`Self::authorize_search_owner`], without invoking the owner resolver
    /// a second time.
    pub(crate) async fn search_authorized_owners(
        &self,
        authz: &AuthzContext,
        authorized: &[AuthorizedSearchOwner],
        req: &SearchReadRequest,
    ) -> Result<SearchReadResponse, SearchReadError> {
        validate_search_request(&req.search)?;
        let mut owners: Vec<OwnerId> = authorized.iter().map(|entry| entry.owner()).collect();
        owners.sort_unstable();
        owners.dedup();
        if owners.is_empty() {
            let _ = self.authorize_row_read(authz).await?;
            return Ok(SearchReadResponse {
                memories: Vec::new(),
                has_more: false,
                candidate_bound: crate::storage_ports::CandidateBound::Complete,
                recency_resume_before: None,
                purge_epochs: Vec::new(),
                payloads: Vec::new(),
                neighbor_edges: Vec::new(),
                citations: FactCitations::new(),
            });
        }
        search_authorized(
            &self.storage.read_verb,
            self.registry.search_projections(),
            &self.memory_schema_specs(),
            authz,
            &owners,
            req,
        )
        .await
    }

    /// Hydrate one-hop neighbor edges for one already-authorized Owner's
    /// surviving search hits, scoped strictly to that Owner so neighbor
    /// visibility never depends on how search statements grouped Owners.
    pub(crate) async fn neighbor_edges_for_authorized_owner(
        &self,
        authz: &AuthzContext,
        owner: AuthorizedSearchOwner,
        memory_ids: &[MemoryId],
        scope: EdgeScope,
    ) -> Result<Vec<Edge>, ProtocolError> {
        if memory_ids.is_empty() {
            return Ok(Vec::new());
        }
        crate::stage_timing::timed(
            "storage_neighbors",
            super::pin_read::neighbor_edges_from_nodes(
                &self.storage.read_verb.memory_read,
                authz.owner_scope(),
                &[owner.owner()],
                memory_ids,
                scope,
                search_neighbor_edge_limit(memory_ids.len()),
            ),
        )
        .await
    }

    /// Owner-scoped memory search plus domain hydration for MCP projections.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArgument` when `min_score`/`semantic_weight` fall
    /// outside `0.0..=1.0`, when `semantic_weight` is set on a mode other
    /// than [`crate::verbs::query::SearchMode::Hybrid`], or when `after`
    /// disagrees with `order` or exceeds the relevance pagination depth
    /// bound, or when a queryless listing carries non-lexical mode,
    /// non-recency order, an embedding, or score options;
    /// `Forbidden` when the context cannot access the requested scope;
    /// `Internal` when
    /// storage reads fail.
    // Similarity retrieval does not author pins.
    pub async fn search(
        &self,
        authz: &AuthzContext,
        req: &SearchReadRequest,
    ) -> Result<SearchReadResponse, ProtocolError> {
        validate_search_request(&req.search)?;
        let owners = match &req.search.scope {
            crate::verbs::query::MemorySearchScope::Readable => {
                self.authorize_row_read(authz).await?
            }
            crate::verbs::query::MemorySearchScope::Owner(owner) => {
                let owner = crate::stage_timing::timed(
                    "search_authorization",
                    self.authorize_owner_read(authz, owner, MemoryKind::Fact),
                )
                .await?;
                vec![owner]
            }
            crate::verbs::query::MemorySearchScope::Owners(requested) => {
                if requested.is_empty() {
                    let _ = self.authorize_row_read(authz).await?;
                    return Ok(SearchReadResponse {
                        memories: Vec::new(),
                        has_more: false,
                        candidate_bound: crate::storage_ports::CandidateBound::Complete,
                        recency_resume_before: None,
                        purge_epochs: Vec::new(),
                        payloads: Vec::new(),
                        neighbor_edges: Vec::new(),
                        citations: FactCitations::new(),
                    });
                }
                let mut unique_requested = requested.clone();
                unique_requested.sort_unstable();
                unique_requested.dedup();
                let mut owners = Vec::with_capacity(unique_requested.len());
                for owner in &unique_requested {
                    owners.push(
                        crate::stage_timing::timed(
                            "search_authorization",
                            self.authorize_owner_read(authz, owner, MemoryKind::Fact),
                        )
                        .await?,
                    );
                }
                owners.sort_unstable();
                owners.dedup();
                owners
            }
        };
        search_authorized(
            &self.storage.read_verb,
            self.registry.search_projections(),
            &self.memory_schema_specs(),
            authz,
            &owners,
            req,
        )
        .await
        .map_err(ProtocolError::from)
    }

    /// Single-memory read plus optional neighbor-edge domain rows.
    ///
    /// # Errors
    ///
    /// Returns `NotFound` when `req.memory_id` does not exist or is not
    /// visible to the caller (deliberately indistinguishable), `Forbidden`
    /// when the context itself authorizes nothing, and `Internal` when
    /// storage reads fail.
    pub async fn get_memory(
        &self,
        authz: &AuthzContext,
        req: &GetMemoryReadRequest,
    ) -> Result<GetMemoryReadResponse, ProtocolError> {
        self.row_reader(authz).await?.get_memory(req).await
    }

    /// Batch single-memory read: snapshots for the subset of
    /// `req.memory_ids` visible to the caller's read-owner set. Unknown
    /// and invisible ids are omitted rather than erroring, so a caller
    /// can only observe "not returned" (deliberately indistinguishable).
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context authorizes no read owners, and
    /// `Internal` when storage reads fail.
    pub async fn get_memories(
        &self,
        authz: &AuthzContext,
        req: &GetMemoriesReadRequest,
    ) -> Result<GetMemoriesReadResponse, ProtocolError> {
        self.row_reader(authz).await?.get_memories(req).await
    }

    /// Owner-scoped persisted one-liners. Missing/unreadable ids are absent.
    ///
    /// # Errors
    ///
    /// `Forbidden` when the context authorizes no reads; `Internal` on storage.
    pub async fn load_sketches(
        &self,
        authz: &AuthzContext,
        memory_ids: &[MemoryId],
    ) -> Result<Vec<crate::read_models::MemorySketch>, ProtocolError> {
        self.row_reader(authz)
            .await?
            .load_sketches(memory_ids)
            .await
    }

    /// How many current memories the caller can read, by kind: one per
    /// series head and one per Goal. Scoped to the same read set as
    /// [`Engine::query`]; storage narrows it per kind.
    ///
    /// # Errors
    ///
    /// `Forbidden` when the context reads no owner; `Internal` on storage.
    pub async fn memory_counts(&self, authz: &AuthzContext) -> Result<MemoryCounts, ProtocolError> {
        self.row_reader(authz).await?.memory_counts().await
    }

    /// Page live head Abstractions and Perspectives whose direct grounds
    /// include at least one readable forgotten or witnessed erased Memory,
    /// newest first. Returns an empty page when no owner is readable.
    ///
    /// # Errors
    ///
    /// `Forbidden` when read authorization fails; `Internal` on storage.
    pub async fn list_retracted_grounds(
        &self,
        authz: &AuthzContext,
        req: &RetractedGroundsRequest,
    ) -> Result<RetractedGroundsPage, ProtocolError> {
        let read_owners = self.authorize_row_read(authz).await?;
        if read_owners.is_empty() {
            return Ok(RetractedGroundsPage {
                memories: Vec::new(),
                next_cursor: None,
            });
        }
        let grounding = self.grounding_schema_specs();
        let schemas = self.memory_schema_specs();
        self.storage
            .read_verb
            .memory_read
            .list_retracted_grounds(authz.owner_scope(), &read_owners, req, &grounding, &schemas)
            .await
            .map_err(|err| storage_error("list_retracted_grounds", &err))
    }

    /// Page what is forgotten in the spaces `authz` reads, or in `space` alone,
    /// as far as it could restore it now, last forgotten first. Whoever may not
    /// restore an entry gets no sign of it.
    ///
    /// # Errors
    ///
    /// `Forbidden` when read authorization fails; `Internal` on storage.
    pub async fn forgotten(
        &self,
        authz: &AuthzContext,
        space: Option<OwnerId>,
        limit: PageLimit,
        after: Option<ForgottenPosition>,
    ) -> Result<ForgottenPage, ProtocolError> {
        let mut spaces = self.authorize_read(authz).await?;
        spaces.retain(|owner| space.is_none_or(|space| space == *owner));
        let restorable = self.restorable(authz, spaces);
        if restorable.0.is_empty() {
            return Ok(ForgottenPage::default());
        }
        let port = &self.storage.read_verb.memory_read;
        let schemas = self.memory_schema_specs();
        port.forgotten(authz.owner_scope(), &restorable, limit, after, &schemas)
            .await
            .map_err(|err| storage_error("forgotten", &err))
    }

    /// What `core_restore` would be admitted to in `spaces`: memories as
    /// [`Self::restore_memory_in_its_space`] asks, Goals as
    /// [`Self::restore_goal`] asks. No decision is observed.
    // `Proxiima.ForgetRestore.namedAfterForget`,
    // `Proxiima.ForgetRestore.only_who_restores_is_told`.
    fn restorable(&self, authz: &AuthzContext, spaces: Vec<OwnerId>) -> Restorable {
        let authz = authz.clone().invoked_by_tool(InvokingTool {
            name: RestoreTool::NAME,
            effect: RestoreTool::EFFECT,
        });
        // A write the host resolves to another owner reaches nothing here.
        let admitted = |authz: &AuthzContext, space: OwnerId, authority: WriteAuthority| {
            (self.write_admitted(authz, &space, authority) == Some(space)).then(|| {
                AdmittedRestore {
                    space,
                    authority,
                    held_through_membership: role_held_through_membership(authz, space),
                }
            })
        };
        let of_space = |space: OwnerId| {
            let memories = authz.clone().narrowed_to_owner(space).and_then(|own| {
                let authority = WriteAuthority::Memory(write_limit(&own, &space));
                admitted(&own, space, authority)
            });
            [
                memories,
                admitted(&authz, space, WriteAuthority::GoalForget),
            ]
        };
        Restorable(spaces.into_iter().flat_map(of_space).flatten().collect())
    }

    /// Direct-ground retraction summary for the given live derived `memory_ids`.
    ///
    /// Uses the same storage inspection rules as [`Self::list_retracted_grounds`].
    /// Entries are returned only for readable derived memories with at least one
    /// forgotten or erased direct ground. Returns an empty map when no owner is
    /// readable or `memory_ids` is empty.
    ///
    /// # Errors
    ///
    /// `Forbidden` when read authorization fails; `Internal` on storage.
    pub async fn retracted_grounds_for(
        &self,
        authz: &AuthzContext,
        memory_ids: &[MemoryId],
    ) -> Result<std::collections::HashMap<MemoryId, RetractedGroundsSummary>, ProtocolError> {
        self.row_reader(authz)
            .await?
            .retracted_grounds_for(memory_ids)
            .await
    }

    /// Owner-scoped pin carriers for the given `t`s. Missing/unreadable
    /// ids are absent.
    ///
    /// # Errors
    ///
    /// `Forbidden` when the context authorizes no reads; `Internal` on storage.
    pub async fn pin_nodes(
        &self,
        authz: &AuthzContext,
        memory_ids: &[MemoryId],
    ) -> Result<Vec<crate::PinNode>, ProtocolError> {
        self.row_reader(authz).await?.pin_nodes(memory_ids).await
    }

    /// Newest-first inbound pin page.
    ///
    /// # Errors
    ///
    /// `Forbidden` when the context authorizes no reads; `Internal` on storage.
    pub async fn inbound_pin_nodes(
        &self,
        authz: &AuthzContext,
        query: crate::storage_ports::InboundPinQuery<'_>,
    ) -> Result<Vec<crate::PinNode>, ProtocolError> {
        self.row_reader(authz).await?.inbound_pin_nodes(query).await
    }

    /// Owner-scoped graph overview domain read.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context cannot access `req.owner` or
    /// is not its admin ([`crate::Role::administers`]), and `Internal` when
    /// storage reads fail.
    pub async fn get_graph(
        &self,
        authz: &AuthzContext,
        req: &GetGraphReadRequest,
    ) -> Result<GetGraphReadResponse, ProtocolError> {
        // `Proxiima.Query.permitsReadSurface`.
        let permit = self.authorize_owner_admin(authz, &req.owner).await?;
        get_graph_authorized(&self.storage.read_verb, authz.owner_scope(), permit.owner()).await
    }

    /// One row per embedding job of `entities` for `owner`.
    ///
    /// Each row is one job whose memory this caller can read. A processing
    /// job's state carries how long its claim has been held, from the
    /// database clock. Pending and failed jobs carry no claim age. This is
    /// not [`Self::embedding_coverage`], which returns counters for an
    /// operator.
    ///
    /// An empty `entities` reads nothing. More than
    /// [`crate::MAX_EMBEDDING_DIAGNOSTIC_UNITS`] memories is refused.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` when `entities` is over the bound, `Forbidden`
    /// when `authz` cannot read `owner`, and `Internal` on storage faults.
    pub async fn embedding_job_diagnostics(
        &self,
        authz: &AuthzContext,
        owner: &OwnerId,
        entities: &[MemoryId],
    ) -> Result<Vec<crate::EmbeddingJobDiagnostic>, ProtocolError> {
        if let Err(crate::StorageError::ConstraintViolation(message)) =
            crate::check_diagnostic_unit_count(entities.len())
        {
            return Err(ProtocolError::invalid_argument("entities", message));
        }
        let owner = self
            .authorize_owner_read(authz, owner, MemoryKind::Fact)
            .await?;
        if entities.is_empty() {
            return Ok(Vec::new());
        }
        self.storage
            .read_verb
            .embedding_job
            .embedding_job_diagnostics(authz.owner_scope(), &owner, entities)
            .await
            .map_err(|err| storage_error("embedding_job_diagnostics", &err))
    }

    /// Confirmed-id inverse citation read for one Fact memory.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when `req.fact_memory_id` is no Fact the context
    /// reads, and `Internal` when storage reads fail.
    pub async fn read_fact_citation(
        &self,
        authz: &AuthzContext,
        req: &FactCitationReadRequest,
    ) -> Result<Option<FactCitationReadback>, ProtocolError> {
        let read_owners = self.authorize_row_read(authz).await?;
        if read_owners.is_empty() {
            return Err(ProtocolError::forbidden(ENTRY_NOT_FOUND_MESSAGE));
        }
        let found = self
            .storage
            .read_verb
            .memory_inspect
            .load_memories_by_ids(
                authz.owner_scope(),
                &read_owners,
                &[req.fact_memory_id],
                &self.memory_schema_specs(),
            )
            .await
            .map_err(|err| storage_error("load_memories_by_ids", &err))?;
        // Only a Fact the context reads has a citation to read: any other memory
        // answers as a missing one does.
        if !found.iter().any(|memory| {
            memory.kind == crate::EntityKind::Fact
                && authz.may_read_entry(&memory.owner, memory.kind)
        }) {
            return Err(ProtocolError::forbidden(ENTRY_NOT_FOUND_MESSAGE));
        }
        read_fact_citation_authorized(
            &self.storage.read_verb,
            authz.owner_scope(),
            &read_owners,
            req.fact_memory_id,
        )
        .await
    }

    /// Read-set-scoped inverse citation read for a stateful Fact entity head.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context authorizes no read owners, and
    /// `Internal` when storage reads fail.
    /// Read-set-scoped citation-to-Fact read-back.
    ///
    /// # Errors
    ///
    /// Returns `Forbidden` when the context authorizes no read owners, and
    /// `Internal` when storage reads fail.
    pub async fn facts_citing_object(
        &self,
        authz: &AuthzContext,
        req: &FactsCitingObjectReadRequest,
    ) -> Result<crate::verbs::query::FactCitationPage, ProtocolError> {
        let read_owners = self.authorize_row_read(authz).await?;
        if read_owners.is_empty() {
            return Ok(crate::verbs::query::FactCitationPage {
                facts: Vec::new(),
                next_cursor: None,
                has_more: false,
            });
        }
        let schemas = self.memory_schema_specs();
        facts_citing_object_authorized(
            &self.storage.read_verb,
            authz.owner_scope(),
            &read_owners,
            req,
            &schemas,
        )
        .await
    }

    /// The registry's memory-bearing schemas, as the read verbs want them.
    ///
    /// `payload_entity_kind` is both the filter and the projection: a kind
    /// with no `EntityKind` is not a memory, so the `None` it returns is the
    /// same answer a separate `filter` would have given. Selecting and
    /// converting in one step is what keeps an "impossible" arm off the
    /// `match` — there is no second place for the two lists to disagree.
    ///
    /// Each spec carries display fields from the schema contract: the body is
    /// derived from a projected `Text` field, while tags use the declaration's
    /// single `tag_column` accessor even when search is disabled. Search hits
    /// and by-id reads therefore share one tag source.
    pub(in crate::engine) fn memory_schema_specs(&self) -> Vec<MemorySchemaSpec> {
        let projections = self.registry.search_projections();
        let contracts = self.registry.contracts();
        self.registry
            .list()
            .into_iter()
            .filter_map(|schema| {
                let kind = payload_entity_kind(schema.kind)?;
                let projection = projections.iter().find(|projection| {
                    projection.kind == schema.kind
                        && projection.schema_id == schema.schema_id
                        && projection.schema_version == schema.schema_version
                });
                let body_field = projection.and_then(|projection| {
                    projection
                        .fields
                        .iter()
                        .find(|field| {
                            field.kind == SearchProjectionColumnKind::Text
                                && field.column != "title"
                        })
                        .map(|field| field.column.clone())
                });
                let tag_field = contracts
                    .iter()
                    .flat_map(|contract| contract.schemas)
                    .find(|declared| {
                        declared.kind == schema.kind
                            && declared.id.schema_id() == schema.schema_id
                            && declared.id.schema_version() == schema.schema_version
                    })
                    .and_then(|declared| declared.search.tag_column())
                    .map(str::to_owned);
                Some(
                    MemorySchemaSpec::new(
                        kind,
                        SchemaId::new(schema.schema_id.as_str().to_string()),
                        SchemaVersion::new(schema.schema_version.into_inner()),
                        schema.sidecar_table,
                    )
                    .with_display_fields(body_field, tag_field),
                )
            })
            .collect()
    }

    /// Registry-derived grounding classification for every registered derived
    /// Memory schema, shared by [`Self::list_retracted_grounds`] and
    /// [`Self::retracted_grounds_for`].
    pub(in crate::engine) fn grounding_schema_specs(&self) -> Vec<GroundingSchemaSpec> {
        crate::read_models::grounding_schema_specs(&self.registry)
    }
}

/// The filter for one conversation narrows Facts only
/// (`Proxiima.Query.acceptsExactFilter`,
/// `Proxiima.Query.a_conversation_selects_only_facts`), on the one listing
/// that reads it.
fn validate_conversation_listing(search: &MemorySearchRequest) -> Result<(), ProtocolError> {
    if search.conversation.is_none() {
        return Ok(());
    }
    if search.kind != Some(crate::EntityKind::Fact) {
        return Err(ProtocolError::invalid_argument(
            "conversation",
            "requires kind Fact",
        ));
    }
    if search.query.is_some()
        || search.time_basis != SearchTimeBasis::Observed
        || search.after.is_some()
        || search.skip > 0
    {
        return Err(ProtocolError::invalid_argument(
            "conversation",
            "a conversation is a listing on the observation clock, paged by its own position",
        ));
    }
    Ok(())
}

/// Admission check for caller-supplied search knobs, shared by every
/// entry into the search verb: bounds, the cursor/order pairing, and
/// the modes each knob is meaningful in. Storage re-validates the
/// cursor/order pairing as defense in depth for direct port callers.
pub(super) fn validate_search_request(search: &MemorySearchRequest) -> Result<(), ProtocolError> {
    if search.kind == Some(crate::EntityKind::Goal) {
        return Err(ProtocolError::invalid_argument(
            "kind",
            crate::verbs::query::GOAL_IS_NOT_A_SEARCH_KIND,
        ));
    }
    if search.query.is_none() {
        if !matches!(search.order, SearchOrder::Recency) {
            return Err(ProtocolError::invalid_argument(
                "order",
                "a listing requires order=recency",
            ));
        }
        if !matches!(search.mode, SearchMode::Lexical) {
            return Err(ProtocolError::invalid_argument(
                "mode",
                "a listing requires lexical mode",
            ));
        }
        if search.min_score.is_some() {
            return Err(ProtocolError::invalid_argument(
                "min_score",
                "min_score requires a query",
            ));
        }
        if search.semantic_weight.is_some() {
            return Err(ProtocolError::invalid_argument(
                "semantic_weight",
                "semantic_weight requires a query",
            ));
        }
        if search.semantic.is_some() {
            return Err(ProtocolError::invalid_argument(
                "semantic",
                "a listing cannot carry a semantic vector",
            ));
        }
    }
    validate_conversation_listing(search)?;
    if search.skip > 0 {
        if search.query.is_some() {
            return Err(ProtocolError::invalid_argument(
                "skip",
                "skip applies only to a listing: omit the query and use order=recency",
            ));
        }
        if search.after.is_some() {
            return Err(ProtocolError::invalid_argument(
                "skip",
                "skip applies only to a listing's first page, not after a cursor",
            ));
        }
    }
    if let Some(floor) = search.min_score
        && !crate::verbs::query::valid_search_score(floor)
    {
        return Err(ProtocolError::invalid_argument(
            "min_score",
            "min_score must be within 0.0..=1.0",
        ));
    }
    if let Some(weight) = search.semantic_weight {
        if !crate::verbs::query::valid_search_score(weight) {
            return Err(ProtocolError::invalid_argument(
                "semantic_weight",
                "semantic_weight must be within 0.0..=1.0",
            ));
        }
        // Only hybrid fusion reads the weight; lexical and semantic ranking
        // discard it. Saying so beats accepting a knob that does nothing,
        // which reads as a ranking that ignored the caller.
        if !matches!(search.mode, SearchMode::Hybrid) {
            return Err(ProtocolError::invalid_argument(
                "semantic_weight",
                "semantic_weight applies only to mode=hybrid",
            ));
        }
    }
    if let Some(after) = search.after {
        after
            .check_order(search.order, search.time_basis)
            .map_err(|why| ProtocolError::invalid_argument("cursor", why))?;
    }
    match search.after {
        Some(after @ SearchCursor::Relevance { .. })
            if after.seen() > MAX_RELEVANCE_SEARCH_DEPTH =>
        {
            Err(ProtocolError::invalid_argument(
                "cursor",
                "relevance pagination depth exceeded; narrow the query or switch to order=recency",
            ))
        }
        _ => Ok(()),
    }
}

pub(super) async fn search_page(
    ports: &ReadVerbStoragePorts,
    search_projections: &[MemorySearchProjection],
    owner_scope: Option<&crate::OwnerScope>,
    search: &MemorySearchRequest,
) -> Result<crate::verbs::query::MemorySearchPage, SearchReadError> {
    crate::stage_timing::timed(
        "storage_search",
        ports
            .memory_read
            .search_memories(owner_scope, search, search_projections),
    )
    .await
    .map_err(|err| match err {
        StorageError::Unavailable(_) | StorageError::RouteRevisionStale(_) => {
            SearchReadError::Unavailable(storage_error("search_memories", &err))
        }
        err => SearchReadError::Protocol(storage_error("search_memories", &err)),
    })
}

pub(in crate::engine) async fn search_authorized(
    ports: &ReadVerbStoragePorts,
    search_projections: &[MemorySearchProjection],
    schemas: &[MemorySchemaSpec],
    authz: &AuthzContext,
    read_owners: &[OwnerId],
    req: &SearchReadRequest,
) -> Result<SearchReadResponse, SearchReadError> {
    let owner_scope = authz.owner_scope();
    let mut effective = req.search.clone();
    effective.read_owners = read_owners.to_vec();
    let page = search_page(ports, search_projections, owner_scope, &effective).await?;
    let mut memories = page.results;

    let identities = memories
        .iter()
        .map(|row| MemoryGraphIdentity {
            memory_id: row.memory_id,
            owner: row.owner_id,
            kind: row.kind,
            schema_id: row.schema_id.clone(),
        })
        .collect::<Vec<_>>();
    let spaces = spaces_read(authz, read_owners);
    let ranked = req.search.query.is_some();
    let mut payloads = found_payloads(
        ports,
        schemas,
        owner_scope,
        &spaces,
        &identities,
        (ranked, req.include_body),
    )
    .await?;
    // A memory forgotten or handed to another space since the search has no
    // payload row, and leaves the page as it would have left the search.
    let stored = payloads
        .iter()
        .map(|payload| payload.memory_id)
        .collect::<std::collections::HashSet<_>>();
    memories.retain(|row| stored.contains(&row.memory_id));
    // A hit a Goal shows from an Owner the caller does not read carries no
    // citation: every row gives its own up, and the response keeps the others.
    let citing = memories
        .iter()
        .filter(|row| spaces.contains(&row.owner_id))
        .map(|row| row.memory_id)
        .collect::<std::collections::HashSet<_>>();
    let citations = payloads
        .iter_mut()
        .filter_map(|payload| Some((payload.memory_id, payload.citation.take()?)))
        .filter(|(memory, _)| citing.contains(memory))
        .collect::<FactCitations>();
    let neighbor_edges = if let Some(scope) = req.neighbor_edges.scope()
        && !memories.is_empty()
    {
        hydrate_search_neighbors(
            &ports.memory_read,
            owner_scope,
            read_owners,
            &req.search.scope,
            &memories,
            scope,
        )
        .await?
    } else {
        Vec::new()
    };

    Ok(SearchReadResponse {
        memories,
        has_more: page.has_more,
        candidate_bound: page.candidate_bound,
        recency_resume_before: page.recency_resume_before,
        purge_epochs: page.purge_epochs,
        payloads,
        neighbor_edges,
        citations,
    })
}

/// The spaces `authz` reads among `read_owners`, which can name an Owner of which a
/// Goal shows rows and the caller reads no space. Asked once for an answer: a role
/// that ends meanwhile holds for all of it or for none.
pub(super) fn spaces_read(
    authz: &AuthzContext,
    read_owners: &[OwnerId],
) -> std::collections::HashSet<OwnerId> {
    let spaces = read_owners.iter().copied();
    spaces
        .filter(|owner| authz.may_read(owner, crate::MemoryKind::Fact))
        .collect()
}

/// The stored payloads of `found`, in one snapshot. A turn that a query found
/// carries the lines around it where `spaces` holds its owner
/// (`Proxiima.Search.showsNextTurn`).
pub(super) async fn found_payloads(
    ports: &ReadVerbStoragePorts,
    schemas: &[MemorySchemaSpec],
    owner_scope: Option<&crate::OwnerScope>,
    spaces: &std::collections::HashSet<OwnerId>,
    found: &[MemoryGraphIdentity],
    (ranked, include_body): (bool, bool),
) -> Result<Vec<MemoryGraphPayloadRow>, ProtocolError> {
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let next_of = found
        .iter()
        .filter(|row| {
            row.schema_id.as_str() == UtteranceV1::SCHEMA_ID
                && shows_next_turn(ranked, spaces.contains(&row.owner))
        })
        .map(|row| row.memory_id)
        .collect::<Vec<_>>();
    crate::stage_timing::timed(
        "storage_payloads",
        ports.memory_read.load_memory_graph_payloads(
            owner_scope,
            found,
            schemas,
            include_body,
            &next_of,
        ),
    )
    .await
    .map_err(|err| storage_error("load_memory_graph_payloads", &err))
}

/// A turn a query found shows the next one only to a reader of its space.
/// `Proxiima.Search.showsNextTurn`,
/// `Proxiima.Search.a_next_turn_needs_what_reading_on_needs`.
const fn shows_next_turn(ranked: bool, owner_readable: bool) -> bool {
    ranked && owner_readable
}

async fn hydrate_search_neighbors(
    memory_read: &crate::storage_ports::MemoryReadHandle,
    owner_scope: Option<&crate::OwnerScope>,
    read_owners: &[OwnerId],
    scope: &crate::verbs::query::MemorySearchScope,
    memories: &[crate::verbs::query::MemorySearchResult],
    edge_scope: EdgeScope,
) -> Result<Vec<Edge>, ProtocolError> {
    match scope {
        crate::verbs::query::MemorySearchScope::Owners(_) => {
            let mut by_owner: std::collections::BTreeMap<OwnerId, Vec<MemoryId>> =
                std::collections::BTreeMap::new();
            for row in memories {
                by_owner
                    .entry(row.owner_id)
                    .or_default()
                    .push(row.memory_id);
            }
            // Query neighbor pins strictly per hit Owner so grouping multiple
            // selected Owners into one statement never exposes cross-owner
            // inbound pins that would disappear when Owners split across
            // statements.
            let per_owner = crate::stage_timing::timed(
                "storage_neighbors",
                futures::future::try_join_all(by_owner.into_iter().map(
                    |(owner, ids)| async move {
                        super::pin_read::neighbor_edges_from_nodes(
                            memory_read,
                            owner_scope,
                            &[owner],
                            &ids,
                            edge_scope,
                            search_neighbor_edge_limit(ids.len()),
                        )
                        .await
                    },
                )),
            )
            .await?;
            Ok(per_owner.into_iter().flatten().collect())
        }
        crate::verbs::query::MemorySearchScope::Readable
        | crate::verbs::query::MemorySearchScope::Owner(_) => {
            let memory_ids: Vec<MemoryId> = memories.iter().map(|row| row.memory_id).collect();
            // Preserve the full authorized read set for `Readable` so
            // cross-owner inbound pins from other readable Owners remain
            // visible (`Owner` already carries a single-Owner slice).
            crate::stage_timing::timed(
                "storage_neighbors",
                super::pin_read::neighbor_edges_from_nodes(
                    memory_read,
                    owner_scope,
                    read_owners,
                    &memory_ids,
                    edge_scope,
                    search_neighbor_edge_limit(memory_ids.len()),
                ),
            )
            .await
        }
    }
}

pub(in crate::engine) async fn get_memory_authorized(
    ports: &ReadVerbStoragePorts,
    owner_scope: Option<&crate::OwnerScope>,
    read_owners: &[OwnerId],
    schemas: &[MemorySchemaSpec],
    req: &GetMemoryReadRequest,
) -> Result<GetMemoryReadResponse, ProtocolError> {
    if read_owners.is_empty() {
        return Err(ProtocolError::not_found("memory not found"));
    }
    // `Causa.selectsReadableMemory`. A pin keeps its exact admission.
    let memory_id = match req.at {
        ReadAt::Version => req.memory_id,
        ReadAt::SeriesHead => ports
            .memory_inspect
            .load_series_head(owner_scope, read_owners, req.memory_id)
            .await
            .map_err(|err| storage_error("load_series_head", &err))?
            .ok_or_else(|| ProtocolError::not_found("memory not found"))?,
    };
    let mut found = ports
        .memory_inspect
        .load_memories_by_ids(owner_scope, read_owners, &[memory_id], schemas)
        .await
        .map_err(|err| storage_error("load_memories_by_ids", &err))?;
    let Some(memory) = found.pop() else {
        return Err(ProtocolError::not_found("memory not found"));
    };
    let (neighbor_edges, neighbor_edges_truncated) = if let Some(scope) = req.neighbor_edges.scope()
    {
        let mut edges = super::pin_read::neighbor_edges_from_nodes(
            &ports.memory_read,
            owner_scope,
            read_owners,
            &[memory_id],
            scope,
            NEIGHBOR_EDGE_LIMIT + 1,
        )
        .await?;
        let truncated = edges.len() > NEIGHBOR_EDGE_LIMIT;
        edges.truncate(NEIGHBOR_EDGE_LIMIT);
        (edges, Some(truncated))
    } else {
        (Vec::new(), None)
    };
    Ok(GetMemoryReadResponse {
        memory: Some(memory),
        neighbor_edges,
        neighbor_edges_truncated,
    })
}

pub(in crate::engine) async fn get_graph_authorized(
    ports: &ReadVerbStoragePorts,
    owner_scope: Option<&crate::OwnerScope>,
    owner: &OwnerId,
) -> Result<GetGraphReadResponse, ProtocolError> {
    let job_status = ports
        .embedding_job
        .count_embedding_job_status(owner_scope, owner)
        .await
        .map_err(|err| storage_error("count_embedding_job_status", &err))?;
    Ok(GetGraphReadResponse {
        pending_embedding_jobs: job_status.pending,
        failed_embedding_jobs: job_status.failed,
    })
}

pub(in crate::engine) async fn read_fact_citation_authorized(
    ports: &ReadVerbStoragePorts,
    owner_scope: Option<&crate::OwnerScope>,
    read_owners: &[OwnerId],
    fact_memory_id: MemoryId,
) -> Result<Option<FactCitationReadback>, ProtocolError> {
    let mut citations = ports
        .citation
        .citations_of_facts(owner_scope, read_owners, &[fact_memory_id])
        .await
        .map_err(|err| storage_error("citations_of_facts", &err))?;
    Ok(citations.remove(&fact_memory_id))
}

pub(in crate::engine) async fn facts_citing_object_authorized(
    ports: &ReadVerbStoragePorts,
    owner_scope: Option<&crate::OwnerScope>,
    read_owners: &[OwnerId],
    req: &FactsCitingObjectReadRequest,
    schemas: &[MemorySchemaSpec],
) -> Result<crate::verbs::query::FactCitationPage, ProtocolError> {
    ports
        .citation
        .facts_citing_object(
            owner_scope,
            read_owners,
            req.cited_object_id,
            schemas,
            req.after,
            req.limit,
        )
        .await
        .map_err(|err| storage_error("facts_citing_object", &err))
}

fn storage_error(context: &str, err: &StorageError) -> ProtocolError {
    super::errors::internal_storage_error(context, err)
}

#[cfg(test)]
#[path = "read_verbs_tests.rs"]
mod tests;
