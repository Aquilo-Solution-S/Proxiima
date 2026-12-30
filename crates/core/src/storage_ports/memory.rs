pub use super::proof::{OperatorWriteProof, OwnerWritePermit};

pub use crate::edge::PinTargetKind;

/// Which pin kinds an inbound pin page matches in storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundPinFilter {
    /// Every pin column admitted by an [`crate::EdgeScope`].
    Scope(crate::EdgeScope),
    /// Only columns of one exact edge kind.
    Only(EdgeKind),
}

impl InboundPinFilter {
    /// Convert an optional exact-kind filter into an inbound filter.
    #[must_use]
    pub const fn from_option(kind: Option<EdgeKind>) -> Self {
        match kind {
            None => Self::Scope(crate::EdgeScope::All),
            Some(kind) => Self::Only(kind),
        }
    }

    /// Whether a pin column of `kind` matches this filter.
    #[must_use]
    pub fn matches(self, kind: EdgeKind) -> bool {
        match self {
            Self::Scope(scope) => scope.includes(kind),
            Self::Only(wanted) => wanted == kind,
        }
    }
}

/// Newest-first inbound pin page over the requested edge kind filter and pin target type.
#[derive(Debug, Clone, Copy)]
pub struct InboundPinQuery<'a> {
    pub targets: &'a [MemoryId],
    pub kind: InboundPinFilter,
    /// Restrict the pin carriers to this owner within the readable owners.
    pub owner: Option<OwnerId>,
    /// Restrict the pin carriers to this Memory kind before applying the limit.
    pub memory_kind: Option<crate::MemoryKind>,
    pub supersession: SupersessionStatus,
    pub after: Option<MemoryId>,
    pub limit: u32,
    /// Whether `targets` name Goals rather than Memories. Reference pins now
    /// live in two columns, so the backend searches exactly the one this
    /// target kind can appear in instead of scanning a mixed array.
    pub target_kind: PinTargetKind,
}

use crate::edge::{EdgeKind, PinNode};
use crate::read_models::{
    ForgottenPage, ForgottenPosition, GroundingSchemaSpec, MemoryCounts, MemorySchemaSpec,
    MemorySnapshot, PageLimit, Restorable, RetractedGroundsPage, RetractedGroundsRequest,
    RetractedGroundsSummary,
};
use crate::storage::{
    AuthorDerivedOutcome, AuthorDerivedRequest, MemoryGraphIdentity, MemoryGraphPayloadRow,
    StorageError,
};
use crate::verbs::query::SupersessionStatus;
use crate::{GoalId, MemoryId, OwnerId, OwnerScope};

/// Node writes that also assert index rows.
///
/// There is deliberately no edge-append method. An edge is never a
/// free-standing act (docs/concepts.md): every index row
/// this port writes is a consequence of the node write carrying it, in
/// that write's own transaction, and the row's kind follows the
/// declaration it came from — `origins` produce
/// [`crate::EdgeKind::Origin`] rows, `references`
/// [`crate::EdgeKind::Reference`] rows. Storage never reads a kind off
/// the request because none is transmitted.
#[async_trait::async_trait]
pub trait MemoryAuthoringPort: Send + Sync {
    /// Append one already-authorized derived memory together with the
    /// source-owned origins/refs in one transaction. Revisions append to
    /// the prior row's series; neither row stores a supersession pointer.
    /// Public callers cannot forge `OperatorWriteProof`; use
    /// `Engine::derive_memory`.
    async fn author_derived(
        &self,
        req: &AuthorDerivedRequest<'_>,
        permit: &OwnerWritePermit,
        proof: OperatorWriteProof,
    ) -> Result<AuthorDerivedOutcome, StorageError>;

    /// Forget one memory `t`: mark its row `forgotten_at`, so owner reads stop
    /// seeing it, and delete what search and embedding rebuild. The payload
    /// stays in place for a restore; no object store is involved.
    async fn forget_memory(
        &self,
        permit: &OwnerWritePermit,
        memory_id: MemoryId,
    ) -> Result<(), StorageError>;

    /// Bring one forgotten memory `t` back: clear its `forgotten_at`,
    /// rebuild what forget deleted (search projection in the memory's own
    /// lexical language, embedding jobs for `embedding_spaces`) and move the
    /// series head back. Restoring a live memory with a restorable schema is
    /// a no-op success. An absent, foreign or unwritable-kind `t` is `NotFound`.
    /// Answers whether the memory was forgotten, as the restore read it under
    /// its row lock: true when it came back, false when it was live.
    ///
    /// `embedding_spaces` are the spaces the permit Owner's route names now,
    /// not the ones the memory had vectors in before the forget.
    ///
    /// Defaults to refusing, so a backend written before restore keeps
    /// compiling and says so instead of pretending.
    async fn restore_memory(
        &self,
        _permit: &OwnerWritePermit,
        _memory_id: MemoryId,
        _embedding_spaces: &crate::WriteSpaces,
    ) -> Result<bool, StorageError> {
        Err(StorageError::Internal(
            "storage backend does not implement memory restore".into(),
        ))
    }
}

#[async_trait::async_trait]
pub trait MemoryReadPort: Send + Sync {
    /// The persisted number this backend uses when minting memory UUIDs.
    fn store_number(&self) -> u16;

    /// Readable-source declarations touching `star`, in ascending
    /// (source UUID, target UUID, field) order. Includes inbound and outbound
    /// Goal and Memory pins; an inbound pin counts only from its source's
    /// head. Targets are raw internal selectors, not an authorization to
    /// disclose them. `offset` and `limit` page this star.
    async fn surrounding_pins(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        star: crate::verbs::query::PinStar,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<crate::verbs::query::SurroundingPin>, StorageError>;

    /// The child series of one Goal series and the head of each series bound
    /// to it, as the session's row policy shows them. The caller admits them
    /// through the ordinary reads before any leaves the engine.
    async fn goal_link_rows(
        &self,
        owner_scope: Option<&OwnerScope>,
        goal: uuid::Uuid,
    ) -> Result<crate::verbs::query::GoalLinkRows, StorageError>;

    /// What each of `goals` said before its words were changed, as the session's
    /// row policy shows it. One whose words never changed is absent.
    async fn earlier_goal_words(
        &self,
        owner_scope: Option<&OwnerScope>,
        goals: &[crate::GoalId],
    ) -> Result<Vec<crate::verbs::query::EarlierGoalWords>, StorageError>;

    async fn load_fact_text(
        &self,
        owner_scope: Option<&OwnerScope>,
        owner: &OwnerId,
        memory_id: crate::MemoryId,
    ) -> Result<Option<String>, StorageError>;

    async fn load_memory_graph_payloads(
        &self,
        owner_scope: Option<&OwnerScope>,
        identities: &[MemoryGraphIdentity],
        schemas: &[MemorySchemaSpec],
        include_body: bool,
        next_of: &[MemoryId],
    ) -> Result<Vec<MemoryGraphPayloadRow>, StorageError>;

    /// Owner-scoped PK load of pin carriers (`t`, kind, `origins`, `refs`).
    /// Missing and unreadable ids are absent.
    /// Owner-scoped persisted one-liners. Missing/unreadable ids are absent.
    async fn load_sketches(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[MemoryId],
    ) -> Result<Vec<crate::read_models::MemorySketch>, StorageError>;

    async fn load_pin_nodes(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[MemoryId],
    ) -> Result<Vec<PinNode>, StorageError>;

    /// Resolve the subset of candidate reference ids that are readable Goal
    /// rows for this owner set. Non-returned ids remain unresolved UUIDs, so
    /// callers can redact them without probing one target at a time.
    async fn load_visible_goal_ids(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        goal_ids: &[GoalId],
    ) -> Result<Vec<GoalId>, StorageError>;

    /// Owner-scoped page of rows with matching pins to any of `query.targets`.
    /// Apply owner and Memory kind filters before the limit. Newest `t` first; `after` is exclusive.
    /// `limit == 0` is a constraint violation.
    async fn load_inbound_pin_nodes(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        query: InboundPinQuery<'_>,
    ) -> Result<Vec<PinNode>, StorageError>;

    async fn query_memories(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        req: &crate::verbs::query::QueryRequest,
        schemas: &[MemorySchemaSpec],
    ) -> Result<crate::verbs::query::QueryResponse, StorageError>;

    /// Latest readable stateful Fact versions, filtered by the resolved
    /// natural-key prefix and readable owners before pagination. Visible
    /// Goal publications and spiice tombstones can be heads. Forgotten
    /// admissions are absent.
    ///
    /// The descriptor is constructible only through the frozen contract
    /// resolver in core. Backends must retain their ordinary owner RLS.
    async fn sidecar_heads_by_key(
        &self,
        _owner_scope: Option<&OwnerScope>,
        _read_owners: &[OwnerId],
        _query: &crate::verbs::query::ResolvedSidecarHeads<'_>,
    ) -> Result<crate::verbs::query::SidecarHeadsPage, StorageError> {
        Err(StorageError::Internal(
            "storage backend does not implement sidecar head listings".into(),
        ))
    }

    /// Count the current memories `read_owners` holds, by kind: one per
    /// series head (`memory_head`) for the three memory kinds and one per
    /// Goal (`goal_head`) in any state. A stateful series counts once
    /// however many versions it has; a forgotten memory has left the heads
    /// and is not counted. `read_owners` and the backend's per-kind read
    /// scope narrow the count exactly as they narrow `query_memories`.
    ///
    /// A stored kind the backend cannot parse is an error, never a skipped
    /// or defaulted row.
    async fn count_memories(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
    ) -> Result<MemoryCounts, StorageError>;

    async fn search_memories(
        &self,
        owner_scope: Option<&OwnerScope>,
        req: &crate::verbs::query::MemorySearchRequest,
        projections: &[crate::verbs::schema::MemorySearchProjection],
    ) -> Result<crate::verbs::query::MemorySearchPage, StorageError>;

    async fn walk_memory_lineage(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        req: &crate::verbs::query::MemoryLineageRequest,
    ) -> Result<crate::verbs::query::MemoryLineageResponse, StorageError>;

    /// The other-store edges recorded for `memory_ids` that `read_owners`
    /// hold: `(memory, other-store memory, kind)`, kind `Origin` or
    /// `Reference` (#480). The same rows a lineage page reports, for the
    /// ancestor walk `core_think` and lineage share.
    async fn external_edges(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[crate::MemoryId],
    ) -> Result<Vec<(crate::MemoryId, uuid::Uuid, crate::EdgeKind)>, StorageError>;

    /// The lineage nodes (kind, schema, snippet) of the `memory_ids`
    /// `read_owners` hold, as a lineage page renders them; `distance` is 0
    /// and set by the caller. An id the caller cannot read is absent.
    async fn lineage_nodes(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[crate::MemoryId],
    ) -> Result<Vec<crate::verbs::query::MemoryLineageNode>, StorageError>;

    /// What `read_owners` may know of the `memory_ids` it cannot read live:
    /// the forgotten rows its owner and kind permits would reach, and the
    /// erased ids a memory it can read still pins. Any other id is absent
    /// from both, so a pin to it stays redacted.
    async fn unread_targets(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[crate::MemoryId],
    ) -> Result<crate::verbs::query::UnreadTargets, StorageError>;

    /// Page live head Abstractions and Perspectives whose direct grounds
    /// include at least one readable forgotten or witnessed erased Memory,
    /// newest first.
    ///
    /// `read_owners` is the caller's full authorized read set (so cross-space
    /// forgotten origins in readable spaces are detected); `req.target_owner`
    /// optionally narrows which space's derived heads are listed.
    async fn list_retracted_grounds(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        req: &RetractedGroundsRequest,
        grounding: &[GroundingSchemaSpec],
        schemas: &[MemorySchemaSpec],
    ) -> Result<RetractedGroundsPage, StorageError>;

    /// The entries of `restorable` that are forgotten, last forgotten first, from
    /// `after` on, each with the title its schema displays. What
    /// [`MemoryAuthoringPort::restore_memory`] refuses is not named: a Fact that
    /// tells of a change of a forgotten Goal, and one of a retired schema.
    async fn forgotten(
        &self,
        owner_scope: Option<&OwnerScope>,
        restorable: &Restorable,
        limit: PageLimit,
        after: Option<ForgottenPosition>,
        schemas: &[MemorySchemaSpec],
    ) -> Result<ForgottenPage, StorageError>;

    /// Inspect direct-ground retraction for the given live derived `memory_ids`.
    ///
    /// Returns entries only for readable derived memories that have at least one
    /// readable forgotten or witnessed erased direct ground, backed by the same
    /// grounding inspection rules as [`Self::list_retracted_grounds`].
    async fn retracted_grounds_for(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[crate::MemoryId],
        grounding: &[GroundingSchemaSpec],
        schemas: &[MemorySchemaSpec],
    ) -> Result<std::collections::HashMap<crate::MemoryId, RetractedGroundsSummary>, StorageError>;

    /// Current owned series handle whose sidecar matches `columns`.
    /// Owner-only. A miss after an owner-to-owner transfer is expected.
    async fn owned_series_handle(
        &self,
        owner_scope: Option<&OwnerScope>,
        owner: OwnerId,
        schema_id: &crate::SchemaId,
        sidecar_table: &str,
        columns: &[(&str, crate::verbs::query::SidecarAtom)],
    ) -> Result<Option<uuid::Uuid>, StorageError>;

    /// The live turns `writer` recorded in the conversation `wanted` names,
    /// in `owner`'s space, in the order said. The turns `writer` recorded in that
    /// conversation that another of `read_owners` holds count for what comes
    /// next and for `may_be_a_piece`, and are never returned. What somebody
    /// else recorded there counts for nothing.
    ///
    /// Defaults to refusing, so a backend written before decisions keeps
    /// compiling and says so instead of pretending.
    async fn conversation_turns(
        &self,
        _owner_scope: Option<&OwnerScope>,
        _owner: &OwnerId,
        _read_owners: &[OwnerId],
        _writer: uuid::Uuid,
        _wanted: crate::verbs::decision::TurnsWanted<'_>,
    ) -> Result<Vec<crate::verbs::decision::StoredTurn>, StorageError> {
        Err(StorageError::Internal(
            "storage backend does not implement conversation turns".into(),
        ))
    }

    /// What stands around the readable memory `memory_id`: the version before
    /// it, and for a decision its sentences as `read_owners` may read them.
    /// A sentence nobody of `read_owners` may read is a row without words.
    async fn why_rows(
        &self,
        _owner_scope: Option<&OwnerScope>,
        _read_owners: &[OwnerId],
        _memory_id: MemoryId,
    ) -> Result<crate::verbs::decision::WhyRows, StorageError> {
        Err(StorageError::Internal(
            "storage backend does not implement the why read".into(),
        ))
    }

    /// The sentences of those of `memory_ids` that are decisions, as
    /// [`Self::why_rows`] reads them for one.
    async fn decision_sentences(
        &self,
        _owner_scope: Option<&OwnerScope>,
        _read_owners: &[OwnerId],
        _memory_ids: &[MemoryId],
    ) -> Result<
        std::collections::HashMap<MemoryId, Vec<crate::verbs::decision::SentenceRow>>,
        StorageError,
    > {
        Err(StorageError::Internal(
            "storage backend does not implement the sentences of decisions".into(),
        ))
    }
}

#[async_trait::async_trait]
pub trait MemoryInspectPort: Send + Sync {
    async fn load_memory_by_id(
        &self,
        owner_scope: Option<&OwnerScope>,
        memory_id: crate::MemoryId,
        schemas: &[MemorySchemaSpec],
    ) -> Result<Option<MemorySnapshot>, StorageError>;

    /// Batch counterpart of [`Self::load_memory_by_id`], visibility-scoped:
    /// returns snapshots for the subset of `memory_ids` readable by
    /// `read_owners`. Unknown, invisible, and tombstoned ids are simply
    /// absent from the result; order is unspecified.
    async fn load_memories_by_ids(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[crate::MemoryId],
        schemas: &[MemorySchemaSpec],
    ) -> Result<Vec<MemorySnapshot>, StorageError>;

    /// The newest version of the series `memory_id` belongs to, when
    /// `memory_id` is readable by `read_owners`. `None` when it is unknown,
    /// invisible or tombstoned, exactly as for [`Self::load_memories_by_ids`].
    async fn load_series_head(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        memory_id: crate::MemoryId,
    ) -> Result<Option<crate::MemoryId>, StorageError>;

    /// The readable heads keyed by the requested version, which must itself
    /// be readable (`Causa.selectsReadableMemory`). Distinct versions may
    /// select the same head. Backends can resolve the batch in one snapshot.
    async fn load_memory_heads_by_ids(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[MemoryId],
        schemas: &[MemorySchemaSpec],
    ) -> Result<std::collections::HashMap<MemoryId, MemorySnapshot>, StorageError> {
        let mut found = std::collections::HashMap::new();
        for &id in memory_ids {
            let Some(head) = self.load_series_head(owner_scope, read_owners, id).await? else {
                continue;
            };
            if let Some(row) = self
                .load_memories_by_ids(owner_scope, read_owners, &[head], schemas)
                .await?
                .pop()
            {
                found.insert(id, row);
            }
        }
        Ok(found)
    }
}

#[async_trait::async_trait]
pub trait CitationPort: Send + Sync {
    /// One page of citing Facts, newest first
    /// (`created_at DESC, memory_id DESC`), starting strictly after
    /// `after` when given. The page computes its own `has_more` and
    /// `next_cursor` by over-fetching one row past `limit`.
    async fn facts_citing_object(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        cited_object_id: uuid::Uuid,
        schemas: &[MemorySchemaSpec],
        after: Option<crate::verbs::query::FactCitationCursor>,
        limit: u32,
    ) -> Result<crate::verbs::query::FactCitationPage, StorageError>;

    /// The citation of each of `fact_memory_ids` that is a Fact citing an
    /// object, keyed by that Fact. An id that is not a readable citing Fact
    /// has no entry.
    async fn citations_of_facts(
        &self,
        owner_scope: Option<&OwnerScope>,
        read_owners: &[OwnerId],
        fact_memory_ids: &[crate::MemoryId],
    ) -> Result<crate::verbs::query::FactCitations, StorageError>;
}
