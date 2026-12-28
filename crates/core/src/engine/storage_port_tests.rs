use std::sync::Arc;

use crate::storage_ports::{
    GoalCommandStoragePorts, GoalWritePort, OwnerAccessReadPort, QueryStoragePorts,
};
use crate::{OwnerId, StorageError};

pub(crate) type SearchedVectorRecord = (Vec<OwnerId>, Option<Vec<f32>>);

/// A memory-read port that holds nothing, except the rows a search answers;
/// it records the Owners each search read, and apart from them each question
/// for the conversation turns alone.
#[derive(Debug, Default)]
pub(crate) struct ReadOnlyFake {
    pub(crate) search_rows: Vec<crate::verbs::query::MemorySearchResult>,
    /// A Goal shows the caller every row, whoever owns it.
    pub(crate) goal_shows_all: bool,
    /// Memories forgotten between a search and its payload read, which then
    /// has no row for them.
    pub(crate) forgotten: Vec<crate::MemoryId>,
    /// The object every payload row cites.
    pub(crate) cited: Option<crate::verbs::query::FactCitationReadback>,
    /// Refuse every search that reads vectors as a stale route revision, as
    /// storage does once a model move raised an Owner's minimum.
    pub(crate) refuse_vectors: bool,
    pub(crate) searched: std::sync::Mutex<Vec<Vec<OwnerId>>>,
    pub(crate) searched_vectors: std::sync::Mutex<Vec<SearchedVectorRecord>>,
    pub(crate) searched_turns: std::sync::Mutex<Vec<SearchedVectorRecord>>,
    pub(crate) inbound_pins_by_owner: std::collections::BTreeMap<OwnerId, Vec<crate::PinNode>>,
    /// The turns a payload read was asked to show the lines around.
    pub(crate) next_of: std::sync::Mutex<Vec<crate::MemoryId>>,
    pub(crate) neighbor_read_owners: std::sync::Mutex<Vec<Vec<OwnerId>>>,
    /// The candidate links a Goal read names, and the Goal heads a read
    /// returns by series.
    pub(crate) goal_links: crate::verbs::query::GoalLinkRows,
    pub(crate) goals: Vec<crate::verbs::query::GoalRow>,
}

#[async_trait::async_trait]
impl crate::MemoryReadPort for ReadOnlyFake {
    async fn surrounding_pins(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _owners: &[crate::OwnerId],
        _star: crate::verbs::query::PinStar,
        _offset: u32,
        _limit: u32,
    ) -> Result<Vec<crate::verbs::query::SurroundingPin>, crate::StorageError> {
        Ok(Vec::new())
    }

    async fn goals_by_words(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        _read_owners: &[crate::OwnerId],
        _words: &str,
        _limit: u32,
    ) -> Result<Vec<crate::verbs::query::SeriesHead>, StorageError> {
        Ok(Vec::new())
    }

    async fn goal_link_rows(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _goal: uuid::Uuid,
    ) -> Result<crate::verbs::query::GoalLinkRows, crate::StorageError> {
        Ok(self.goal_links.clone())
    }

    fn store_number(&self) -> u16 {
        0
    }

    async fn load_fact_text(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _owner: &crate::OwnerId,
        _memory_id: crate::MemoryId,
    ) -> Result<Option<String>, StorageError> {
        Ok(None)
    }

    async fn query_memories(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        req: &crate::verbs::query::QueryRequest,
        _schemas: &[crate::read_models::MemorySchemaSpec],
    ) -> Result<crate::verbs::query::QueryResponse, StorageError> {
        Ok(crate::verbs::query::QueryResponse {
            memories: Vec::new(),
            goals: self
                .goals
                .iter()
                .filter(|goal| req.goal_handles.contains(&goal.handle))
                .cloned()
                .collect(),
            edges: Vec::new(),
            next_cursor: None,
        })
    }

    async fn count_memories(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
    ) -> Result<crate::read_models::MemoryCounts, StorageError> {
        Ok(crate::read_models::MemoryCounts::default())
    }

    async fn search_memories(
        &self,
        _scope: Option<&crate::OwnerScope>,
        req: &crate::verbs::query::MemorySearchRequest,
        _projections: &[crate::verbs::schema::MemorySearchProjection],
    ) -> Result<crate::verbs::query::MemorySearchPage, StorageError> {
        let record = (
            req.read_owners.clone(),
            req.semantic.as_ref().map(|v| v.values().to_vec()),
        );
        let asks_turns = req
            .schema_id
            .as_ref()
            .is_some_and(|id| id.as_str() == <crate::UtteranceV1 as crate::FactPayload>::SCHEMA_ID);
        if asks_turns {
            self.searched_turns.lock().expect("lock").push(record);
        } else {
            self.searched.lock().expect("lock").push(record.0.clone());
            self.searched_vectors.lock().expect("lock").push(record);
        }
        if self.refuse_vectors && req.semantic.is_some() {
            return Err(StorageError::RouteRevisionStale(
                "embedding route revision below the owner's minimum".into(),
            ));
        }
        let results = self
            .search_rows
            .iter()
            .filter(|row| self.goal_shows_all || req.read_owners.contains(&row.owner_id))
            .filter(|row| {
                let asked = req.schema_id.as_ref();
                asked.is_none_or(|asked| *asked == row.schema_id)
            })
            .cloned()
            .collect();
        Ok(crate::verbs::query::MemorySearchPage {
            results,
            has_more: false,
            candidate_bound: crate::storage_ports::CandidateBound::Unknown,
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
        _schemas: &[crate::read_models::MemorySchemaSpec],
    ) -> Result<crate::read_models::RetractedGroundsPage, StorageError> {
        Ok(crate::read_models::RetractedGroundsPage {
            memories: Vec::new(),
            next_cursor: None,
        })
    }

    async fn retracted_grounds_for(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _memory_ids: &[crate::MemoryId],
        _grounding: &[crate::read_models::GroundingSchemaSpec],
        _schemas: &[crate::read_models::MemorySchemaSpec],
    ) -> Result<
        std::collections::HashMap<crate::MemoryId, crate::read_models::RetractedGroundsSummary>,
        StorageError,
    > {
        Ok(std::collections::HashMap::new())
    }

    async fn load_memory_graph_payloads(
        &self,
        _scope: Option<&crate::OwnerScope>,
        identities: &[crate::MemoryGraphIdentity],
        _schemas: &[crate::read_models::MemorySchemaSpec],
        _include_body: bool,
        next_of: &[crate::MemoryId],
    ) -> Result<Vec<crate::MemoryGraphPayloadRow>, StorageError> {
        self.next_of.lock().expect("next lock").extend(next_of);
        Ok(identities
            .iter()
            .filter(|identity| !self.forgotten.contains(&identity.memory_id))
            .map(|identity| crate::MemoryGraphPayloadRow {
                memory_id: identity.memory_id,
                tags: None,
                title: None,
                body: None,
                turn: None,
                next_turn: None,
                person_reply: None,
                replies_to: None,
                citation: self.cited.clone(),
            })
            .collect())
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
        read_owners: &[OwnerId],
        memory_ids: &[crate::MemoryId],
    ) -> Result<Vec<crate::PinNode>, StorageError> {
        Ok(self
            .search_rows
            .iter()
            .filter(|row| {
                read_owners.contains(&row.owner_id) && memory_ids.contains(&row.memory_id)
            })
            .filter_map(|row| {
                let kind = match row.kind {
                    crate::EntityKind::Fact => crate::MemoryKind::Fact,
                    crate::EntityKind::Abstraction => crate::MemoryKind::Abstraction,
                    crate::EntityKind::Perspective => crate::MemoryKind::Perspective,
                    crate::EntityKind::Goal => return None,
                };
                Some(crate::PinNode {
                    id: row.memory_id,
                    kind,
                    schema_id: row.schema_id.clone(),
                    origins: Vec::new(),
                    refs: Vec::new(),
                    goal_refs: Vec::new(),
                    guided_by: Vec::new(),
                    reads: Vec::new(),
                    forked_from: None,
                })
            })
            .collect())
    }

    async fn load_visible_goal_ids(
        &self,
        _scope: Option<&crate::OwnerScope>,
        _read_owners: &[OwnerId],
        _goal_ids: &[crate::GoalId],
    ) -> Result<Vec<crate::GoalId>, StorageError> {
        Ok(Vec::new())
    }

    async fn load_inbound_pin_nodes(
        &self,
        _scope: Option<&crate::OwnerScope>,
        read_owners: &[OwnerId],
        _query: crate::InboundPinQuery<'_>,
    ) -> Result<Vec<crate::PinNode>, StorageError> {
        self.neighbor_read_owners
            .lock()
            .expect("neighbor owners lock")
            .push(read_owners.to_vec());
        Ok(read_owners
            .iter()
            .filter_map(|owner| self.inbound_pins_by_owner.get(owner))
            .flatten()
            .cloned()
            .collect())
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

#[derive(Debug)]
struct GoalFake;

impl crate::GoalCollaborationPort for GoalFake {}

#[async_trait::async_trait]
impl GoalWritePort for GoalFake {
    async fn resolve_goal_replay(
        &self,
        _req: crate::verbs::goal_write::GoalReplayRequest<'_, '_>,
        _permit: crate::goal_collaboration::GoalEditPermit<'_>,
    ) -> Result<Option<crate::verbs::goal_write::GoalReplayOutcome>, StorageError> {
        Err(StorageError::Internal("goal fake rejects writes".into()))
    }

    async fn create_goal_atomic(
        &self,
        _req: &crate::verbs::goal_write::CreateGoalAtomicRequest<'_>,
        _permit: &crate::storage_ports::OwnerWritePermit,
    ) -> Result<crate::verbs::goal_write::GoalWriteOutcome, StorageError> {
        Err(StorageError::Internal("goal fake rejects writes".into()))
    }

    async fn transition_goal_atomic(
        &self,
        _req: &crate::verbs::goal_write::TransitionGoalAtomicRequest<'_>,
        _permit: crate::goal_collaboration::GoalEditPermit<'_>,
    ) -> Result<crate::verbs::goal_write::GoalWriteOutcome, StorageError> {
        Err(StorageError::Internal("goal fake rejects writes".into()))
    }

    async fn achieve_goal_atomic(
        &self,
        _req: &crate::verbs::goal_write::AchieveGoalAtomicRequest<'_>,
        _permit: crate::goal_collaboration::GoalEditPermit<'_>,
    ) -> Result<crate::verbs::goal_write::GoalWriteOutcome, StorageError> {
        Err(StorageError::Internal("goal fake rejects writes".into()))
    }

    async fn modify_goal_atomic(
        &self,
        _req: &crate::verbs::goal_write::ModifyGoalAtomicRequest<'_>,
        _permit: crate::goal_collaboration::GoalEditPermit<'_>,
    ) -> Result<crate::verbs::goal_write::GoalWriteOutcome, StorageError> {
        Err(StorageError::Internal("goal fake rejects writes".into()))
    }

    async fn decompose_goal_atomic(
        &self,
        _req: &crate::verbs::goal_write::DecomposeGoalAtomicRequest<'_>,
        _permit: &crate::storage_ports::OwnerWritePermit,
    ) -> Result<crate::verbs::goal_write::DecomposeGoalOutcome, StorageError> {
        Err(StorageError::Internal("goal fake rejects writes".into()))
    }
}

#[async_trait::async_trait]
impl OwnerAccessReadPort for GoalFake {
    async fn resolve_membership(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        _member: &OwnerId,
    ) -> Result<Vec<crate::MembershipRow>, StorageError> {
        Ok(Vec::new())
    }

    async fn visible_entries(
        &self,
        _owner_scope: Option<&crate::OwnerScope>,
        entities: &[crate::EntityId],
        _read_owners: &[OwnerId],
    ) -> Result<Vec<Option<crate::storage_ports::VisibleEntry>>, StorageError> {
        Ok(vec![None; entities.len()])
    }
}

#[tokio::test]
async fn query_helper_accepts_only_query_read_handles() {
    let read = Arc::new(ReadOnlyFake::default());
    let ports = QueryStoragePorts { memory_read: read };
    let owner = OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7()));
    let req = crate::verbs::query::QueryRequest::readable();

    let response = super::query::query_authorized(&ports, None, &[], &[owner], &req)
        .await
        .expect("query helper should compile against query ports only");

    assert!(response.memories.is_empty());
}

#[tokio::test]
async fn goal_helper_accepts_only_goal_command_handles() {
    let goal = Arc::new(GoalFake);
    let ports = GoalCommandStoragePorts {
        goal_write: goal.clone(),
        goal_collaboration: goal.clone(),
        owner_access_read: goal,
    };
    let registry = crate::SpiiceRegistry::new().freeze_or_panic_for_tests();
    let req = crate::verbs::goal_write::TransitionGoalAtomicRequest {
        owner: OwnerId::from(crate::UserId::new(uuid::Uuid::now_v7())),
        prior_goal_id: crate::GoalId::new(uuid::Uuid::now_v7()),
        transition: crate::verbs::goal_write::GoalTransitionKind::Pause {
            pending: crate::PendingWork::Keep,
            reason: crate::PauseReason::new("blocked").expect("valid reason"),
        },
        authorship: crate::verbs::goal_write::GoalAuthorship::User,
        request_id: crate::verbs::goal_write::IdempotencyKey::generated("test")
            .expect("admitted key"),
        context: crate::verbs::goal_write::GoalAtomicContext {
            registry: &registry,
            author_self_perspective_id: None,
            publication: None,
        },
    };
    let permit = crate::storage_ports::OwnerWritePermit::new(
        req.owner,
        crate::storage_ports::WriteAuthority::GoalWork,
        None,
        crate::BoundReadSet::default(),
    );

    let err = super::goal_write::transition_goal_authorized(
        &ports,
        &req,
        crate::GoalEditPermit::Owner(&permit),
    )
    .await
    .expect_err("goal fake should reject writes");

    assert_eq!(err.code, crate::error::ErrorCode::Internal);
}

#[allow(dead_code)]
mod storage_port_tests_support {
    use super::*;

    #[derive(Debug)]
    pub struct GoalReadFake;

    #[async_trait::async_trait]
    impl crate::storage_ports::GoalReadPort for GoalReadFake {
        async fn list_active_goals(
            &self,
            _scope: Option<&crate::OwnerScope>,
            _read_owners: &[crate::OwnerId],
            _self_perspective_memory_id: crate::MemoryId,
            _limit: usize,
        ) -> Result<Vec<crate::read_models::ActiveGoalSummary>, StorageError> {
            Ok(Vec::new())
        }
    }

    #[derive(Debug)]
    pub struct MemoryInspectFake;

    #[async_trait::async_trait]
    impl crate::MemoryInspectPort for MemoryInspectFake {
        async fn load_memory_by_id(
            &self,
            _scope: Option<&crate::OwnerScope>,
            _memory_id: crate::MemoryId,
            _schemas: &[crate::read_models::MemorySchemaSpec],
        ) -> Result<Option<crate::read_models::MemorySnapshot>, StorageError> {
            Ok(None)
        }

        async fn load_memories_by_ids(
            &self,
            _scope: Option<&crate::OwnerScope>,
            _read_owners: &[crate::OwnerId],
            _memory_ids: &[crate::MemoryId],
            _schemas: &[crate::read_models::MemorySchemaSpec],
        ) -> Result<Vec<crate::read_models::MemorySnapshot>, StorageError> {
            Ok(Vec::new())
        }

        async fn load_series_head(
            &self,
            _scope: Option<&crate::OwnerScope>,
            _read_owners: &[crate::OwnerId],
            _memory_id: crate::MemoryId,
        ) -> Result<Option<crate::MemoryId>, StorageError> {
            Ok(None)
        }
    }

    #[derive(Debug)]
    pub struct EmbeddingJobFake;

    #[async_trait::async_trait]
    impl crate::EmbeddingJobPort for EmbeddingJobFake {
        async fn claim_pending_embedding_jobs(
            &self,
            _limit: i64,
            _skip_owners: &[crate::OwnerId],
            _skip_owner_spaces: &[(crate::OwnerId, crate::EmbeddingSpace)],
        ) -> Result<Vec<crate::storage::EmbeddingJobClaim>, StorageError> {
            Ok(Vec::new())
        }

        async fn complete_embedding_job(
            &self,
            _claim: &crate::storage::EmbeddingJobClaim,
        ) -> Result<(), StorageError> {
            Ok(())
        }

        async fn drain_vector_index_debt(&self, _limit: i64) -> Result<u64, StorageError> {
            Ok(0)
        }

        async fn renew_embedding_jobs(
            &self,
            claims: &[crate::storage::EmbeddingJobClaim],
        ) -> Result<u64, StorageError> {
            Ok(u64::try_from(claims.len()).expect("test claim count fits u64"))
        }

        async fn reclaim_stale_embedding_jobs(
            &self,
            _older_than_seconds: i64,
        ) -> Result<u64, StorageError> {
            Ok(0)
        }

        async fn fail_embedding_job(
            &self,
            _claim: &crate::storage::EmbeddingJobClaim,
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }

        async fn fail_embedding_job_permanently(
            &self,
            _claim: &crate::storage::EmbeddingJobClaim,
            _route_revision: Option<u64>,
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }

        async fn release_embedding_jobs(
            &self,
            _claims: &[crate::storage::EmbeddingJobClaim],
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }

        async fn defer_embedding_jobs(
            &self,
            _claims: &[crate::storage::EmbeddingJobClaim],
            _error: &str,
        ) -> Result<(), StorageError> {
            Ok(())
        }

        async fn enqueue_missing_embedding_jobs(
            &self,
            _permit: &crate::storage_ports::OwnerWritePermit,
            _spaces: &crate::WriteSpaces,
            _limit: i64,
            _non_embeddable_schemas: &[String],
        ) -> Result<u64, StorageError> {
            Ok(0)
        }

        async fn count_embedding_job_status(
            &self,
            _scope: Option<&crate::OwnerScope>,
            _owner: &crate::OwnerId,
        ) -> Result<crate::storage_ports::EmbeddingJobStatusCounts, StorageError> {
            Ok(crate::storage_ports::EmbeddingJobStatusCounts::default())
        }

        async fn embedding_job_diagnostics(
            &self,
            _scope: Option<&crate::OwnerScope>,
            _owner: &crate::OwnerId,
            entities: &[crate::MemoryId],
        ) -> Result<Vec<crate::EmbeddingJobDiagnostic>, StorageError> {
            crate::check_diagnostic_unit_count(entities.len())?;
            Ok(Vec::new())
        }
    }

    #[async_trait::async_trait]
    impl crate::EmbeddingMaintenancePort for EmbeddingJobFake {
        async fn embedding_ann_observability(
            &self,
            _policy: crate::EmbeddingRuntimePolicy,
            _proof: crate::OperatorMaintenanceProof,
        ) -> Result<crate::EmbeddingAnnObservability, StorageError> {
            Ok(crate::EmbeddingAnnObservability {
                embedding_rows: 0,
                embedding_head_rows: 0,
                embedding_job_rows: 0,
                embedding_table_bytes: 0,
                embedding_total_relation_bytes: 0,
                hnsw_index_bytes: 0,
                backlog: crate::EmbeddingJobBacklog::default(),
                stale_processing_jobs: 0,
                orphan_rows: crate::EmbeddingOrphanCounts::default(),
                recall_canary: None,
            })
        }

        async fn sweep_orphan_embedding_rows(
            &self,
            _proof: crate::OperatorMaintenanceProof,
        ) -> Result<crate::EmbeddingOrphanSweepOutcome, StorageError> {
            Ok(crate::EmbeddingOrphanSweepOutcome::default())
        }

        async fn reconcile_embeddings(
            &self,
            _options: crate::EmbeddingReconcileOptions<'_>,
            _policy: crate::EmbeddingRuntimePolicy,
            _proof: crate::OperatorMaintenanceProof,
        ) -> Result<crate::EmbeddingReconcileOutcome, StorageError> {
            Ok(crate::EmbeddingReconcileOutcome {
                scanned: 3,
                enqueued: 2,
                skipped: 1,
            })
        }

        async fn reconcile_embeddings_until(
            &self,
            options: crate::EmbeddingReconcileOptions<'_>,
            policy: crate::EmbeddingRuntimePolicy,
            stop: &crate::storage_ports::ReconcileStop,
            _cursor: &crate::storage_ports::ReconcileCursor,
            proof: crate::OperatorMaintenanceProof,
        ) -> Result<crate::ReconcileUntilOutcome, StorageError> {
            if stop.is_stopped() || stop.deadline_expired() {
                return Ok(crate::ReconcileUntilOutcome::Settled(
                    crate::EmbeddingReconcileOutcome::default(),
                ));
            }
            self.reconcile_embeddings(options, policy, proof)
                .await
                .map(crate::ReconcileUntilOutcome::Settled)
        }

        async fn end_reconcile_backend(
            &self,
            _backend: &crate::storage_ports::ReconcileBackend,
            _proof: crate::OperatorMaintenanceProof,
        ) -> Result<crate::storage_ports::ReconcileBackendProbe, StorageError> {
            Ok(crate::storage_ports::ReconcileBackendProbe::Gone)
        }
        async fn embedding_owner_page(
            &self,
            _after: Option<crate::OwnerId>,
            _limit: i64,
            _proof: crate::OperatorMaintenanceProof,
        ) -> Result<Vec<crate::OwnerId>, StorageError> {
            Ok(Vec::new())
        }

        async fn embedding_owner_page_until(
            &self,
            after: Option<crate::OwnerId>,
            limit: i64,
            stop: &crate::storage_ports::ReconcileStop,
            proof: crate::OperatorMaintenanceProof,
        ) -> Result<crate::OwnerPageUntilOutcome, StorageError> {
            if stop.is_stopped() || stop.deadline_expired() {
                return Ok(crate::OwnerPageUntilOutcome::Stopped);
            }
            self.embedding_owner_page(after, limit, proof)
                .await
                .map(crate::OwnerPageUntilOutcome::Settled)
        }

        async fn embedding_coverage(
            &self,
            _owner: &crate::OwnerId,
            _spaces: &[crate::EmbeddingSpace],
            _non_embeddable_schemas: &[String],
            _route_revision: Option<u64>,
            _proof: crate::OperatorMaintenanceProof,
        ) -> Result<Vec<(crate::EmbeddingSpace, crate::EmbeddingSpaceCounts)>, StorageError>
        {
            Ok(Vec::new())
        }

        async fn purge_embedding_spaces(
            &self,
            _owner: &crate::OwnerId,
            _keep: &[crate::EmbeddingSpace],
            _limit: i64,
            _route_revision: Option<u64>,
            _proof: crate::OperatorMaintenanceProof,
        ) -> Result<crate::EmbeddingPurgeOutcome, StorageError> {
            Ok(crate::EmbeddingPurgeOutcome::default())
        }

        async fn reconcile_owner_embeddings(
            &self,
            options: crate::OwnerReconcileOptions<'_>,
            policy: crate::EmbeddingRuntimePolicy,
            proof: crate::OperatorMaintenanceProof,
        ) -> Result<crate::EmbeddingReconcileOutcome, crate::StorageError> {
            let _ = (options, policy, proof);
            Ok(crate::EmbeddingReconcileOutcome::default())
        }

        async fn embedding_catch_ups(
            &self,
            cursor: Option<crate::CatchUpCursor>,
            limit: i64,
            proof: crate::OperatorMaintenanceProof,
        ) -> Result<crate::EmbeddingCatchUps, crate::StorageError> {
            let _ = (cursor, limit, proof);
            Ok(crate::EmbeddingCatchUps::default())
        }

        async fn settle_embedding_catch_up(
            &self,
            catch_up: &crate::EmbeddingCatchUp,
            proof: crate::OperatorMaintenanceProof,
        ) -> Result<(), crate::StorageError> {
            let _ = (catch_up, proof);
            Ok(())
        }

        async fn advance_embedding_route_revision(
            &self,
            _owner: &crate::OwnerId,
            min_revision: u64,
            _routed: &[crate::EmbeddingSpace],
            _proof: crate::OperatorMaintenanceProof,
        ) -> Result<u64, StorageError> {
            Ok(min_revision)
        }

        async fn embedding_route_min_revisions(
            &self,
            _owners: &[crate::OwnerId],
            _proof: crate::OperatorMaintenanceProof,
        ) -> Result<std::collections::HashMap<crate::OwnerId, u64>, StorageError> {
            Ok(std::collections::HashMap::new())
        }
    }

    #[derive(Debug)]
    pub struct CitationFake;

    #[async_trait::async_trait]
    impl crate::CitationPort for CitationFake {
        async fn facts_citing_object(
            &self,
            _scope: Option<&crate::OwnerScope>,
            _read_owners: &[OwnerId],
            _cited_object_id: uuid::Uuid,
            _schemas: &[crate::read_models::MemorySchemaSpec],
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
}
