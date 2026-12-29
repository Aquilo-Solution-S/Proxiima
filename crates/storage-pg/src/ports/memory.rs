use std::collections::{HashMap, HashSet};

use proxiima_core::read_models::{MemorySchemaSpec, MemorySnapshot};
use proxiima_core::storage_ports::{
    MemoryAuthoringPort, MemoryInspectPort, MemoryReadPort, OwnerWritePermit,
};
use proxiima_core::verbs::query::{
    MemoryLineageRequest, MemoryLineageResponse, MemorySearchPage, MemorySearchRequest,
    QueryRequest, QueryResponse,
};
use proxiima_core::{
    AuthorDerivedOutcome, AuthorDerivedRequest, MemoryGraphIdentity, MemoryGraphPayloadRow,
    MemoryId, OwnerId, StorageError,
};

use crate::error::with_bounded_retry;
use crate::lifecycle_scope::LifecycleRead;
use crate::ports::goal_collaboration::current_role;
use crate::{PgStorage, verbs};

#[async_trait::async_trait]
impl MemoryAuthoringPort for PgStorage {
    async fn author_derived(
        &self,
        req: &AuthorDerivedRequest<'_>,
        permit: &OwnerWritePermit,
        _proof: proxiima_core::storage_ports::OperatorWriteProof,
    ) -> Result<AuthorDerivedOutcome, StorageError> {
        // Retry the whole begin→body→commit on transient deadlock/
        // serialization. A retryable error fully rolls the transaction back, so
        // re-running is clean — the derived row replays on its idempotency key
        // and the index rows re-assert the same primary keys.
        with_bounded_retry(move || async move {
            let mut tx =
                crate::platform_scope::begin_owner_write_transaction(&self.pool, permit).await?;
            let draft = verbs::derive_append::DerivedDraft::from_request(req, self.store_number);
            // Shared with the write-session authoring path.
            let admitted =
                verbs::derive_append::admit_owner_derived_in_tx(&mut tx, &draft, req).await?;
            let sidecars = self.sidecars.writing_derived(&draft);
            let sidecar_payload = req.sidecar_payload.clone();
            let content_payload = sidecar_payload.clone();
            let tables = self
                .sidecars
                .tables_for_payloads(std::slice::from_ref(&sidecar_payload))?;
            // `author_derived` is a host-facing write like any other: the
            // scope comes off the payload it carries, so a derived row over a
            // scoped payload is fenced exactly as its ingest would be.
            let scopes = self
                .scopes
                .targets_for_payloads(std::slice::from_ref(&sidecar_payload))?;
            let outcome = verbs::derive_append::append_derived_with_content_payloads_in_tx(
                &mut tx,
                &admitted,
                permit,
                &draft,
                verbs::derive_append::DerivedAdmissionInput {
                    origins: req.origins,
                    references: req.references,
                    sidecar_tables: &tables,
                    scopes: &scopes,
                    content: verbs::derive_append::ContentResolution {
                        content_id: None,
                        payloads: Some(std::slice::from_ref(&content_payload)),
                    },
                },
                move |tx, outcome| {
                    Box::pin(async move {
                        sidecars
                            .insert_memory_sidecar(tx, outcome.memory_id, &sidecar_payload)
                            .await
                    })
                },
            )
            .await?;
            let edge_count = verbs::derive_append::assert_derived_index_rows(
                &mut tx,
                &draft,
                &outcome,
                req.origins,
                req.references,
            )
            .await?;
            let edge_count = edge_count.saturating_add(
                verbs::derive_append::record_external_edges(
                    &mut tx,
                    &outcome,
                    req.external_origins,
                    req.external_references,
                )
                .await?,
            );
            admitted.persist(&mut tx).await?;
            tx.commit().await?;
            Ok(AuthorDerivedOutcome {
                memory_id: outcome.memory_id,
                idempotent_replay: outcome.idempotent_replay,
                forgotten: outcome.forgotten,
                displaced: outcome.displaced,
                edge_count,
                // A replay wrote nothing, so it deferred nothing: the row it
                // found already carries whatever vector (or job) the write
                // that minted it left behind.
                embedding_deferred: !req.queued_spaces.is_empty() && !outcome.idempotent_replay,
            })
        })
        .await
    }

    async fn forget_memory(
        &self,
        permit: &OwnerWritePermit,
        memory_id: MemoryId,
    ) -> Result<(), StorageError> {
        let t = memory_id.into_inner();
        // The same-transaction probe in forget_memory_oneshot_in_transaction
        // checks the permit's owner and kinds before marking the row.
        let storage = self.clone();
        let sidecars = self.sidecars.clone();
        let surfaces = self.surfaces.clone();
        with_bounded_retry(move || {
            let storage = storage.clone();
            let sidecars = sidecars.clone();
            let surfaces = surfaces.clone();
            async move {
                let tx = storage.owner_maintenance_transaction(permit).await?;
                verbs::forget::forget_memory_oneshot_in_transaction(
                    tx,
                    &sidecars,
                    &surfaces,
                    t,
                    &verbs::forget::Reach::of(permit),
                )
                .await
            }
        })
        .await
    }
    async fn restore_memory(
        &self,
        permit: &OwnerWritePermit,
        memory_id: MemoryId,
        embedding_spaces: &proxiima_core::WriteSpaces,
    ) -> Result<bool, StorageError> {
        let t = memory_id.into_inner();
        let storage = self.clone();
        let sidecars = self.sidecars.clone();
        let non_embeddable_schemas = self.non_embeddable_schemas.clone();
        with_bounded_retry(move || {
            let storage = storage.clone();
            let sidecars = sidecars.clone();
            let non_embeddable_schemas = non_embeddable_schemas.clone();
            async move {
                let tx = storage.owner_maintenance_transaction(permit).await?;
                verbs::forget::restore_memory_oneshot_in_transaction(
                    tx,
                    &sidecars,
                    t,
                    &verbs::forget::Reach::of(permit),
                    verbs::fact_embeddings::RouteSpaces {
                        spaces: embedding_spaces,
                        non_embeddable_schemas: &non_embeddable_schemas,
                    },
                )
                .await
            }
        })
        .await
    }
}

// PostgreSQL stores whole occurrence ticks. Round both inclusive bounds
// inward before binding them so an instant between ticks matches no rows.
#[async_trait::async_trait]
impl MemoryReadPort for PgStorage {
    fn store_number(&self) -> u16 {
        self.store_number
    }

    async fn load_fact_text(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        owner: &OwnerId,
        memory_id: MemoryId,
    ) -> Result<Option<String>, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::fact_embeddings::load_fact_text_on_connection(
            &mut read,
            owner,
            memory_id,
            &self.embed_units,
        )
        .await
    }

    async fn load_memory_graph_payloads(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        identities: &[MemoryGraphIdentity],
        schemas: &[MemorySchemaSpec],
        include_body: bool,
        next_of: &[MemoryId],
    ) -> Result<Vec<MemoryGraphPayloadRow>, StorageError> {
        // One snapshot: a memory forgotten during the read is wholly there or
        // wholly absent, never a row without its payload.
        let mut read =
            crate::owner_scope::begin_owner_read_snapshot(&self.pool, owner_scope).await?;
        let mut rows = verbs::consolidate::load_memory_graph_payloads_on_connection(
            &mut read,
            &self.sidecars,
            identities,
            schemas,
            include_body,
        )
        .await?;
        // In the payloads' snapshot, and only of the turns that have a row: a turn
        // handed to another owner since would lead the read into that one's talk.
        let held: HashSet<MemoryId> = rows.iter().map(|row| row.memory_id).collect();
        let turns: Vec<MemoryId> = next_of
            .iter()
            .copied()
            .filter(|turn| held.contains(turn))
            .collect();
        if !turns.is_empty() {
            let mut around =
                verbs::query::load_turns_around_on_connection(&mut read, &turns).await?;
            for row in &mut rows {
                if let Some(said) = around.remove(&row.memory_id) {
                    row.next_turn = said.next;
                    row.person_reply = said.person_reply;
                    row.replies_to = said.replies_to;
                    row.turns_around = said.turns;
                }
            }
        }
        Ok(rows)
    }

    async fn load_sketches(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[MemoryId],
    ) -> Result<Vec<proxiima_core::read_models::MemorySketch>, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        let rows =
            verbs::sketch::load_sketches_on_connection(&mut read, read_owners, memory_ids).await?;
        Ok(rows
            .into_iter()
            .map(|row| proxiima_core::read_models::MemorySketch {
                id: row.id,
                owner: row.owner,
                by: row.by,
                kind: row.kind,
                text: row.text,
                occurred_at: row.occurred_at,
            })
            .collect())
    }

    async fn load_pin_nodes(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[MemoryId],
    ) -> Result<Vec<proxiima_core::PinNode>, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::load_pin_nodes_on_connection(&mut read, read_owners, memory_ids).await
    }

    async fn surrounding_pins(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        star: proxiima_core::verbs::query::PinStar,
        offset: u32,
        limit: u32,
    ) -> Result<Vec<proxiima_core::verbs::query::SurroundingPin>, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::surrounding_pins_on_connection(&mut read, read_owners, star, offset, limit)
            .await
    }

    async fn goal_link_rows(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        goal: uuid::Uuid,
    ) -> Result<proxiima_core::verbs::query::GoalLinkRows, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::goal_link_rows_on_connection(&mut read, goal).await
    }

    async fn earlier_goal_words(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        goals: &[proxiima_core::GoalId],
    ) -> Result<Vec<proxiima_core::verbs::query::EarlierGoalWords>, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::earlier_goal_words_on_connection(&mut read, goals).await
    }

    async fn conversation_turns(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        owner: &OwnerId,
        read_owners: &[OwnerId],
        writer: uuid::Uuid,
        wanted: proxiima_core::verbs::decision::TurnsWanted<'_>,
    ) -> Result<Vec<proxiima_core::verbs::decision::StoredTurn>, StorageError> {
        let mut read = LifecycleRead::begin(&self.pool, owner_scope).await?;
        let (connection, lifecycle) = read.parts();
        verbs::query::conversation_turns_on_connection(
            connection,
            lifecycle,
            *owner,
            read_owners,
            writer,
            wanted,
        )
        .await
    }

    async fn why_rows(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        memory_id: MemoryId,
    ) -> Result<proxiima_core::verbs::decision::WhyRows, StorageError> {
        let mut read = LifecycleRead::begin(&self.pool, owner_scope).await?;
        let (connection, lifecycle) = read.parts();
        let mut why =
            verbs::query::why_rows_on_connection(connection, lifecycle, read_owners, memory_id)
                .await?;
        // The next read takes this one's connection.
        drop(read);
        if let Some(decision) = &mut why.decision {
            let decision = std::iter::once(&mut decision.sentences);
            verbs::decision_sentences::put_in_order(&self.platform_scope, decision).await?;
        }
        Ok(why)
    }

    async fn decision_sentences(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[MemoryId],
    ) -> Result<HashMap<MemoryId, Vec<proxiima_core::verbs::decision::SentenceRow>>, StorageError>
    {
        let mut read = LifecycleRead::begin(&self.pool, owner_scope).await?;
        let (connection, lifecycle) = read.parts();
        let mut decisions = verbs::query::decision_sentences_on_connection(
            connection,
            lifecycle,
            read_owners,
            memory_ids,
        )
        .await?;
        // The next read takes this one's connection.
        drop(read);
        verbs::decision_sentences::put_in_order(&self.platform_scope, decisions.values_mut())
            .await?;
        Ok(decisions)
    }

    async fn load_visible_goal_ids(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        goal_ids: &[proxiima_core::GoalId],
    ) -> Result<Vec<proxiima_core::GoalId>, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::load_visible_goal_ids_on_connection(&mut read, read_owners, goal_ids).await
    }

    async fn load_inbound_pin_nodes(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        query: proxiima_core::InboundPinQuery<'_>,
    ) -> Result<Vec<proxiima_core::PinNode>, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::load_inbound_pin_nodes_on_connection(&mut read, read_owners, query).await
    }

    async fn query_memories(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        req: &QueryRequest,
        schemas: &[MemorySchemaSpec],
    ) -> Result<QueryResponse, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::query_memories_on_connection(
            &mut read,
            &self.sidecars,
            read_owners,
            req,
            schemas,
        )
        .await
    }

    async fn count_memories(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
    ) -> Result<proxiima_core::read_models::MemoryCounts, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::count_memories_on_connection(&mut read, read_owners).await
    }

    async fn search_memories(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        req: &MemorySearchRequest,
        projections: &[proxiima_core::verbs::schema::MemorySearchProjection],
    ) -> Result<MemorySearchPage, StorageError> {
        verbs::query::search_memories(
            &self.pool,
            crate::owner_scope::require_owner_scope(owner_scope)?,
            req,
            projections,
            &self.tuning,
            &self.vectors,
        )
        .await
    }

    async fn walk_memory_lineage(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        req: &MemoryLineageRequest,
    ) -> Result<MemoryLineageResponse, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::walk_memory_lineage_on_connection(
            &mut read,
            read_owners,
            req,
            &self.search_projections,
        )
        .await
    }

    async fn external_edges(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[proxiima_core::MemoryId],
    ) -> Result<Vec<(proxiima_core::MemoryId, uuid::Uuid, proxiima_core::EdgeKind)>, StorageError>
    {
        if read_owners.is_empty() || memory_ids.is_empty() {
            return Ok(Vec::new());
        }
        let owner_ids: Vec<uuid::Uuid> = read_owners
            .iter()
            .copied()
            .map(OwnerId::into_inner)
            .collect();
        let ids: Vec<uuid::Uuid> = memory_ids
            .iter()
            .copied()
            .map(proxiima_core::MemoryId::into_inner)
            .collect();
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::external_edges_on_connection(&mut read, &ids, &owner_ids).await
    }

    async fn lineage_nodes(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[proxiima_core::MemoryId],
    ) -> Result<Vec<proxiima_core::verbs::query::MemoryLineageNode>, StorageError> {
        if read_owners.is_empty() || memory_ids.is_empty() {
            return Ok(Vec::new());
        }
        let owner_ids: Vec<uuid::Uuid> = read_owners
            .iter()
            .copied()
            .map(OwnerId::into_inner)
            .collect();
        let ids: Vec<uuid::Uuid> = memory_ids
            .iter()
            .copied()
            .map(proxiima_core::MemoryId::into_inner)
            .collect();
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::lineage_nodes_on_connection(
            &mut read,
            &ids,
            &owner_ids,
            &self.search_projections,
        )
        .await
    }

    async fn unread_targets(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[proxiima_core::MemoryId],
    ) -> Result<proxiima_core::verbs::query::UnreadTargets, StorageError> {
        if read_owners.is_empty() || memory_ids.is_empty() {
            return Ok(proxiima_core::verbs::query::UnreadTargets::default());
        }
        let owner_ids: Vec<uuid::Uuid> = read_owners
            .iter()
            .copied()
            .map(OwnerId::into_inner)
            .collect();
        let ids: Vec<uuid::Uuid> = memory_ids
            .iter()
            .copied()
            .map(proxiima_core::MemoryId::into_inner)
            .collect();
        let mut read = LifecycleRead::begin(&self.pool, owner_scope).await?;
        let (connection, lifecycle) = read.parts();
        verbs::query::unread_targets_on_connection(connection, lifecycle, &ids, &owner_ids).await
    }

    async fn list_retracted_grounds(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        req: &proxiima_core::read_models::RetractedGroundsRequest,
        grounding: &[proxiima_core::read_models::GroundingSchemaSpec],
        schemas: &[MemorySchemaSpec],
    ) -> Result<proxiima_core::read_models::RetractedGroundsPage, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::list_retracted_grounds_on_connection(
            &mut read,
            &self.sidecars,
            read_owners,
            req,
            grounding,
            schemas,
            &self.search_projections,
        )
        .await
    }

    async fn forgotten(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        restorable: &proxiima_core::read_models::Restorable,
        limit: proxiima_core::read_models::PageLimit,
        after: Option<proxiima_core::read_models::ForgottenPosition>,
        schemas: &[MemorySchemaSpec],
    ) -> Result<proxiima_core::read_models::ForgottenPage, StorageError> {
        let scope = crate::owner_scope::require_owner_scope(owner_scope)?;
        // One snapshot: nothing forgotten after the caller's role ended is in it, and an
        // entry erased during the read keeps its title.
        let mut read = LifecycleRead::begin_snapshot(&self.pool, scope).await?;
        let (connection, lifecycle) = read.parts();
        let stored = crate::access::stored_roles(connection, scope.subject()).await?;
        verbs::query::forgotten_on_connection(
            connection,
            lifecycle,
            &self.sidecars,
            &restorable.given_by(|space| current_role(scope, &stored, space)),
            (limit, after),
            schemas,
        )
        .await
    }

    async fn retracted_grounds_for(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[proxiima_core::MemoryId],
        grounding: &[proxiima_core::read_models::GroundingSchemaSpec],
        schemas: &[MemorySchemaSpec],
    ) -> Result<
        std::collections::HashMap<
            proxiima_core::MemoryId,
            proxiima_core::read_models::RetractedGroundsSummary,
        >,
        StorageError,
    > {
        if read_owners.is_empty() || memory_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::retracted_grounds_for_ids_on_connection(
            &mut read,
            &self.sidecars,
            read_owners,
            memory_ids,
            grounding,
            schemas,
        )
        .await
    }

    async fn sidecar_heads_by_key(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        query: &proxiima_core::verbs::query::ResolvedSidecarHeads<'_>,
    ) -> Result<proxiima_core::verbs::query::SidecarHeadsPage, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        verbs::query::sidecar_heads_by_key_on_connection(&mut read, read_owners, query).await
    }

    async fn owned_series_handle(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        owner: OwnerId,
        schema_id: &proxiima_core::SchemaId,
        sidecar_table: &str,
        columns: &[(&str, proxiima_core::verbs::query::SidecarAtom)],
    ) -> Result<Option<uuid::Uuid>, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        let key_column = self
            .sidecars
            .memory_key_column(sidecar_table)
            .ok_or_else(|| {
                StorageError::ConstraintViolation(format!(
                    "owned series-handle lookup names {sidecar_table}, which is not a registered \
                 memory sidecar table; register the payload with `pg_sidecar!` so its memory-key \
                 column is declared"
                ))
            })?;
        verbs::query::owned_head_handle(
            &mut *read,
            owner,
            schema_id,
            sidecar_table,
            key_column,
            columns,
        )
        .await
    }
}

#[async_trait::async_trait]
impl MemoryInspectPort for PgStorage {
    async fn load_memory_by_id(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        memory_id: proxiima_core::MemoryId,
        schemas: &[MemorySchemaSpec],
    ) -> Result<Option<MemorySnapshot>, StorageError> {
        let mut read =
            crate::owner_scope::begin_owner_read_snapshot(&self.pool, owner_scope).await?;
        verbs::consolidate::load_memory_by_id_on_connection(
            &mut read,
            &self.sidecars,
            memory_id,
            schemas,
        )
        .await
    }

    async fn load_memories_by_ids(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[MemoryId],
        schemas: &[MemorySchemaSpec],
    ) -> Result<Vec<MemorySnapshot>, StorageError> {
        let mut read =
            crate::owner_scope::begin_owner_read_snapshot(&self.pool, owner_scope).await?;
        verbs::consolidate::load_memories_by_ids_on_connection(
            &mut read,
            &self.sidecars,
            read_owners,
            memory_ids,
            schemas,
        )
        .await
    }

    async fn load_series_head(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        memory_id: MemoryId,
    ) -> Result<Option<MemoryId>, StorageError> {
        let mut read = crate::owner_scope::begin_owner_read(&self.pool, owner_scope).await?;
        let mut heads = verbs::consolidate::load_series_heads_on_connection(
            &mut read,
            read_owners,
            &[memory_id],
        )
        .await?;
        Ok(heads.remove(&memory_id))
    }

    async fn load_memory_heads_by_ids(
        &self,
        owner_scope: Option<&proxiima_core::OwnerScope>,
        read_owners: &[OwnerId],
        memory_ids: &[MemoryId],
        schemas: &[MemorySchemaSpec],
    ) -> Result<HashMap<MemoryId, MemorySnapshot>, StorageError> {
        let mut read =
            crate::owner_scope::begin_owner_read_snapshot(&self.pool, owner_scope).await?;
        let heads =
            verbs::consolidate::load_series_heads_on_connection(&mut read, read_owners, memory_ids)
                .await?;
        let ids: Vec<_> = heads.values().copied().collect();
        let rows = verbs::consolidate::load_memories_by_ids_on_connection(
            &mut read,
            &self.sidecars,
            read_owners,
            &ids,
            schemas,
        )
        .await?;
        let by_head: HashMap<_, _> = rows.into_iter().map(|row| (row.memory_id, row)).collect();
        Ok(heads
            .into_iter()
            .filter_map(|(id, head)| Some((id, by_head.get(&head)?.clone())))
            .collect())
    }
}
