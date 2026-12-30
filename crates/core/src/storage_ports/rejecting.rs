use super::access::{OwnerAccessReadPort, OwnerMembershipAdminPort, OwnerTransferPort};
use super::cursors::SourceCursorPort;
use super::embeddings::{
    EmbeddingJobPort, EmbeddingMaintenancePort, EmbeddingTextPort, EmbeddingWrite,
    EmbeddingWriteOutcome, EmbeddingWritePort,
};
use super::fact::FactIngestPort;
use super::goals::{GoalReadPort, GoalWritePort};
use super::memory::{
    CitationPort, MemoryAuthoringPort, MemoryInspectPort, MemoryReadPort, OperatorWriteProof,
};
use super::owner_inverse::{OwnerDropProofPort, OwnerEraseAuthorityPort, OwnerInversePort};
use super::proof::{MembershipWritePermit, OperatorMaintenanceProof, OwnerWritePermit};
use super::retention::RetentionPort;
use super::write_session::{WriteSession, WriteSessionFactory};

use crate::access::AccessError;
use crate::goal_collaboration::{
    GoalAudienceGrantInput, GoalCollaborationPort, GoalCommandPermit, GoalEditPermit, GoalHandle,
    GoalPublicationInput, GoalWorkBindingInput,
};
use crate::owner_inverse::OwnerEraseTarget;
use crate::read_models::{ActiveGoalSummary, MemorySchemaSpec, MemorySnapshot};
use crate::storage::{AuthorDerivedOutcome, AuthorDerivedRequest, EmbeddingJobClaim, StorageError};

use crate::verbs::fact_ingest::{
    AuthorizedFactWrite, AuthorizedTurns, FactIngestOutcome, TurnConflict, TurnOutcome,
};
use crate::verbs::goal_write::{
    AchieveGoalAtomicRequest, CreateGoalAtomicRequest, DecomposeGoalAtomicRequest,
    DecomposeGoalOutcome, GoalReplayOutcome, GoalReplayRequest, GoalWriteOutcome,
    ModifyGoalAtomicRequest, TransitionGoalAtomicRequest,
};
use crate::{EntityId, GroupId, MembershipRow, MemoryId, OwnerId, Relation, SourceId, UserId};

#[derive(Debug)]
pub(super) struct RejectingStorage;

#[async_trait::async_trait]
impl GoalCollaborationPort for RejectingStorage {
    async fn controller_owner(
        &self,
        _: &crate::OwnerScope,
        _: GoalHandle,
    ) -> Result<Option<crate::OwnerId>, StorageError> {
        Ok(None)
    }
    async fn grant_access(
        &self,
        _: &GoalAudienceGrantInput,
        _: &GoalCommandPermit,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects Goal collaboration".into(),
        ))
    }
    async fn revoke_access(
        &self,
        _: GoalHandle,
        _: crate::OwnerId,
        _: &GoalCommandPermit,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects Goal collaboration".into(),
        ))
    }
    async fn publish(
        &self,
        _: &GoalPublicationInput,
        _: &GoalCommandPermit,
        _: &crate::storage_ports::OwnerWritePermit,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects Goal collaboration".into(),
        ))
    }
    async fn unpublish(
        &self,
        _: GoalHandle,
        _: crate::MemoryId,
        _: &GoalCommandPermit,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects Goal collaboration".into(),
        ))
    }
    async fn bind_work(
        &self,
        _: &GoalWorkBindingInput,
        _: &GoalCommandPermit,
        _: &crate::storage_ports::OwnerWritePermit,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects Goal collaboration".into(),
        ))
    }
    async fn unbind_work(
        &self,
        _: &GoalWorkBindingInput,
        _: &GoalCommandPermit,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects Goal collaboration".into(),
        ))
    }
}

#[async_trait::async_trait]
impl FactIngestPort for RejectingStorage {
    async fn ingest_authorized_fact_atomic(
        &self,
        _authorized: &AuthorizedFactWrite,
        _embedding_spaces: &crate::WriteSpaces,
    ) -> Result<FactIngestOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn ingest_authorized_fact(
        &self,
        _authorized: &AuthorizedFactWrite,
        _embedding_spaces: &crate::WriteSpaces,
    ) -> Result<FactIngestOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn ingest_turns(
        &self,
        _turns: &AuthorizedTurns,
        _embedding_spaces: &crate::WriteSpaces,
    ) -> Result<Result<Vec<TurnOutcome>, TurnConflict>, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }
}

#[async_trait::async_trait]
impl MemoryAuthoringPort for RejectingStorage {
    async fn author_derived(
        &self,
        _req: &AuthorDerivedRequest<'_>,
        _permit: &OwnerWritePermit,
        _proof: OperatorWriteProof,
    ) -> Result<AuthorDerivedOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn forget_memory(
        &self,
        _permit: &OwnerWritePermit,
        _memory_id: crate::MemoryId,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn restore_memory(
        &self,
        _permit: &OwnerWritePermit,
        _memory_id: crate::MemoryId,
        _embedding_spaces: &crate::WriteSpaces,
    ) -> Result<bool, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }
}

#[async_trait::async_trait]
impl MemoryReadPort for RejectingStorage {
    async fn surrounding_pins(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _owners: &[OwnerId],
        _star: crate::verbs::query::PinStar,
        _offset: u32,
        _limit: u32,
    ) -> Result<Vec<crate::verbs::query::SurroundingPin>, StorageError> {
        Ok(Vec::new())
    }

    async fn goal_link_rows(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _goal: uuid::Uuid,
    ) -> Result<crate::verbs::query::GoalLinkRows, StorageError> {
        Ok(crate::verbs::query::GoalLinkRows::default())
    }

    fn store_number(&self) -> u16 {
        0
    }

    async fn earlier_goal_words(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _goals: &[crate::GoalId],
    ) -> Result<Vec<crate::verbs::query::EarlierGoalWords>, StorageError> {
        Ok(Vec::new())
    }

    async fn load_fact_text(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _owner: &OwnerId,
        _memory_id: crate::MemoryId,
    ) -> Result<Option<String>, StorageError> {
        Ok(None)
    }

    async fn query_memories(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _req: &crate::verbs::query::QueryRequest,
        _schemas: &[MemorySchemaSpec],
    ) -> Result<crate::verbs::query::QueryResponse, StorageError> {
        Ok(crate::verbs::query::QueryResponse {
            memories: Vec::new(),
            goals: Vec::new(),
            edges: Vec::new(),
            next_cursor: None,
        })
    }

    async fn count_memories(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
    ) -> Result<crate::read_models::MemoryCounts, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects memory counts".into(),
        ))
    }

    async fn search_memories(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _req: &crate::verbs::query::MemorySearchRequest,
        _projections: &[crate::verbs::schema::MemorySearchProjection],
    ) -> Result<crate::verbs::query::MemorySearchPage, StorageError> {
        Ok(crate::verbs::query::MemorySearchPage {
            results: Vec::new(),
            has_more: false,
            candidate_bound: crate::storage_ports::CandidateBound::Complete,
            recency_resume_before: None,
            purge_epochs: Vec::new(),
        })
    }

    async fn walk_memory_lineage(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _req: &crate::verbs::query::MemoryLineageRequest,
    ) -> Result<crate::verbs::query::MemoryLineageResponse, StorageError> {
        Ok(crate::verbs::query::MemoryLineageResponse {
            nodes: Vec::new(),
            edges: Vec::new(),
            truncated: false,
            next_cursor: None,
        })
    }

    async fn external_edges(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _memory_ids: &[crate::MemoryId],
    ) -> Result<Vec<(crate::MemoryId, uuid::Uuid, crate::EdgeKind)>, StorageError> {
        Ok(Vec::new())
    }

    async fn lineage_nodes(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _memory_ids: &[crate::MemoryId],
    ) -> Result<Vec<crate::verbs::query::MemoryLineageNode>, StorageError> {
        Ok(Vec::new())
    }

    async fn unread_targets(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _memory_ids: &[crate::MemoryId],
    ) -> Result<crate::verbs::query::UnreadTargets, StorageError> {
        Ok(crate::verbs::query::UnreadTargets::default())
    }

    async fn list_retracted_grounds(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _req: &crate::read_models::RetractedGroundsRequest,
        _grounding: &[crate::read_models::GroundingSchemaSpec],
        _schemas: &[MemorySchemaSpec],
    ) -> Result<crate::read_models::RetractedGroundsPage, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects retracted grounds".into(),
        ))
    }

    async fn forgotten(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _restorable: &crate::read_models::Restorable,
        _limit: crate::read_models::PageLimit,
        _after: Option<crate::read_models::ForgottenPosition>,
        _schemas: &[crate::read_models::MemorySchemaSpec],
    ) -> Result<crate::read_models::ForgottenPage, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects forgotten entries".into(),
        ))
    }

    async fn retracted_grounds_for(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _memory_ids: &[crate::MemoryId],
        _grounding: &[crate::read_models::GroundingSchemaSpec],
        _schemas: &[MemorySchemaSpec],
    ) -> Result<
        std::collections::HashMap<crate::MemoryId, crate::read_models::RetractedGroundsSummary>,
        StorageError,
    > {
        Ok(std::collections::HashMap::new())
    }

    async fn load_memory_graph_payloads(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _identities: &[crate::MemoryGraphIdentity],
        _schemas: &[MemorySchemaSpec],
        _include_body: bool,
        _next_of: &[crate::MemoryId],
    ) -> Result<Vec<crate::MemoryGraphPayloadRow>, StorageError> {
        Ok(Vec::new())
    }

    async fn load_sketches(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _memory_ids: &[crate::MemoryId],
    ) -> Result<Vec<crate::read_models::MemorySketch>, StorageError> {
        Ok(Vec::new())
    }

    async fn load_pin_nodes(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _memory_ids: &[crate::MemoryId],
    ) -> Result<Vec<crate::PinNode>, StorageError> {
        Ok(Vec::new())
    }

    async fn load_visible_goal_ids(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _goal_ids: &[crate::GoalId],
    ) -> Result<Vec<crate::GoalId>, StorageError> {
        Err(StorageError::Internal("rejecting storage".into()))
    }

    async fn load_inbound_pin_nodes(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _query: crate::InboundPinQuery<'_>,
    ) -> Result<Vec<crate::PinNode>, StorageError> {
        Ok(Vec::new())
    }

    async fn owned_series_handle(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _owner: crate::OwnerId,
        _schema_id: &crate::SchemaId,
        _sidecar_table: &str,
        _columns: &[(&str, crate::verbs::query::SidecarAtom)],
    ) -> Result<Option<uuid::Uuid>, StorageError> {
        Ok(None)
    }
}

#[async_trait::async_trait]
impl MemoryInspectPort for RejectingStorage {
    async fn load_memory_by_id(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _memory_id: crate::MemoryId,
        _schemas: &[MemorySchemaSpec],
    ) -> Result<Option<MemorySnapshot>, StorageError> {
        Ok(None)
    }

    async fn load_memories_by_ids(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _memory_ids: &[crate::MemoryId],
        _schemas: &[MemorySchemaSpec],
    ) -> Result<Vec<MemorySnapshot>, StorageError> {
        Ok(Vec::new())
    }

    async fn load_series_head(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _memory_id: crate::MemoryId,
    ) -> Result<Option<crate::MemoryId>, StorageError> {
        Ok(None)
    }
}

#[async_trait::async_trait]
impl EmbeddingTextPort for RejectingStorage {
    async fn load_embedding_text(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _owner: &OwnerId,
        _entity: crate::EmbeddableEntityRef,
        _non_embeddable_schemas: &[String],
    ) -> Result<Option<String>, StorageError> {
        Ok(None)
    }

    async fn load_embedding_texts(
        &self,
        _scope: Option<&crate::OwnerScope>,
        items: &[(OwnerId, crate::EmbeddableEntityRef)],
        _non_embeddable_schemas: &[String],
    ) -> Result<Vec<Option<String>>, StorageError> {
        Ok(vec![None; items.len()])
    }

    async fn list_missing_embeddings(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _owner: &OwnerId,
        _space: &crate::EmbeddingSpace,
        _limit: usize,
        _non_embeddable_schemas: &[String],
    ) -> Result<Vec<crate::EmbeddableEntityRef>, StorageError> {
        Ok(Vec::new())
    }
}

#[async_trait::async_trait]
impl EmbeddingWritePort for RejectingStorage {
    async fn insert_embeddings(
        &self,
        writes: &[EmbeddingWrite<'_>],
    ) -> Result<Vec<EmbeddingWriteOutcome>, StorageError> {
        Ok(writes
            .iter()
            .map(|_| EmbeddingWriteOutcome {
                embedding_version: 0,
            })
            .collect())
    }
}

#[async_trait::async_trait]
impl EmbeddingJobPort for RejectingStorage {
    async fn claim_pending_embedding_jobs(
        &self,
        _limit: i64,
        _skip_owners: &[crate::OwnerId],
        _skip_owner_spaces: &[(crate::OwnerId, crate::EmbeddingSpace)],
    ) -> Result<Vec<EmbeddingJobClaim>, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn complete_embedding_job(&self, _claim: &EmbeddingJobClaim) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn drain_vector_index_debt(&self, _limit: i64) -> Result<u64, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn renew_embedding_jobs(
        &self,
        _claims: &[EmbeddingJobClaim],
    ) -> Result<u64, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn reclaim_stale_embedding_jobs(
        &self,
        _older_than_seconds: i64,
    ) -> Result<u64, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn fail_embedding_job(
        &self,
        _claim: &EmbeddingJobClaim,
        _error: &str,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn fail_embedding_job_permanently(
        &self,
        _claim: &EmbeddingJobClaim,
        _route_revision: Option<u64>,
        _error: &str,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn release_embedding_jobs(
        &self,
        _claims: &[EmbeddingJobClaim],
        _error: &str,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn defer_embedding_jobs(
        &self,
        _claims: &[EmbeddingJobClaim],
        _error: &str,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn enqueue_missing_embedding_jobs(
        &self,
        _permit: &OwnerWritePermit,
        _spaces: &crate::WriteSpaces,
        _limit: i64,
        _non_embeddable_schemas: &[String],
    ) -> Result<u64, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn count_embedding_job_status(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _owner: &OwnerId,
    ) -> Result<crate::storage_ports::EmbeddingJobStatusCounts, StorageError> {
        Ok(crate::storage_ports::EmbeddingJobStatusCounts::default())
    }

    async fn embedding_job_diagnostics(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _owner: &OwnerId,
        entities: &[crate::MemoryId],
    ) -> Result<Vec<crate::EmbeddingJobDiagnostic>, StorageError> {
        crate::check_diagnostic_unit_count(entities.len())?;
        Ok(Vec::new())
    }
}

#[async_trait::async_trait]
impl EmbeddingMaintenancePort for RejectingStorage {
    async fn embedding_ann_observability(
        &self,
        _policy: crate::EmbeddingRuntimePolicy,
        _proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::EmbeddingAnnObservability, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects operational embedding reads".into(),
        ))
    }

    async fn sweep_orphan_embedding_rows(
        &self,
        _proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::EmbeddingOrphanSweepOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects embedding maintenance".into(),
        ))
    }

    async fn reconcile_embeddings(
        &self,
        _options: super::embeddings::EmbeddingReconcileOptions<'_>,
        _policy: crate::EmbeddingRuntimePolicy,
        _proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::EmbeddingReconcileOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects embedding maintenance".into(),
        ))
    }

    async fn reconcile_embeddings_until(
        &self,
        _options: super::embeddings::EmbeddingReconcileOptions<'_>,
        _policy: crate::EmbeddingRuntimePolicy,
        _stop: &super::embeddings::ReconcileStop,
        _cursor: &super::embeddings::ReconcileCursor,
        _proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::ReconcileUntilOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects embedding maintenance".into(),
        ))
    }

    async fn end_reconcile_backend(
        &self,
        _backend: &super::embeddings::ReconcileBackend,
        _proof: OperatorMaintenanceProof,
    ) -> Result<crate::storage_ports::ReconcileBackendProbe, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects embedding maintenance".into(),
        ))
    }

    async fn embedding_owner_page(
        &self,
        _after: Option<crate::OwnerId>,
        _limit: i64,
        _proof: OperatorMaintenanceProof,
    ) -> Result<Vec<crate::OwnerId>, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects embedding maintenance".into(),
        ))
    }

    async fn embedding_owner_page_until(
        &self,
        _after: Option<crate::OwnerId>,
        _limit: i64,
        _stop: &super::embeddings::ReconcileStop,
        _proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::OwnerPageUntilOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects embedding maintenance".into(),
        ))
    }

    async fn embedding_coverage(
        &self,
        _owner: &crate::OwnerId,
        _spaces: &[crate::EmbeddingSpace],
        _non_embeddable_schemas: &[String],
        _route_revision: Option<u64>,
        _proof: OperatorMaintenanceProof,
    ) -> Result<
        Vec<(
            crate::EmbeddingSpace,
            super::embeddings::EmbeddingSpaceCounts,
        )>,
        StorageError,
    > {
        Err(StorageError::Internal(
            "RejectingStorage rejects operational embedding reads".into(),
        ))
    }

    async fn purge_embedding_spaces(
        &self,
        _owner: &crate::OwnerId,
        _keep: &[crate::EmbeddingSpace],
        _limit: i64,
        _route_revision: Option<u64>,
        _proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::EmbeddingPurgeOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects embedding maintenance".into(),
        ))
    }

    async fn reconcile_owner_embeddings(
        &self,
        options: crate::OwnerReconcileOptions<'_>,
        policy: crate::EmbeddingRuntimePolicy,
        proof: crate::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingReconcileOutcome, crate::StorageError> {
        let _ = (options, policy, proof);
        Err(crate::StorageError::Internal(
            "RejectingStorage rejects embedding maintenance".into(),
        ))
    }

    async fn embedding_catch_ups(
        &self,
        cursor: Option<crate::CatchUpCursor>,
        limit: i64,
        proof: crate::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingCatchUps, crate::StorageError> {
        let _ = (cursor, limit, proof);
        Err(crate::StorageError::Internal(
            "RejectingStorage rejects operational embedding reads".into(),
        ))
    }

    async fn settle_embedding_catch_up(
        &self,
        catch_up: &crate::EmbeddingCatchUp,
        proof: crate::OperatorMaintenanceProof,
    ) -> Result<(), crate::StorageError> {
        let _ = (catch_up, proof);
        Err(crate::StorageError::Internal(
            "RejectingStorage rejects embedding maintenance".into(),
        ))
    }

    async fn advance_embedding_route_revision(
        &self,
        _owner: &crate::OwnerId,
        _min_revision: u64,
        _routed: &[crate::EmbeddingSpace],
        _proof: OperatorMaintenanceProof,
    ) -> Result<u64, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects embedding maintenance".into(),
        ))
    }

    async fn embedding_route_min_revisions(
        &self,
        _owners: &[crate::OwnerId],
        _proof: OperatorMaintenanceProof,
    ) -> Result<std::collections::HashMap<crate::OwnerId, u64>, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects operational embedding reads".into(),
        ))
    }

    async fn embedding_route_min_revisions_until(
        &self,
        _owners: &[crate::OwnerId],
        _stop: &super::embeddings::ReconcileStop,
        _proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::RouteFloorsUntilOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects operational embedding reads".into(),
        ))
    }
}

#[async_trait::async_trait]
impl GoalWritePort for RejectingStorage {
    async fn resolve_goal_replay(
        &self,
        _req: GoalReplayRequest<'_, '_>,
        _permit: GoalEditPermit<'_>,
    ) -> Result<Option<GoalReplayOutcome>, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn create_goal_atomic(
        &self,
        _req: &CreateGoalAtomicRequest<'_>,
        _spaces: &crate::WriteSpaces,
        _permit: &OwnerWritePermit,
    ) -> Result<GoalWriteOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn transition_goal_atomic(
        &self,
        _req: &TransitionGoalAtomicRequest<'_>,
        _spaces: &crate::WriteSpaces,
        _permit: GoalEditPermit<'_>,
    ) -> Result<GoalWriteOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn achieve_goal_atomic(
        &self,
        _req: &AchieveGoalAtomicRequest<'_>,
        _spaces: &crate::WriteSpaces,
        _permit: GoalEditPermit<'_>,
    ) -> Result<GoalWriteOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn modify_goal_atomic(
        &self,
        _req: &ModifyGoalAtomicRequest<'_>,
        _spaces: &crate::WriteSpaces,
        _permit: GoalEditPermit<'_>,
    ) -> Result<GoalWriteOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn decompose_goal_atomic(
        &self,
        _req: &DecomposeGoalAtomicRequest<'_>,
        _spaces: &crate::WriteSpaces,
        _permit: &OwnerWritePermit,
    ) -> Result<DecomposeGoalOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn goal_in_either_state(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        _named: crate::GoalId,
    ) -> Result<Option<super::StoredGoal>, StorageError> {
        Ok(None)
    }

    async fn edited_goal_version(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        _goal: crate::GoalHandle,
        _repeats: Option<super::RepeatedGoalEdit<'_>>,
    ) -> Result<Option<crate::GoalId>, StorageError> {
        Ok(None)
    }

    async fn forget_goal(
        &self,
        _goal: crate::GoalHandle,
        _permit: &OwnerWritePermit,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn restore_goal(
        &self,
        _goal: crate::GoalHandle,
        _spaces: &crate::WriteSpaces,
        _permit: &OwnerWritePermit,
    ) -> Result<bool, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }
}

#[async_trait::async_trait]
impl GoalReadPort for RejectingStorage {
    async fn list_active_goals(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _self_perspective_memory_id: crate::MemoryId,
        _limit: usize,
    ) -> Result<Vec<ActiveGoalSummary>, StorageError> {
        Ok(Vec::new())
    }
}

#[async_trait::async_trait]
impl CitationPort for RejectingStorage {
    async fn facts_citing_object(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _cited_object_id: uuid::Uuid,
        _schemas: &[MemorySchemaSpec],
        _after: Option<crate::verbs::query::FactCitationCursor>,
        _limit: u32,
    ) -> Result<crate::verbs::query::FactCitationPage, StorageError> {
        Ok(crate::verbs::query::FactCitationPage {
            facts: Vec::new(),
            next_cursor: None,
            has_more: false,
        })
    }

    async fn citations_of_facts(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _fact_memory_ids: &[crate::MemoryId],
    ) -> Result<crate::verbs::query::FactCitations, StorageError> {
        Ok(crate::verbs::query::FactCitations::new())
    }
}

#[async_trait::async_trait]
impl OwnerAccessReadPort for RejectingStorage {
    async fn resolve_membership(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        _member: &OwnerId,
    ) -> Result<Vec<MembershipRow>, StorageError> {
        Ok(Vec::new())
    }

    async fn visible_entries(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        entities: &[EntityId],
        _read_owners: &[OwnerId],
    ) -> Result<Vec<Option<super::VisibleEntry>>, StorageError> {
        Ok(vec![None; entities.len()])
    }
}

#[async_trait::async_trait]
impl OwnerMembershipAdminPort for RejectingStorage {
    async fn bootstrap_group_admin(
        &self,
        _group_id: GroupId,
        _first_admin_user_id: UserId,
        _granted_by: uuid::Uuid,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn add_group_member(
        &self,
        _permit: &MembershipWritePermit<'_>,
        _group_id: GroupId,
        _member_id: OwnerId,
        _relation: Relation,
        _granted_by: uuid::Uuid,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn remove_group_member(
        &self,
        _permit: &MembershipWritePermit<'_>,
        _group_id: GroupId,
        _member_id: OwnerId,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn list_group_members(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        _group_id: GroupId,
    ) -> Result<Vec<(OwnerId, Relation)>, StorageError> {
        Ok(Vec::new())
    }

    async fn list_group_members_page(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        _group_id: GroupId,
        _after: Option<(OwnerId, Relation)>,
        _limit: i64,
    ) -> Result<Vec<(OwnerId, Relation)>, StorageError> {
        Ok(Vec::new())
    }
}

#[async_trait::async_trait]
impl OwnerTransferPort for RejectingStorage {
    async fn transfer_to_owner(
        &self,
        _permit: &OwnerWritePermit,
        _entity: EntityId,
        _to_owner: OwnerId,
        _surfaces: &crate::owner_inverse::OwnerSurfaces,
        _embedding_spaces: &crate::WriteSpaces,
    ) -> Result<bool, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn move_group_to_personal(
        &self,
        _permit: &super::GroupMovePermit,
        _surfaces: &crate::owner_inverse::OwnerSurfaces,
        _embedding_spaces: &crate::WriteSpaces,
        _veto: &super::MemoryTransferVeto<'_>,
    ) -> Result<super::access::GroupMoveCounts, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn share_decision(
        &self,
        _permit: &OwnerWritePermit,
        _decision: MemoryId,
        _give: &[uuid::Uuid],
        _surfaces: &crate::owner_inverse::OwnerSurfaces,
        _embedding_spaces: &crate::WriteSpaces,
    ) -> Result<crate::verbs::decision::ShareOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn give_sentences(
        &self,
        _permit: &OwnerWritePermit,
        _decision: MemoryId,
        _change: crate::verbs::decision::GivenChange<'_>,
    ) -> Result<crate::verbs::decision::GiveOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn share_facts(
        &self,
        _decision: MemoryId,
        _to_owner: Option<OwnerId>,
    ) -> Result<crate::verbs::decision::ShareFacts, StorageError> {
        Ok(crate::verbs::decision::ShareFacts::default())
    }

    async fn take_back_sentences(
        &self,
        _permit: &OwnerWritePermit,
        _sentences: &[uuid::Uuid],
    ) -> Result<Vec<uuid::Uuid>, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }
}

#[async_trait::async_trait]
impl SourceCursorPort for RejectingStorage {
    async fn load_source_cursor(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        _owner: &OwnerId,
        _source: &str,
    ) -> Result<Option<crate::Cursor>, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects source cursor reads".into(),
        ))
    }

    async fn store_source_cursor(
        &self,
        _permit: &OwnerWritePermit,
        _source: &str,
        _cursor: &crate::Cursor,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn source_cursor_age(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        _owner: &OwnerId,
        _source: &str,
    ) -> Result<Option<std::time::Duration>, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects source cursor reads".into(),
        ))
    }
}

#[async_trait::async_trait]
impl OwnerInversePort for RejectingStorage {
    async fn erase_group_owner(
        &self,
        _auth: &crate::owner_inverse::EraseAuthorization,
        _group_id: GroupId,
        _tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<crate::owner_inverse::OwnerEraseOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn erase_personal_owner(
        &self,
        _auth: &crate::owner_inverse::EraseAuthorization,
        _user_id: UserId,
        _tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<crate::owner_inverse::OwnerEraseOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn owner_moves(&self) -> Result<u64, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn erase_personal_owner_content(
        &self,
        _auth: &crate::owner_inverse::EraseAuthorization,
        _user_id: UserId,
        _tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<crate::owner_inverse::OwnerEraseOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn erase_group_source_scope(
        &self,
        _auth: &crate::owner_inverse::EraseAuthorization,
        _group_id: GroupId,
        _source_id: &SourceId,
        _tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<crate::owner_inverse::OwnerEraseOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn erase_personal_source_scope(
        &self,
        _auth: &crate::owner_inverse::EraseAuthorization,
        _user_id: UserId,
        _source_id: &SourceId,
        _tables: &crate::owner_inverse::OwnerSurfaces,
    ) -> Result<crate::owner_inverse::OwnerEraseOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn export_owner(
        &self,
        _auth: &crate::owner_inverse::ExportAuthorization,
        _tables: &crate::owner_inverse::OwnerSurfaces,
        _sink: &mut (dyn tokio::io::AsyncWrite + Send + Unpin),
    ) -> Result<crate::owner_inverse::OwnerExportTrailer, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects reads".into(),
        ))
    }

    async fn cold_objects_pending(&self, _owner: crate::OwnerId) -> Result<u64, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects reads".into(),
        ))
    }

    async fn person_content_counts(
        &self,
        _user_id: UserId,
    ) -> Result<crate::owner_inverse::StoredPersonContentOutcome, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects reads".into(),
        ))
    }
}

#[async_trait::async_trait]
impl OwnerEraseAuthorityPort for RejectingStorage {
    async fn may_erase_owner(
        &self,
        _authz: &crate::AuthzContext,
        _target: &OwnerEraseTarget,
    ) -> Result<bool, AccessError> {
        Err(AccessError::Resolution(
            "RejectingStorage rejects all auth".into(),
        ))
    }
}

#[async_trait::async_trait]
impl OwnerDropProofPort for RejectingStorage {
    async fn verify_personal_owner_dropped(
        &self,
        _user_id: UserId,
        _drop_event_id: &str,
    ) -> Result<bool, AccessError> {
        Err(AccessError::Resolution(
            "RejectingStorage rejects all auth".into(),
        ))
    }
}

#[async_trait::async_trait]
impl WriteSessionFactory for RejectingStorage {
    async fn begin(
        &self,
        _scope: Option<&crate::OwnerScope>,
    ) -> Result<Box<dyn WriteSession>, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }
}

#[async_trait::async_trait]
impl RetentionPort for RejectingStorage {
    async fn set_retention(
        &self,
        _permit: &OwnerWritePermit,
        _schema: &crate::SchemaId,
        _keep_days: Option<crate::KeepDays>,
    ) -> Result<(), StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects writes".into(),
        ))
    }

    async fn owner_retention(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        _owners: &[OwnerId],
    ) -> Result<Vec<crate::Retention>, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects retention reads".into(),
        ))
    }

    async fn all_retention(&self) -> Result<Vec<crate::Retention>, StorageError> {
        Err(StorageError::Internal(
            "RejectingStorage rejects retention reads".into(),
        ))
    }
}

/// Test ports' embedding maintenance: the durable route revision floors held
/// in memory, every other call refused as [`RejectingStorage`] refuses it.
/// The engine reads and raises floors through it exactly as through a store.
#[cfg(any(test, feature = "testkit"))]
#[derive(Debug, Default)]
pub(super) struct RouteFloorsForTests {
    floors: std::sync::Mutex<std::collections::HashMap<OwnerId, u64>>,
}

#[cfg(any(test, feature = "testkit"))]
impl RouteFloorsForTests {
    fn floors(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<OwnerId, u64>> {
        self.floors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(any(test, feature = "testkit"))]
#[async_trait::async_trait]
impl EmbeddingMaintenancePort for RouteFloorsForTests {
    async fn embedding_ann_observability(
        &self,
        policy: crate::EmbeddingRuntimePolicy,
        proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::EmbeddingAnnObservability, StorageError> {
        RejectingStorage
            .embedding_ann_observability(policy, proof)
            .await
    }

    async fn sweep_orphan_embedding_rows(
        &self,
        proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::EmbeddingOrphanSweepOutcome, StorageError> {
        RejectingStorage.sweep_orphan_embedding_rows(proof).await
    }

    async fn reconcile_embeddings(
        &self,
        options: super::embeddings::EmbeddingReconcileOptions<'_>,
        policy: crate::EmbeddingRuntimePolicy,
        proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::EmbeddingReconcileOutcome, StorageError> {
        RejectingStorage
            .reconcile_embeddings(options, policy, proof)
            .await
    }

    async fn reconcile_embeddings_until(
        &self,
        options: super::embeddings::EmbeddingReconcileOptions<'_>,
        policy: crate::EmbeddingRuntimePolicy,
        stop: &super::embeddings::ReconcileStop,
        cursor: &super::embeddings::ReconcileCursor,
        proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::ReconcileUntilOutcome, StorageError> {
        RejectingStorage
            .reconcile_embeddings_until(options, policy, stop, cursor, proof)
            .await
    }

    async fn end_reconcile_backend(
        &self,
        backend: &super::embeddings::ReconcileBackend,
        proof: OperatorMaintenanceProof,
    ) -> Result<crate::storage_ports::ReconcileBackendProbe, StorageError> {
        RejectingStorage.end_reconcile_backend(backend, proof).await
    }

    async fn embedding_owner_page(
        &self,
        after: Option<OwnerId>,
        limit: i64,
        proof: OperatorMaintenanceProof,
    ) -> Result<Vec<OwnerId>, StorageError> {
        RejectingStorage
            .embedding_owner_page(after, limit, proof)
            .await
    }

    async fn embedding_owner_page_until(
        &self,
        after: Option<OwnerId>,
        limit: i64,
        stop: &super::embeddings::ReconcileStop,
        proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::OwnerPageUntilOutcome, StorageError> {
        RejectingStorage
            .embedding_owner_page_until(after, limit, stop, proof)
            .await
    }

    async fn embedding_coverage(
        &self,
        owner: &OwnerId,
        spaces: &[crate::EmbeddingSpace],
        non_embeddable_schemas: &[String],
        route_revision: Option<u64>,
        proof: OperatorMaintenanceProof,
    ) -> Result<
        Vec<(
            crate::EmbeddingSpace,
            super::embeddings::EmbeddingSpaceCounts,
        )>,
        StorageError,
    > {
        RejectingStorage
            .embedding_coverage(owner, spaces, non_embeddable_schemas, route_revision, proof)
            .await
    }

    async fn purge_embedding_spaces(
        &self,
        owner: &OwnerId,
        keep: &[crate::EmbeddingSpace],
        limit: i64,
        route_revision: Option<u64>,
        proof: OperatorMaintenanceProof,
    ) -> Result<super::embeddings::EmbeddingPurgeOutcome, StorageError> {
        RejectingStorage
            .purge_embedding_spaces(owner, keep, limit, route_revision, proof)
            .await
    }

    async fn reconcile_owner_embeddings(
        &self,
        options: crate::OwnerReconcileOptions<'_>,
        policy: crate::EmbeddingRuntimePolicy,
        proof: crate::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingReconcileOutcome, crate::StorageError> {
        let _ = (options, policy, proof);
        Err(crate::StorageError::Internal(
            "RejectingStorage rejects embedding maintenance".into(),
        ))
    }

    async fn embedding_catch_ups(
        &self,
        cursor: Option<crate::CatchUpCursor>,
        limit: i64,
        proof: crate::OperatorMaintenanceProof,
    ) -> Result<crate::EmbeddingCatchUps, crate::StorageError> {
        let _ = (cursor, limit, proof);
        Err(crate::StorageError::Internal(
            "RejectingStorage rejects operational embedding reads".into(),
        ))
    }

    async fn settle_embedding_catch_up(
        &self,
        catch_up: &crate::EmbeddingCatchUp,
        proof: crate::OperatorMaintenanceProof,
    ) -> Result<(), crate::StorageError> {
        let _ = (catch_up, proof);
        Err(crate::StorageError::Internal(
            "RejectingStorage rejects embedding maintenance".into(),
        ))
    }

    async fn advance_embedding_route_revision(
        &self,
        owner: &OwnerId,
        min_revision: u64,
        _routed: &[crate::EmbeddingSpace],
        _proof: OperatorMaintenanceProof,
    ) -> Result<u64, StorageError> {
        let mut floors = self.floors();
        let floor = floors.entry(*owner).or_insert(min_revision);
        if *floor > min_revision {
            return Err(StorageError::RouteRevisionStale(format!(
                "embedding route revision {min_revision} is below owner {owner}'s minimum route \
                 revision {floor}"
            )));
        }
        *floor = min_revision;
        Ok(min_revision)
    }

    async fn embedding_route_min_revisions(
        &self,
        owners: &[OwnerId],
        _proof: OperatorMaintenanceProof,
    ) -> Result<std::collections::HashMap<OwnerId, u64>, StorageError> {
        let floors = self.floors();
        Ok(owners
            .iter()
            .filter_map(|owner| floors.get(owner).map(|floor| (*owner, *floor)))
            .collect())
    }
}

/// Test ports' search continuation plans, held in memory and kept for the
/// whole test: the store's time to live and bounds are the store's own.
#[cfg(any(test, feature = "testkit"))]
#[derive(Debug, Default)]
pub(super) struct SearchContinuationsForTests {
    plans: std::sync::Mutex<
        std::collections::HashMap<uuid::Uuid, super::search_continuations::SearchContinuationPlan>,
    >,
}

#[cfg(any(test, feature = "testkit"))]
impl SearchContinuationsForTests {
    fn plans(
        &self,
    ) -> std::sync::MutexGuard<
        '_,
        std::collections::HashMap<uuid::Uuid, super::search_continuations::SearchContinuationPlan>,
    > {
        self.plans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(any(test, feature = "testkit"))]
#[async_trait::async_trait]
impl super::search_continuations::SearchContinuationPort for SearchContinuationsForTests {
    async fn store_search_continuation(
        &self,
        plan_id: uuid::Uuid,
        plan: &super::search_continuations::SearchContinuationPlan,
    ) -> Result<(), StorageError> {
        self.plans().insert(plan_id, plan.clone());
        Ok(())
    }

    async fn peek_search_continuation(
        &self,
        plan_id: uuid::Uuid,
    ) -> Result<Option<super::search_continuations::SearchContinuationPlan>, StorageError> {
        Ok(self.plans().get(&plan_id).cloned())
    }

    async fn continue_search_continuation(
        &self,
        plan_id: uuid::Uuid,
        fingerprint: &str,
    ) -> Result<bool, StorageError> {
        Ok(self
            .plans()
            .get(&plan_id)
            .is_some_and(|plan| plan.fingerprint == fingerprint))
    }
}
