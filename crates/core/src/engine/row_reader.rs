//! The reads one call makes under one resolved read set.

use super::Engine;
use super::errors::internal_storage_error as storage_error;
use super::query::{query_authorized, walk_memory_lineage_authorized, why_rows_authorized};
use super::read_verbs::{
    GetMemoriesReadRequest, GetMemoriesReadResponse, GetMemoryReadRequest, GetMemoryReadResponse,
    SearchReadError, SearchReadResponse, found_payloads, get_memory_authorized, search_page,
    spaces_read, validate_search_request,
};
use crate::authz::AuthzContext;
use crate::embedding::{AskedVector, NearestPassage};
use crate::error::ProtocolError;
use crate::read_models::{MemorySketch, RetractedGroundsSummary};
use crate::storage::{MemoryGraphIdentity, MemoryGraphPayloadRow};
use crate::storage_ports::{TurnAmongLines, TurnsApart};
use crate::verbs::query::{
    EarlierGoalWords, FactCitations, GoalLink, GoalLinks, MemoryLineageNode, MemoryLineageRequest,
    MemoryLineageResponse, MemorySearchRequest, MemorySearchScope, QueryRequest, QueryResponse,
    SupersessionStatus, UnreadTargets,
};
use crate::{GoalHandle, GoalId, MemoryId, MemoryKind, OwnerId, SeriesHandle};
use std::collections::HashMap;

/// The rows one context reads, for the length of one call.
///
/// The owners are looked up and put to the host's read vetoes once. They only
/// narrow each scan: every read runs under the context's own scope, which the
/// database holds against each row, so a Goal grant that ended since shows
/// nothing.
#[derive(Debug, Clone)]
pub(crate) struct RowReader<'a> {
    engine: &'a Engine,
    authz: &'a AuthzContext,
    owners: Vec<OwnerId>,
}

impl Engine {
    /// The reader of `authz`'s rows.
    ///
    /// # Errors
    ///
    /// `Forbidden` when the context reads no owner; `Internal` on storage.
    pub(crate) async fn row_reader<'a>(
        &'a self,
        authz: &'a AuthzContext,
    ) -> Result<RowReader<'a>, ProtocolError> {
        Ok(RowReader {
            engine: self,
            authz,
            owners: self.authorize_row_read(authz).await?,
        })
    }
}

/// The Goal series `named` names, given the series of the versions the caller
/// reads ([`RowReader::goal_series`]). A caller may hold a Goal's own UUID or
/// that of any version: a version names its series, and anything else is taken
/// as a series, for the read or command that uses it to admit. Version ids and
/// series handles are distinct UUIDs, so no version selects another Goal.
pub(crate) fn series_named(read: &HashMap<GoalId, GoalHandle>, named: GoalId) -> GoalHandle {
    read.get(&named)
        .copied()
        .unwrap_or_else(|| GoalHandle::new(named.into_inner()))
}

/// The Goals of `versions`, each at that version, without their payloads.
pub(crate) fn goal_versions(versions: Vec<GoalId>) -> QueryRequest {
    let mut req = QueryRequest::readable();
    req.entity_kind = Some(crate::EntityKind::Goal);
    req.limit = u32::try_from(versions.len()).unwrap_or(u32::MAX);
    req.goal_ids = versions;
    req.include_payloads = false;
    req
}

impl RowReader<'_> {
    /// The series of each of `versions` this reader reads.
    ///
    /// # Errors
    /// Returns authorization or storage failures.
    pub(crate) async fn goal_series(
        &self,
        versions: &[GoalId],
    ) -> Result<HashMap<GoalId, GoalHandle>, ProtocolError> {
        let read = self.goals(&goal_versions(versions.to_vec())).await?;
        Ok(read
            .goals
            .into_iter()
            .map(|row| (row.id, GoalHandle::new(row.handle)))
            .collect())
    }

    /// The series of the memory version `version`: `None` when this reader reads
    /// no such version.
    ///
    /// # Errors
    /// Returns authorization or storage failures.
    pub(crate) async fn memory_series(
        &self,
        version: MemoryId,
    ) -> Result<Option<SeriesHandle>, ProtocolError> {
        let mut req = QueryRequest::readable();
        req.supersession = SupersessionStatus::IncludeSuperseded;
        req.limit = 1;
        req.memory_ids = vec![version];
        req.include_payloads = false;
        let read = self.query(&req).await?;
        Ok(read
            .memories
            .first()
            .map(|row| SeriesHandle::new(row.handle)))
    }

    /// The Goals of `req`, as [`Self::query`] reads them, but without looking
    /// up whether the caller may close each: that is no part of a Goal's name,
    /// state or text.
    ///
    /// # Errors
    /// Returns authorization or storage failures.
    pub(crate) async fn goals(&self, req: &QueryRequest) -> Result<QueryResponse, ProtocolError> {
        query_authorized(
            &self.engine.storage.query,
            self.authz.owner_scope(),
            &self.engine.memory_schema_specs(),
            &self.owners,
            req,
        )
        .await
    }

    /// What each of `goals` said before its words were changed. The caller has
    /// already read the Goals themselves.
    ///
    /// # Errors
    /// Returns storage failures.
    pub(crate) async fn earlier_goal_words(
        &self,
        goals: &[crate::GoalId],
    ) -> Result<HashMap<crate::GoalId, EarlierGoalWords>, ProtocolError> {
        if goals.is_empty() {
            return Ok(HashMap::new());
        }
        let port = &self.engine.storage.query.memory_read;
        let words = port
            .earlier_goal_words(self.authz.owner_scope(), goals)
            .await
            .map_err(|error| storage_error("earlier_goal_words", &error))?;
        Ok(words.into_iter().map(|words| (words.goal, words)).collect())
    }

    /// The passage of each of `shown` nearest to the question `asked`, by the id
    /// of its version, where one is known.
    ///
    /// # Errors
    /// Returns storage failures.
    pub(crate) async fn nearest_passages(
        &self,
        shown: &[(OwnerId, crate::EmbeddableEntityRef)],
        asked: &[AskedVector],
    ) -> Result<HashMap<uuid::Uuid, NearestPassage>, ProtocolError> {
        if shown.is_empty() || asked.is_empty() {
            return Ok(HashMap::new());
        }
        let port = &self.engine.storage.ingest.embedding_text;
        let passages = port
            .nearest_passages(self.authz.owner_scope(), shown, asked)
            .await
            .map_err(|error| storage_error("nearest_passages", &error))?;
        let passages = passages.into_iter();
        Ok(passages.map(|one| (one.entity_id, one)).collect())
    }

    /// How far apart every two of `turns` are in meaning
    /// ([`EmbeddingTextPort::turns_apart`](crate::storage_ports::EmbeddingTextPort::turns_apart)).
    ///
    /// # Errors
    /// Returns storage failures.
    pub(crate) async fn turns_apart(
        &self,
        turns: &[TurnAmongLines],
        asked: &[AskedVector],
    ) -> Result<Vec<Vec<TurnsApart>>, ProtocolError> {
        if turns.len() < 2 || asked.is_empty() {
            return Ok(Vec::new());
        }
        let port = &self.engine.storage.ingest.embedding_text;
        port.turns_apart(self.authz.owner_scope(), turns, asked)
            .await
            .map_err(|error| storage_error("turns_apart", &error))
    }

    /// What a query found, read again without the bodies: each memory of `found` that
    /// the caller still reads, a turn with the lines around it.
    ///
    /// # Errors
    /// Returns storage failures.
    pub(crate) async fn found_again(
        &self,
        found: &[MemoryGraphIdentity],
    ) -> Result<Vec<MemoryGraphPayloadRow>, ProtocolError> {
        found_payloads(
            &self.engine.storage.read_verb,
            &self.engine.memory_schema_specs(),
            self.authz.owner_scope(),
            &spaces_read(self.authz, &self.owners),
            found,
            (true, false),
        )
        .await
    }

    /// Read declared pins both ways around one star under the ordinary
    /// row-read authority. Targets remain unadmitted internal selectors.
    ///
    /// # Errors
    /// Returns authorization or storage failures. The catalog read supplies
    /// its already-resolved page limit.
    pub(crate) async fn surrounding_pins(
        &self,
        star: crate::verbs::query::PinStar,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<crate::verbs::query::SurroundingPin>, ProtocolError> {
        if self.owners.is_empty() {
            return Ok(Vec::new());
        }
        self.engine
            .storage
            .query
            .memory_read
            .surrounding_pins(self.authz.owner_scope(), &self.owners, star, offset, limit)
            .await
            .map_err(|error| storage_error("surrounding_pins", &error))
    }

    /// Read the children, bound work and dependents of one Goal series.
    /// Storage names the candidate series; each is kept only if the caller's
    /// ordinary Goal or memory read returns it, with the head that read
    /// returned, so a forgotten, erased or unreadable series is absent.
    /// The caller has already read the Goal itself.
    ///
    /// # Errors
    /// Returns authorization or storage failures.
    pub(crate) async fn goal_links(&self, goal: uuid::Uuid) -> Result<GoalLinks, ProtocolError> {
        let rows = self
            .engine
            .storage
            .query
            .memory_read
            .goal_link_rows(self.authz.owner_scope(), goal)
            .await
            .map_err(|error| storage_error("goal_link_rows", &error))?;
        // Each link holds at the head the read returns: a head written after
        // storage named its series may no longer name this Goal. A series
        // the caller cannot read is not named (`Proxiima.Goals.relationShown`).
        let named = crate::GoalHandle::new(goal);
        let mut links = GoalLinks::default();
        let mut handles = [
            rows.children.as_slice(),
            rows.dependents.as_slice(),
            rows.follow_ups.as_slice(),
        ]
        .concat();
        handles.sort_unstable();
        handles.dedup();
        if !handles.is_empty() {
            let mut req = QueryRequest::readable();
            req.entity_kind = Some(crate::EntityKind::Goal);
            req.limit = u32::try_from(handles.len()).unwrap_or(u32::MAX);
            req.goal_handles = handles;
            req.include_payloads = false;
            for row in self.query(&req).await?.goals {
                let link = GoalLink {
                    kind: crate::EntityKind::Goal,
                    handle: row.handle,
                    head: row.id.into_inner(),
                };
                if rows.children.contains(&row.handle) && row.parent_handle == Some(goal) {
                    links.children.push(link);
                }
                if rows.dependents.contains(&row.handle) && row.prerequisites.contains(&named) {
                    links.dependents.push(link);
                }
                if rows.follow_ups.contains(&row.handle) && row.follows == Some(named) {
                    links.follow_ups.push(link);
                }
            }
        }
        if !rows.work.is_empty() {
            let mut req = QueryRequest::readable();
            req.limit = u32::try_from(rows.work.len()).unwrap_or(u32::MAX);
            req.memory_handles = rows.work;
            req.include_payloads = false;
            links.work = self
                .query(&req)
                .await?
                .memories
                .into_iter()
                .map(|row| GoalLink {
                    kind: row.kind,
                    handle: row.handle,
                    head: row.id.into_inner(),
                })
                .collect();
        }
        for group in [
            &mut links.children,
            &mut links.dependents,
            &mut links.follow_ups,
            &mut links.work,
        ] {
            group.sort_unstable_by_key(|link| (link.handle, link.head));
        }
        links.work.dedup();
        Ok(links)
    }

    /// [`Engine::query`].
    pub(crate) async fn query(&self, req: &QueryRequest) -> Result<QueryResponse, ProtocolError> {
        let schemas = self.engine.memory_schema_specs();
        let mut response = query_authorized(
            &self.engine.storage.query,
            self.authz.owner_scope(),
            &schemas,
            &self.owners,
            req,
        )
        .await?;
        self.engine
            .decide_goal_completion(self.authz, &mut response.goals)
            .await?;
        Ok(response)
    }

    /// This reader, for the rows of `owner` alone. The context's scope stays
    /// whole, its Goal audience included, so the rows of `owner` that a Goal
    /// shows remain.
    ///
    /// # Errors
    ///
    /// `Forbidden` when the context reads nothing of `owner`, or a host's veto
    /// withholds it: no rows would say that the owner has none.
    pub(crate) fn of_owner(self, owner: OwnerId) -> Result<Self, ProtocolError> {
        if !self.owners.contains(&owner) {
            return Err(ProtocolError::forbidden("requires a read on this owner"));
        }
        Ok(Self {
            owners: vec![owner],
            ..self
        })
    }

    /// [`Engine::memory_counts`] over this reader's rows.
    pub(crate) async fn memory_counts(
        &self,
    ) -> Result<crate::read_models::MemoryCounts, ProtocolError> {
        if self.owners.is_empty() {
            return Ok(crate::read_models::MemoryCounts::default());
        }
        self.engine
            .storage
            .read_verb
            .memory_read
            .count_memories(self.authz.owner_scope(), &self.owners)
            .await
            .map_err(|err| storage_error("count_memories", &err))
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
        memory_ids: &[MemoryId],
    ) -> Result<Vec<(MemoryId, uuid::Uuid, crate::EdgeKind)>, ProtocolError> {
        if self.owners.is_empty() || memory_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.engine
            .storage
            .query
            .memory_read
            .external_edges(self.authz.owner_scope(), &self.owners, memory_ids)
            .await
            .map_err(|e| ProtocolError::internal(e.to_string()))
    }

    /// [`Engine::walk_memory_lineage`].
    pub(crate) async fn walk_memory_lineage(
        &self,
        req: &MemoryLineageRequest,
    ) -> Result<MemoryLineageResponse, ProtocolError> {
        walk_memory_lineage_authorized(
            &self.engine.storage.query,
            self.authz.owner_scope(),
            &self.owners,
            req,
        )
        .await
    }

    /// [`Engine::why_rows`]. An owner this reads through a Goal alone opens
    /// the memory, not its space (`Proxiima.Decisions.Reader`).
    pub(crate) async fn why_rows(
        &self,
        memory_id: MemoryId,
    ) -> Result<crate::verbs::decision::WhyRows, ProtocolError> {
        why_rows_authorized(
            &self.engine.storage.query,
            self.authz.owner_scope(),
            &self.held_spaces(),
            memory_id,
        )
        .await
    }

    /// The sentences of those of `memory_ids` that are decisions, as
    /// [`Self::why_rows`] reads them for one.
    pub(crate) async fn decision_sentences(
        &self,
        memory_ids: &[MemoryId],
    ) -> Result<HashMap<MemoryId, Vec<crate::verbs::decision::SentenceRow>>, ProtocolError> {
        if memory_ids.is_empty() {
            return Ok(HashMap::new());
        }
        self.engine
            .storage
            .query
            .memory_read
            .decision_sentences(self.authz.owner_scope(), &self.held_spaces(), memory_ids)
            .await
            .map_err(|err| super::errors::internal_storage_error("decision_sentences", &err))
    }

    /// The spaces the caller reads, without those of which a Goal opens single
    /// memories.
    fn held_spaces(&self) -> Vec<OwnerId> {
        let held = self.authz.readable_owners(MemoryKind::Fact);
        let owners = self.owners.iter().copied();
        owners.filter(|owner| held.contains(owner)).collect()
    }

    /// [`Engine::lineage_nodes`].
    pub(crate) async fn lineage_nodes(
        &self,
        memory_ids: &[MemoryId],
    ) -> Result<Vec<MemoryLineageNode>, ProtocolError> {
        if self.owners.is_empty() || memory_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.engine
            .storage
            .query
            .memory_read
            .lineage_nodes(self.authz.owner_scope(), &self.owners, memory_ids)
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
        memory_ids: &[MemoryId],
    ) -> Result<UnreadTargets, ProtocolError> {
        if self.owners.is_empty() || memory_ids.is_empty() {
            return Ok(UnreadTargets::default());
        }
        self.engine
            .storage
            .query
            .memory_read
            .unread_targets(self.authz.owner_scope(), &self.owners, memory_ids)
            .await
            .map_err(|e| ProtocolError::internal(e.to_string()))
    }

    /// [`Engine::get_memory`].
    pub(crate) async fn get_memory(
        &self,
        req: &GetMemoryReadRequest,
    ) -> Result<GetMemoryReadResponse, ProtocolError> {
        // Home, visibility, and the row are one owner-scoped inspect.
        // Absent and invisible are both "not returned".
        let schemas = self.engine.memory_schema_specs();
        get_memory_authorized(
            &self.engine.storage.read_verb,
            self.authz.owner_scope(),
            &self.owners,
            &schemas,
            req,
        )
        .await
    }

    /// [`Engine::get_memories`].
    pub(crate) async fn get_memories(
        &self,
        req: &GetMemoriesReadRequest,
    ) -> Result<GetMemoriesReadResponse, ProtocolError> {
        if self.owners.is_empty() {
            return Ok(GetMemoriesReadResponse {
                memories: Vec::new(),
            });
        }
        let schemas = self.engine.memory_schema_specs();
        let memories = self
            .engine
            .storage
            .read_verb
            .memory_inspect
            .load_memories_by_ids(
                self.authz.owner_scope(),
                &self.owners,
                &req.memory_ids,
                &schemas,
            )
            .await
            .map_err(|err| storage_error("load_memories_by_ids", &err))?;
        Ok(GetMemoriesReadResponse { memories })
    }

    /// Readable heads keyed by the readable version that named each series.
    pub(crate) async fn get_memory_heads(
        &self,
        memory_ids: &[MemoryId],
    ) -> Result<HashMap<MemoryId, crate::read_models::MemorySnapshot>, ProtocolError> {
        if self.owners.is_empty() || memory_ids.is_empty() {
            return Ok(HashMap::new());
        }
        self.engine
            .storage
            .read_verb
            .memory_inspect
            .load_memory_heads_by_ids(
                self.authz.owner_scope(),
                &self.owners,
                memory_ids,
                &self.engine.memory_schema_specs(),
            )
            .await
            .map_err(|err| storage_error("load_memory_heads_by_ids", &err))
    }

    /// The owners whose rows this reader reads.
    pub(crate) fn owners(&self) -> &[OwnerId] {
        &self.owners
    }

    /// `search` asked of the Goals of those `owners` whose rows this reader
    /// reads, by the search of the memories.
    pub(crate) async fn search_goals(
        &self,
        search: &MemorySearchRequest,
        owners: &[OwnerId],
    ) -> Result<SearchReadResponse, SearchReadError> {
        validate_search_request(search)?;
        let search = MemorySearchRequest {
            kind: Some(crate::EntityKind::Goal),
            // A Goal shared with the caller counts with its owner.
            scope: MemorySearchScope::Readable,
            read_owners: owners
                .iter()
                .filter(|owner| self.owners.contains(owner))
                .copied()
                .collect(),
            ..search.clone()
        };
        let page = search_page(
            &self.engine.storage.read_verb,
            self.engine.registry.search_projections(),
            self.authz.owner_scope(),
            &search,
        )
        .await?;
        Ok(SearchReadResponse {
            memories: page.results,
            has_more: page.has_more,
            candidate_bound: page.candidate_bound,
            recency_resume_before: page.recency_resume_before,
            purge_epochs: page.purge_epochs,
            payloads: Vec::new(),
            neighbor_edges: Vec::new(),
            citations: FactCitations::new(),
        })
    }

    /// [`Engine::load_sketches`].
    pub(crate) async fn load_sketches(
        &self,
        memory_ids: &[MemoryId],
    ) -> Result<Vec<MemorySketch>, ProtocolError> {
        if self.owners.is_empty() || memory_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.engine
            .storage
            .read_verb
            .memory_read
            .load_sketches(self.authz.owner_scope(), &self.owners, memory_ids)
            .await
            .map_err(|err| storage_error("load_sketches", &err))
    }

    /// The Goals the caller reads among `ids`, whose memory read found nothing.
    /// It only explains that answer, so a failed lookup names none.
    pub(crate) async fn goals_among(&self, ids: &[MemoryId]) -> Vec<uuid::Uuid> {
        if self.owners.is_empty() || ids.is_empty() {
            return Vec::new();
        }
        let ids: Vec<crate::GoalId> = ids
            .iter()
            .map(|id| crate::GoalId::new(id.into_inner()))
            .collect();
        let goals = self
            .engine
            .storage
            .read_verb
            .memory_read
            .load_visible_goal_ids(self.authz.owner_scope(), &self.owners, &ids)
            .await;
        match goals {
            Ok(goals) => goals.into_iter().map(crate::GoalId::into_inner).collect(),
            Err(err) => {
                tracing::warn!(error = %err, "a memory read cannot tell whether an id is a Goal");
                Vec::new()
            }
        }
    }

    /// [`Engine::retracted_grounds_for`].
    pub(crate) async fn retracted_grounds_for(
        &self,
        memory_ids: &[MemoryId],
    ) -> Result<std::collections::HashMap<MemoryId, RetractedGroundsSummary>, ProtocolError> {
        if self.owners.is_empty() || memory_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let grounding = self.engine.grounding_schema_specs();
        let schemas = self.engine.memory_schema_specs();
        self.engine
            .storage
            .read_verb
            .memory_read
            .retracted_grounds_for(
                self.authz.owner_scope(),
                &self.owners,
                memory_ids,
                &grounding,
                &schemas,
            )
            .await
            .map_err(|err| storage_error("retracted_grounds_for", &err))
    }

    /// [`Engine::pin_nodes`].
    pub(crate) async fn pin_nodes(
        &self,
        memory_ids: &[MemoryId],
    ) -> Result<Vec<crate::PinNode>, ProtocolError> {
        if self.owners.is_empty() {
            return Ok(Vec::new());
        }
        self.engine
            .storage
            .read_verb
            .memory_read
            .load_pin_nodes(self.authz.owner_scope(), &self.owners, memory_ids)
            .await
            .map_err(|err| storage_error("load_pin_nodes", &err))
    }

    /// [`Engine::inbound_pin_nodes`].
    pub(crate) async fn inbound_pin_nodes(
        &self,
        query: crate::storage_ports::InboundPinQuery<'_>,
    ) -> Result<Vec<crate::PinNode>, ProtocolError> {
        if self.owners.is_empty() {
            return Ok(Vec::new());
        }
        self.engine
            .storage
            .read_verb
            .memory_read
            .load_inbound_pin_nodes(self.authz.owner_scope(), &self.owners, query)
            .await
            .map_err(|err| storage_error("load_inbound_pin_nodes", &err))
    }
}
