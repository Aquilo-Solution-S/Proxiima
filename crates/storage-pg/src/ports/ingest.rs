use proxiima_core::StorageError;
use proxiima_core::storage_ports::FactIngestPort;
use proxiima_core::verbs::fact_ingest::{
    AuthorizedFactWrite, AuthorizedTurns, FactIngestOutcome, TurnConflict, TurnOutcome,
};

use crate::error::with_bounded_retry;
use crate::verbs::decision_proof::TouchedConversations;
use crate::verbs::turn_ingest::Stop;
use crate::{PgStorage, verbs};

#[async_trait::async_trait]
impl FactIngestPort for PgStorage {
    async fn ingest_authorized_fact_atomic(
        &self,
        authorized: &AuthorizedFactWrite,
        embedding_spaces: &proxiima_core::WriteSpaces,
    ) -> Result<FactIngestOutcome, StorageError> {
        if !authorized.sidecar_payloads().is_empty() {
            return Err(StorageError::ConstraintViolation(
                "typed Fact sidecars require the typed persistence path".into(),
            ));
        }
        verbs::fact_ingest::ingest_authorized_fact_atomic(
            &self.pool,
            authorized,
            embedding_spaces,
            self.store_number,
        )
        .await
    }

    async fn ingest_authorized_fact(
        &self,
        authorized: &AuthorizedFactWrite,
        embedding_spaces: &proxiima_core::WriteSpaces,
    ) -> Result<FactIngestOutcome, StorageError> {
        let sidecar_payloads = authorized.sidecar_payloads();
        let natural_key = verbs::fact_ingest::fact_natural_key(
            authorized.draft(),
            authorized.fact_sidecar_table(),
            authorized.fact_natural_key_columns(),
            authorized.fact_natural_key_values(),
            authorized.reobserves_displaced(),
            sidecar_payloads,
            &self.sidecars,
        )?;
        // Retry the whole begin→body→commit on transient deadlock/
        // serialization. The typed sidecars are data (`SidecarPayload`), so
        // each attempt re-clones them and rebuilds the insert closure — unlike
        // an `FnOnce` closure, this is safely re-runnable.
        with_bounded_retry(move || {
            let natural_key = natural_key.clone();
            let fact_sidecars = self.sidecars.writing(authorized.draft());
            let payloads = sidecar_payloads.to_vec();
            async move {
                let mut tx = crate::platform_scope::begin_owner_write_transaction(
                    &self.pool,
                    authorized.owner_write_permit(),
                )
                .await?;
                let tables = self.sidecars.tables_for_payloads(&payloads)?;
                let scopes = self.scopes.targets_for_payloads(&payloads)?;
                let mut cache = crate::verbs::fact_ingest::SessionWriteCache::default();
                // The route revision lock comes before every other lock of the owner.
                let route = verbs::fact_embeddings::admit_route_revision_tx(
                    &mut tx,
                    authorized.owner_write_permit().owner(),
                    embedding_spaces,
                )
                .await?;
                // `Proxiima.Admission.typedFactCommit`.
                let outcome = verbs::fact_ingest::ingest_authorized_fact_in_tx(
                    &mut tx,
                    &mut cache,
                    &route,
                    &self.sidecars,
                    authorized,
                    verbs::fact_ingest::FactAdmissionInput {
                        embedding_spaces,
                        store_number: self.store_number,
                        natural_key: natural_key.as_ref(),
                        sidecar_tables: &tables,
                        scopes: &scopes,
                        publication: authorized.publication(),
                        uuid_generator: self.uuid_generator(),
                    },
                    move |tx, outcome| {
                        Box::pin(async move {
                            for payload in &payloads {
                                fact_sidecars
                                    .insert_memory_sidecar(tx, outcome.memory_id, payload)
                                    .await?;
                            }

                            Ok(())
                        })
                    },
                )
                .await?;
                route.persist(&mut tx).await?;
                cache.conversations.prove(&mut tx).await?;
                tx.commit().await?;
                Ok(outcome)
            }
        })
        .await
    }
    async fn ingest_turns(
        &self,
        turns: &AuthorizedTurns,
        embedding_spaces: &proxiima_core::WriteSpaces,
    ) -> Result<Result<Vec<TurnOutcome>, TurnConflict>, StorageError> {
        with_bounded_retry(move || async move {
            let permit = turns.owner_write_permit();
            let mut tx =
                crate::platform_scope::begin_owner_write_transaction(&self.pool, permit).await?;
            let stored =
                verbs::turn_ingest::ingest_turns_in_tx(&mut tx, self, turns, embedding_spaces);
            let outcomes = match stored.await {
                Ok(outcomes) => outcomes,
                Err(Stop::Conflict(conflict)) => return Ok(Err(conflict)),
                Err(Stop::Storage(error)) => return Err(error),
            };
            let mut conversations = TouchedConversations::default();
            for (turn, outcome) in turns.turns().iter().zip(&outcomes) {
                if let TurnOutcome::Stored(stored) = outcome {
                    conversations.note(permit, turn.payload(), turn.draft().occurred_at, stored);
                }
            }
            conversations.prove(&mut tx).await?;
            tx.commit().await?;
            Ok(Ok(outcomes))
        })
        .await
    }
}
